//! Standalone query measurement on a disposable ledger copy.

use super::{clock::Clock, ledger::Ledger, pricing::EffectivePrices, service, timezone};
use crate::api::stats::{
    with_micros, StatsBreakdown, StatsClient, StatsComparison, StatsFilter, StatsMatrix,
    StatsPricing, StatsRequestQuery, StatsRequests, StatsSessions, StatsSources, StatsSummary,
    StatsTimeseries,
};
use chrono::{Datelike, Duration, Local, NaiveDate};
use rusqlite::{ffi, Connection};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    ffi::{c_int, c_void, CStr},
    hint::black_box,
    path::Path,
    time::Instant,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
type Samples = BTreeMap<&'static str, Vec<f64>>;
const RUNS: usize = 5;

fn elapsed(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn measure<T>(samples: &mut Samples, name: &'static str, run: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = run();
    samples.entry(name).or_default().push(elapsed(start));
    result
}

fn metrics(mut samples: Samples) -> BTreeMap<&'static str, Value> {
    samples
        .iter_mut()
        .map(|(name, values)| {
            values.sort_by(f64::total_cmp);
            (
                *name,
                json!({
                    "medianMs":values[values.len() / 2],
                    "minMs":values[0],
                    "maxMs":values.last().unwrap(),
                }),
            )
        })
        .collect()
}

#[derive(Clone, Copy)]
enum Query {
    Summary,
    Timeseries,
    Matrix,
    Breakdown(&'static str),
    Sessions,
    Requests,
    Comparison,
    Sources,
    Pricing,
}

fn request_options() -> StatsRequestQuery {
    StatsRequestQuery {
        source: None,
        session_id: None,
        bucket: None,
        timed_only: false,
        sort: "time".into(),
        descending: true,
        limit: 30,
        offset: 0,
        include_summary: true,
    }
}

impl Query {
    fn public(
        self,
        client: &StatsClient,
        filter: &StatsFilter,
        previous: &StatsFilter,
        offset: i32,
        run: usize,
        samples: &mut Samples,
    ) -> Result<()> {
        let current = filter.clone();
        match self {
            Self::Summary => public_call(samples, || client.summary(current, offset))?,
            Self::Timeseries => {
                public_call(samples, || client.timeseries("day".into(), current, offset))?
            }
            Self::Matrix => public_call(samples, || {
                client.matrix("day".into(), "source".into(), current, offset)
            })?,
            Self::Breakdown(by @ ("source" | "model" | "project")) => {
                let full = |samples: &mut Samples| {
                    measure(samples, "endToEndMs", || {
                        client.breakdown(by.into(), filter.clone(), offset)
                    })
                };
                let totals = |samples: &mut Samples| {
                    measure(samples, "breakdownTotalsEndToEndMs", || {
                        client.breakdown_totals(by.into(), filter.clone(), offset)
                    })
                };
                let (full, totals) = if run.is_multiple_of(2) {
                    (full(samples)?, totals(samples)?)
                } else {
                    let totals = totals(samples)?;
                    (full(samples)?, totals)
                };
                if serde_json::to_value(&full.totals)? != serde_json::to_value(&totals.totals)?
                    || full
                        .groups
                        .iter()
                        .map(|group| &group.key)
                        .ne(totals.groups.iter().map(|group| &group.key))
                {
                    return Err("breakdown totals or group order differed during profiling".into());
                }
            }
            Self::Breakdown(by) => {
                public_call(samples, || client.breakdown(by.into(), current, offset))?
            }
            Self::Sessions => {
                public_call(samples, || client.sessions(Some(5), None, current, offset))?
            }
            Self::Requests => public_call(samples, || {
                client.requests(current, request_options(), offset)
            })?,
            Self::Comparison => public_call(samples, || {
                client.comparison("project".into(), current, previous.clone(), offset)
            })?,
            Self::Sources => public_call(samples, || client.sources())?,
            Self::Pricing => public_call(samples, || client.pricing())?,
        }
        Ok(())
    }

    fn service(
        self,
        ledger: &Ledger,
        filter: &StatsFilter,
        previous: &StatsFilter,
        offset: i32,
        tz: &str,
    ) -> Result<Value> {
        let mut params = serde_json::to_value(filter)?;
        Ok(match self {
            Self::Summary => service::summary(ledger, &params, offset, tz)?,
            Self::Timeseries => {
                params["granularity"] = json!("day");
                service::timeseries(ledger, &params, offset, tz)?
            }
            Self::Matrix => {
                params["granularity"] = json!("day");
                params["by"] = json!("source");
                service::matrix(ledger, &params, offset, tz)?
            }
            Self::Breakdown(by) => {
                params["by"] = json!(by);
                service::breakdown(ledger, &params, offset, tz)?
            }
            Self::Sessions => {
                params["limit"] = json!(5);
                service::sessions(ledger, &params, offset, tz)?
            }
            Self::Requests => {
                let mut options = serde_json::to_value(request_options())?;
                let options = options.as_object_mut().unwrap();
                let source = options.remove("source").unwrap();
                options.insert("session_source".into(), source);
                params.as_object_mut().unwrap().append(options);
                service::requests(ledger, &params, offset, tz)?
            }
            Self::Comparison => {
                service::comparison(ledger, "project", &params, &json!(previous), offset)?
            }
            Self::Sources => service::sources_for(
                ledger,
                &ledger.clock.iso(),
                |file| Path::new(file).exists(),
                tz,
                true,
            )?,
            Self::Pricing => service::pricing(ledger, tz)?,
        })
    }

    fn convert(self, samples: &mut Samples, value: Value) -> Result<()> {
        let value = if matches!(self, Self::Requests | Self::Comparison) {
            samples.entry("withMicrosMs").or_default().push(0.0);
            value
        } else {
            measure(samples, "withMicrosMs", || with_micros(value))
        };
        match self {
            Self::Summary => deserialize::<StatsSummary>(samples, value),
            Self::Timeseries => deserialize::<StatsTimeseries>(samples, value),
            Self::Matrix => deserialize::<StatsMatrix>(samples, value),
            Self::Breakdown(_) => deserialize::<StatsBreakdown>(samples, value),
            Self::Sessions => deserialize::<StatsSessions>(samples, value),
            Self::Requests => deserialize::<StatsRequests>(samples, value),
            Self::Comparison => deserialize::<StatsComparison>(samples, value),
            Self::Sources => deserialize::<StatsSources>(samples, value),
            Self::Pricing => deserialize::<StatsPricing>(samples, value),
        }
    }
}

fn public_call<T>(
    samples: &mut Samples,
    run: impl FnOnce() -> std::result::Result<T, String>,
) -> Result<()> {
    drop(black_box(measure(samples, "endToEndMs", run)?));
    Ok(())
}

fn deserialize<T: DeserializeOwned>(samples: &mut Samples, value: Value) -> Result<()> {
    drop(black_box(measure(samples, "deserializeMs", || {
        serde_json::from_value::<T>(value)
    })?));
    Ok(())
}

fn summary_phases(
    ledger: &Ledger,
    params: &StatsFilter,
    offset: i32,
    tz: &str,
    today: NaiveDate,
    samples: &mut Samples,
) -> Result<()> {
    let filter = service::filter(&json!(params), offset)?;
    black_box(measure(samples, "totalsCurrentMs", || {
        ledger.totals(&filter)
    })?);
    black_box(measure(samples, "activityMs", || ledger.activity(&filter))?);
    for (name, days) in [("totals7dMs", 6), ("totals30dMs", 29)] {
        let mut window = filter.clone();
        window["from"] = json!((today - Duration::days(days)).to_string());
        black_box(measure(samples, name, || ledger.totals(&window))?);
    }
    black_box(measure(samples, "snapshotMs", || {
        service::snapshot(ledger, &filter, tz)
    }));
    Ok(())
}

fn breakdown_phases(
    ledger: &Ledger,
    params: &StatsFilter,
    by: &str,
    offset: i32,
    samples: &mut Samples,
) -> Result<(usize, usize)> {
    let _snapshot = ledger.db.unchecked_transaction()?;
    let filter = service::filter(&json!(params), offset)?;
    let rows = measure(samples, "costRowsMs", || ledger.cost_rows(&filter))?;
    let count = rows.len();
    // Replay the loop in service::breakdown without placing a timer in the product path.
    let repriced = measure(samples, "repriceLoopMs", || {
        let mut kinds = HashMap::<String, ([i64; 4], bool)>::new();
        let mut prices = HashMap::new();
        let mut repriced = 0;
        for row in &rows {
            let key = if by == "source_model" {
                json!([row["source"], row["model"]]).to_string()
            } else {
                row[if by == "project" { "project_key" } else { by }].to_string()
            };
            let group = kinds.entry(key).or_insert(([0; 4], false));
            if row["price_version"] != ledger.prices.version() {
                group.1 = true;
                continue;
            }
            repriced += 1;
            let prices = &mut prices;
            let price = ledger.prices.price_record_with(row, move || {
                let model = row["model"].as_str();
                Cow::Borrowed(
                    prices
                        .entry(model)
                        .or_insert_with(|| ledger.prices.find_price(model)),
                )
            });
            if price["cost_micros"].is_null() || price["cost_micros"] != row["cost_micros"] {
                group.1 = true;
                continue;
            }
            for (index, key) in ["input", "output", "cache_read", "cache_write"]
                .iter()
                .enumerate()
            {
                group.0[index] += price["parts"][*key].as_i64().unwrap();
            }
        }
        black_box(kinds);
        repriced
    });
    measure(samples, "costRowsDropMs", || drop(rows));
    black_box(measure(samples, "breakdownGroupedMs", || {
        if by == "source_model" {
            ledger.grouped("source", "model", &filter)
        } else {
            ledger.breakdown(by, &filter)
        }
    })?);
    black_box(measure(samples, "timingGroupsMs", || {
        ledger.timing_groups(by, &filter)
    })?);
    black_box(measure(samples, "totalsCurrentMs", || {
        ledger.totals(&filter)
    })?);
    Ok((count, repriced))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SqlSample {
    sqlite_ms: f64,
    wall_ms: f64,
}

#[derive(Default)]
struct Trace {
    active: HashMap<usize, Instant>,
    outer_start: Option<Instant>,
    sql_wall_ms: f64,
    statements: Vec<(String, SqlSample)>,
}

unsafe extern "C" fn trace_callback(
    event: u32,
    context: *mut c_void,
    stmt: *mut c_void,
    detail: *mut c_void,
) -> c_int {
    // SQLite invokes this synchronously on the connection used by traced().
    let trace = unsafe { &mut *context.cast::<Trace>() };
    if event == ffi::SQLITE_TRACE_STMT {
        let now = Instant::now();
        if trace.active.is_empty() {
            trace.outer_start = Some(now);
        }
        trace.active.entry(stmt as usize).or_insert(now);
    } else if event == ffi::SQLITE_TRACE_PROFILE {
        let end = Instant::now();
        let start = trace.active.remove(&(stmt as usize));
        if trace.active.is_empty() {
            if let Some(outer_start) = trace.outer_start.take() {
                trace.sql_wall_ms += (end - outer_start).as_secs_f64() * 1000.0;
            }
        }
        let sql = unsafe { ffi::sqlite3_sql(stmt.cast()) };
        if !sql.is_null() {
            let sqlite_ms = unsafe { *detail.cast::<i64>() }.max(0) as f64 / 1_000_000.0;
            let wall_ms = start.map_or(sqlite_ms, |start| (end - start).as_secs_f64() * 1000.0);
            trace.statements.push((
                unsafe { CStr::from_ptr(sql) }
                    .to_string_lossy()
                    .into_owned(),
                SqlSample { sqlite_ms, wall_ms },
            ));
        }
    }
    0
}

fn traced<T>(db: &Connection, run: impl FnOnce() -> Result<T>) -> Result<(T, Trace)> {
    struct Registration<'a>(&'a Connection);
    impl Drop for Registration<'_> {
        fn drop(&mut self) {
            unsafe { ffi::sqlite3_trace_v2(self.0.handle(), 0, None, std::ptr::null_mut()) };
        }
    }
    let mut trace = Trace::default();
    let status = unsafe {
        ffi::sqlite3_trace_v2(
            db.handle(),
            ffi::SQLITE_TRACE_PROFILE | ffi::SQLITE_TRACE_STMT,
            Some(trace_callback),
            std::ptr::from_mut(&mut trace).cast(),
        )
    };
    if status != ffi::SQLITE_OK {
        return Err(format!("sqlite3_trace_v2 registration failed ({status})").into());
    }
    let registration = Registration(db);
    let result = run()?;
    drop(registration);
    Ok((result, trace))
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct StatementProfile {
    runs: BTreeMap<&'static str, [Vec<SqlSample>; RUNS]>,
    plan: Vec<PlanStep>,
}

#[derive(Serialize)]
struct PlanStep {
    id: i64,
    parent: i64,
    detail: String,
}

fn query_plan(db: &Connection, sql: &str) -> Result<Vec<PlanStep>> {
    let mut statement = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
    let args = vec![rusqlite::types::Null; statement.parameter_count()];
    let plan = statement.query_map(rusqlite::params_from_iter(args), |row| {
        Ok(PlanStep {
            id: row.get(0)?,
            parent: row.get(1)?,
            detail: row.get(3)?,
        })
    })?;
    Ok(plan.collect::<rusqlite::Result<_>>()?)
}

fn date_filter(from: NaiveDate, to: NaiveDate) -> StatsFilter {
    StatsFilter {
        from: Some(from.to_string()),
        to: Some(to.to_string()),
        ..StatsFilter::default()
    }
}

/// Benchmark helper for the example. Pass a new, disposable copy of a current ledger.
#[doc(hidden)]
pub fn query_profile(data: &Path) -> Result<Value> {
    let path = data.join("ledger.db");
    let now = Local::now();
    let clock = Clock::Fixed(now.timestamp_millis());
    let today = now.date_naive();
    let offset = now.offset().local_minus_utc() / 60;
    let tz = timezone::system_timezone()?;
    let monday = today - Duration::days(today.weekday().num_days_from_monday().into());
    let week = date_filter(monday, today);
    let previous = date_filter(monday - Duration::days(7), today - Duration::days(7));
    let year = date_filter(today - Duration::days(364), today);
    let all = StatsFilter::default();

    // This gate is outside measurement and prevents any schema migration on the copy.
    Ledger::open_read_only(&path, clock.clone())
        .and_then(|ledger| ledger.check_read_version())
        .map_err(|error| error.to_string())?;
    let client = StatsClient::new_with_fixed_clock(
        data.to_str().ok_or("invalid ledger directory")?.into(),
        Some(data.to_str().ok_or("invalid ledger directory")?.into()),
        now.timestamp_millis(),
    )?;
    let mut queries = BTreeMap::new();
    let mut sql = BTreeMap::<String, StatementProfile>::new();
    for (name, query, filter) in [
        ("summary", Query::Summary, &week),
        ("timeseriesDay", Query::Timeseries, &week),
        ("matrixDaySource", Query::Matrix, &week),
        ("breakdownSource", Query::Breakdown("source"), &year),
        ("breakdownModel", Query::Breakdown("model"), &all),
        ("breakdownProject", Query::Breakdown("project"), &all),
        (
            "breakdownSourceModel",
            Query::Breakdown("source_model"),
            &week,
        ),
        ("sessions", Query::Sessions, &week),
        ("requestList", Query::Requests, &week),
        ("comparison", Query::Comparison, &week),
        ("sources", Query::Sources, &all),
        ("pricing", Query::Pricing, &all),
    ] {
        let mut samples = Samples::new();
        let mut counts = BTreeMap::new();
        for run in 0..RUNS {
            query.public(&client, filter, &previous, offset, run, &mut samples)?;
            let ledger = measure(&mut samples, "ledgerOpenMs", || {
                Ledger::open(&path, clock.clone())
            })?;
            black_box(measure(&mut samples, "effectivePricesLoadMs", || {
                EffectivePrices::load(Some(data))
            }));
            let (value, trace) = traced(&ledger.db, || {
                measure(&mut samples, "serviceMs", || {
                    query.service(&ledger, filter, &previous, offset, &tz)
                })
            })?;
            let sqlite_ms = trace
                .statements
                .iter()
                .map(|(_, sample)| sample.sqlite_ms)
                .sum();
            let service_ms = *samples["serviceMs"].last().unwrap();
            samples.entry("sqlProfileMs").or_default().push(sqlite_ms);
            samples
                .entry("sqlWallMs")
                .or_default()
                .push(trace.sql_wall_ms);
            samples
                .entry("rustOutsideSqlMs")
                .or_default()
                .push(service_ms - trace.sql_wall_ms);
            for (statement, sample) in trace.statements {
                sql.entry(statement)
                    .or_default()
                    .runs
                    .entry(name)
                    .or_default()[run]
                    .push(sample);
            }
            if let Some(records) = value["totals"]["record_count"].as_u64() {
                counts.insert("scopedRecords", records);
            }
            query.convert(&mut samples, value)?;
            if matches!(query, Query::Summary | Query::Breakdown(_)) {
                // Use a fresh connection so both passes start with the same per-ledger caches.
                let ledger = Ledger::open(&path, clock.clone())?;
                match query {
                    Query::Summary => {
                        summary_phases(&ledger, filter, offset, &tz, today, &mut samples)?
                    }
                    Query::Breakdown(by) => {
                        let (rows, repriced) =
                            breakdown_phases(&ledger, filter, by, offset, &mut samples)?;
                        counts.insert("costRows", rows as u64);
                        counts.insert("repricedRows", repriced as u64);
                    }
                    _ => unreachable!(),
                }
            }
        }
        queries.insert(name, json!({"stages": metrics(samples), "counts": counts}));
    }
    let ledger = Ledger::open(&path, clock)?;
    for (statement, profile) in &mut sql {
        profile.plan = query_plan(&ledger.db, statement)?;
    }

    let day_number =
        |date: NaiveDate| date.year() * 10_000 + date.month() as i32 * 100 + date.day() as i32;
    Ok(json!({
        "version":1,
        "runsPerQuery":RUNS,
        "clockMs":now.timestamp_millis(),
        "offsetMinutes":offset,
        "weekFrom":day_number(monday),
        "weekTo":day_number(today),
        "previousFrom":day_number(monday - Duration::days(7)),
        "previousTo":day_number(today - Duration::days(7)),
        "yearFrom":day_number(today - Duration::days(364)),
        "queries":queries,
        "sql":sql,
    }))
}
