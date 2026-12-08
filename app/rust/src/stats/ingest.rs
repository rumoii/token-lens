pub use super::discovery::Environment;
#[cfg(test)]
#[path = "ingest_cache_tests.rs"]
mod cache_tests;
#[cfg(test)]
#[path = "ingest_oracle_tests.rs"]
mod oracle_tests;
#[cfg(test)]
use super::pricing;
use super::{
    adapters,
    clock::Clock,
    discovery,
    jscompat::{self, LocalZone},
    ledger::{
        replacement_targets, CachedFile, FileOutput, Ledger, Revisions, WriteCandidate,
        BATCH_COUNT_FIELDS,
    },
    lock::SyncLock,
    Error, Result,
};
#[path = "ingest_fingerprint.rs"]
mod fingerprint;
#[path = "ingest_index.rs"]
mod index;
use index::{SourceIndex, Summary};

use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct SyncPhases {
    discovery_ns: u64,
    #[serde(flatten)]
    adapter: adapters::ReadParsePhases,
    settle_ns: u64,
    cache_read_ns: u64,
    cache_fingerprint_ns: u64,
    cache_replay_check_ns: u64,
    cache_payload_read_ns: u64,
    cache_decoded_bytes: usize,
    cache_write_ns: u64,
    parsed_files: usize,
    cached_files: usize,
    skipped_files: usize,
    index_hits: usize,
    affected_files: usize,
    index_rebuilds: usize,
    index_memory_bytes: usize,
    index_ns: u64,
    write_ns: u64,
    write_records: usize,
    write_transactions: usize,
    write_skipped_files: usize,
    write_skip_check_ns: u64,
    timing_file_revisions_read_ns: u64,
    reprice_ns: u64,
    finish_run_ns: u64,
    total_ns: u64,
    files: usize,
    attempted: u64,
    sources: BTreeMap<String, SourcePhases>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SourcePhases {
    files: usize,
    discovery_ns: u64,
    total_ns: u64,
}

struct Parsed {
    file: String,
    records: Vec<Value>,
}

#[cfg(test)]
mod e4b_real_tests {
    use super::*;
    fn collect(root: &Path, name: Option<&str>, files: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(root).unwrap() {
            let entry = entry.unwrap();
            let ty = entry.file_type().unwrap();
            if ty.is_symlink() {
                continue;
            }
            if ty.is_dir() {
                collect(&entry.path(), name, files);
            } else if name.map_or_else(
                || entry.path().extension().is_some_and(|e| e == "jsonl"),
                |n| entry.file_name() == n,
            ) {
                files.push(entry.path());
            }
        }
    }
    fn numeric_methods(value: &mut Value) {
        if let Some(o) = value.as_object_mut() {
            if let Some(method) = o.get_mut("method") {
                *method = json!(match method.as_str().unwrap() {
                    "client_reported" => 1,
                    "log_timestamps" => 2,
                    "content_event_proxy" => 3,
                    _ => panic!("unknown method"),
                });
            }
            for v in o.values_mut() {
                numeric_methods(v);
            }
        } else if let Some(a) = value.as_array_mut() {
            for v in a {
                numeric_methods(v);
            }
        }
    }
    fn check_rates(actual: &Value, expected: &mut Value) {
        if let Some(o) = expected.as_object_mut() {
            for (k, v) in o {
                if k == "tokens_per_second" {
                    assert!((actual[k].as_f64().unwrap() - v.as_f64().unwrap()).abs() < 1e-10);
                    *v = actual[k].clone();
                } else {
                    check_rates(&actual[k], v);
                }
            }
        } else if let Some(a) = expected.as_array_mut() {
            assert_eq!(actual.as_array().unwrap().len(), a.len());
            for (i, v) in a.iter_mut().enumerate() {
                check_rates(&actual[i], v);
            }
        }
    }
    #[tokio::test]
    #[ignore = "Requires explicit read-only E4b source home and independent numeric audits"]
    async fn e4b_real_sources_adapter_ledger_ffi_match_independent_audits() {
        let home = std::path::PathBuf::from(std::env::var("TOKEN_LENS_E4B_LOG_HOME").unwrap());
        let audits = std::path::PathBuf::from(std::env::var("TOKEN_LENS_E4B_AUDITS").unwrap());
        for source in ["qwen", "pi", "opencode", "grok", "claude"] {
            let mut files = Vec::new();
            match source {
                "qwen" => collect(&home.join(".qwen/usage"), None, &mut files),
                "pi" => collect(&home.join(".pi/agent/sessions"), None, &mut files),
                "claude" => collect(&home.join(".claude/projects"), None, &mut files),
                "grok" => collect(
                    &home.join(".grok/sessions"),
                    Some("updates.jsonl"),
                    &mut files,
                ),
                "opencode" => files.push(home.join(".local/share/opencode/opencode.db")),
                _ => unreachable!(),
            }
            files.sort();
            let temp = tempfile::tempdir().unwrap();
            let snapshot_home = temp.path().join("snapshot");
            for file in &mut files {
                let copy = snapshot_home.join(file.strip_prefix(&home).unwrap());
                std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
                if source == "opencode" {
                    // A read-only connection captures committed WAL data consistently.
                    let db = rusqlite::Connection::open_with_flags(
                        &*file,
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                    )
                    .unwrap();
                    db.execute("VACUUM INTO ?", [copy.to_str().unwrap()])
                        .unwrap();
                } else {
                    // Both implementations consume exactly these bytes while live logs keep growing.
                    std::fs::write(&copy, std::fs::read(&*file).unwrap()).unwrap();
                }
                *file = copy;
            }
            let independent = std::process::Command::new("python")
                .arg(audits.join(format!("e4b-audit-{source}.py")))
                .env(
                    "TOKEN_LENS_E4B_AUDIT_HOME",
                    snapshot_home.canonicalize().unwrap(),
                )
                .output()
                .unwrap();
            if !independent.status.success() {
                let error = String::from_utf8_lossy(&independent.stderr);
                let category = [
                    "FileNotFoundError",
                    "OSError",
                    "SyntaxError",
                    "ValueError",
                    "KeyError",
                    "TypeError",
                ]
                .into_iter()
                .find(|kind| error.contains(kind))
                .unwrap_or("unknown");
                panic!("independent audit failed: {category}");
            }
            let expected: Value = serde_json::from_slice(&independent.stdout).unwrap();
            std::fs::write(
                audits.join(format!("e4b-audit-{source}.json")),
                &independent.stdout,
            )
            .unwrap();
            assert_eq!(files.len() as u64, expected["files"].as_u64().unwrap());
            let data = temp.path().join("data");
            let ledger = Ledger::open(&data.join("ledger.db"), Clock::System).unwrap();
            let mut parsed = Vec::new();
            for file in files {
                let identity = file.to_string_lossy().to_string();
                let (mut records, _) =
                    adapters::parse(source, &identity, &file, &LocalZone::Fixed(0)).unwrap();
                records.retain(|r| jscompat::truthy(&r["observed_at"]));
                parsed.push(Parsed {
                    file: identity,
                    records,
                });
            }
            let mut totals = json!({"counts":{"cross_file_copies":0},"anomalies":[]});
            let elsewhere = settle(&mut parsed, &mut totals, None);
            for file in parsed {
                let result = ledger
                    .batch(
                        &file.records,
                        Some(&file.file),
                        Some(adapters::parser_rev(source)),
                        elsewhere.get(&file.file).map_or(&[], Vec::as_slice),
                        super::pricing::cost_of,
                    )
                    .unwrap();
                assert_eq!(result["rejected"], 0);
            }
            let client = crate::api::stats::StatsClient::new_with_fixed_clock(
                data.to_string_lossy().into_owned(),
                Some(temp.path().join("home").to_string_lossy().into_owned()),
                1768478400000,
            )
            .unwrap();
            let result = client
                .breakdown("source".into(), Default::default(), 0)
                .unwrap();
            let mut timing =
                serde_json::to_value(result.groups[0].timing.as_ref().unwrap()).unwrap();
            if source == "grok" {
                timing = timing["turn"].clone();
            }
            numeric_methods(&mut timing);
            let mut expected_timing = expected["timing"].clone();
            check_rates(&timing, &mut expected_timing);
            assert_eq!(timing, expected_timing, "{source}");
            // Numeric values only: never emit records, identifiers, content, or source paths.
            println!("{}", serde_json::to_string(&timing).unwrap());
            client.shutdown().await;
        }
    }
}

fn settle(
    parsed: &mut [Parsed],
    totals: &mut Value,
    mut copy_stats: Option<&mut HashMap<usize, (usize, bool)>>,
) -> HashMap<String, Vec<String>> {
    let mut starts = Vec::new();
    let mut holders: Vec<(String, Vec<(usize, usize)>)> = Vec::new();
    let mut indexes = HashMap::new();
    for (file_index, file) in parsed.iter().enumerate() {
        starts.push(
            file.records
                .iter()
                .filter_map(|r| r["observed_at"].as_str())
                .min()
                .unwrap_or("")
                .to_owned(),
        );
        for (record_index, record) in file.records.iter().enumerate() {
            if record["kind"].as_str().unwrap_or("event") != "event" {
                continue;
            }
            let Some(key) = record["record_key"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let index = *indexes.entry(key.to_owned()).or_insert_with(|| {
                holders.push((key.to_owned(), Vec::new()));
                holders.len() - 1
            });
            if !holders[index].1.iter().any(|(i, _)| *i == file_index) {
                holders[index].1.push((file_index, record_index));
            }
        }
    }
    let mut elsewhere: HashMap<String, Vec<String>> = HashMap::new();
    let mut dropped: HashMap<usize, HashSet<String>> = HashMap::new();
    for (key, mut holders) in holders {
        if holders.len() < 2 {
            continue;
        }
        holders.sort_by(|(a, _), (b, _)| {
            jscompat::locale_compare(&starts[*a], &starts[*b])
                .then_with(|| jscompat::locale_compare(&parsed[*a].file, &parsed[*b].file))
        });
        let (owner, index) = holders[0];
        let mut kept = parsed[owner].records[index].clone();
        let mut replaces: Vec<Value> = kept["replaces"].as_array().cloned().unwrap_or_default();
        for (file_index, record_index) in &holders[1..] {
            let copy = &parsed[*file_index].records[*record_index];
            let file = &parsed[*file_index].file;
            let old = copy["replaces"].as_array().cloned().unwrap_or_default();
            for value in &old {
                if !replaces.contains(value) {
                    replaces.push(value.clone());
                }
            }
            let taken = elsewhere.entry(file.clone()).or_default();
            for value in std::iter::once(key.clone())
                .chain(old.iter().filter_map(|v| v.as_str().map(str::to_owned)))
            {
                if !taken.contains(&value) {
                    taken.push(value);
                }
            }
            dropped.entry(*file_index).or_default().insert(key.clone());
            totals["counts"]["cross_file_copies"] =
                json!(totals["counts"]["cross_file_copies"].as_i64().unwrap() + 1);
            let conflict = [
                "input_tokens",
                "output_tokens",
                "cache_read_tokens",
                "cache_write_tokens",
            ]
            .iter()
            .any(|f| copy[*f] != kept[*f]);
            if let Some(stats) = copy_stats.as_deref_mut() {
                let owner = stats.entry(owner).or_default();
                owner.0 += 1;
                owner.1 |= conflict;
            }
            if conflict {
                totals["anomalies"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!(format!(
                        "cross_file_conflict: {key} — {file} 的用量与 {} 不同，按后者计",
                        parsed[owner].file
                    )));
            }
        }
        if !replaces.is_empty() {
            kept["replaces"] = json!(replaces);
        }
        parsed[owner].records[index] = kept;
    }
    for (index, file) in parsed.iter_mut().enumerate() {
        if let Some(keys) = dropped.get(&index) {
            file.records.retain(|r| {
                !r["record_key"]
                    .as_str()
                    .is_some_and(|key| keys.contains(key))
            });
        }
    }
    elsewhere
}

#[cfg(test)]
pub fn sync(
    data: &Path,
    home: &Path,
    environment: &discovery::Environment,
    clock: Clock,
    zone: &LocalZone,
    cancel: &AtomicBool,
) -> Result<Value> {
    sync_profiled(
        data,
        home,
        environment,
        clock,
        zone,
        cancel,
        SyncOptions::default(),
    )
    .map(|(result, _)| result)
}

#[cfg(test)]
pub fn reread(
    data: &Path,
    home: &Path,
    environment: &discovery::Environment,
    clock: Clock,
    zone: &LocalZone,
    cancel: &AtomicBool,
) -> Result<Value> {
    sync_profiled(
        data,
        home,
        environment,
        clock,
        zone,
        cancel,
        SyncOptions::new(true),
    )
    .map(|(result, _)| result)
}

pub(crate) enum Progress<'a> {
    Discovering {
        first_sync: bool,
    },
    Discovered {
        files: usize,
    },
    Reading {
        source: &'a str,
        index: usize,
        total: usize,
        source_files: usize,
    },
    FilesProcessed {
        count: usize,
        parsed: bool,
    },
    SourceFinished(&'a str),
}

#[derive(Default)]
pub struct SyncExecutor {
    retained: Option<Retained>,
    budget_exceeded: bool,
    #[cfg(test)]
    memory_limit: Option<usize>,
}

struct Retained {
    ledger: Ledger,
    file: LedgerFile,
    stamp: (i64, u64),
    indexes: RoundIndexes,
}

// SQLite's Windows VFS opens main DB files without FILE_SHARE_DELETE. On Unix
// an open file can be replaced at the same path, so also track device/inode.
#[derive(PartialEq, Eq)]
struct LedgerFile {
    path: PathBuf,
    canonical: PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
}

impl LedgerFile {
    fn read(path: PathBuf) -> Result<Self> {
        let canonical = path.canonicalize()?;
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            let metadata = path.metadata()?;
            (metadata.dev(), metadata.ino())
        };
        Ok(Self {
            path,
            canonical,
            #[cfg(unix)]
            identity,
        })
    }
}

#[derive(Default)]
struct RoundIndexes {
    sources: HashMap<String, IndexedSource>,
    zone: Option<String>,
    usable: bool,
    publish: bool,
    budget_exceeded: bool,
    data_version: i64,
}

struct IndexedSource {
    revisions: Revisions,
    index: SourceIndex,
}

fn supports_index(source: &str) -> bool {
    matches!(source, "codex" | "claude")
}

impl RoundIndexes {
    fn bytes(&self) -> usize {
        self.sources
            .values()
            .map(|source| source.index.bytes())
            .sum()
    }

    fn check_external_write(&self, ledger: &Ledger) -> Result<()> {
        if ledger.data_version()? != self.data_version {
            return Err(Error("ledger changed during indexed sync".into()));
        }
        Ok(())
    }

    fn paths_are_disjoint(
        &self,
        files: &[(String, Vec<PathBuf>)],
        ledger: &Ledger,
    ) -> Result<bool> {
        let mut discovered = HashMap::new();
        for (source, files) in files {
            for file in files {
                if discovered
                    .insert(file.to_string_lossy(), source.as_str())
                    .is_some()
                {
                    return Ok(false);
                }
            }
        }
        for (source, state) in &self.sources {
            if state
                .index
                .owner_paths()
                .any(|path| discovered.get(path).is_some_and(|owner| *owner != source))
            {
                return Ok(false);
            }
        }
        for (source, files) in files.iter().filter(|(source, _)| supports_index(source)) {
            let previous = self.sources.get(source);
            let new: Vec<_> = files
                .iter()
                .map(|file| file.to_string_lossy())
                .filter(|file| {
                    !previous.is_some_and(|state| state.index.contains_file(file.as_ref()))
                })
                .collect();
            if new.is_empty() {
                continue;
            }
            let paths = serde_json::to_string(&new)?;
            let foreign: bool = ledger.db.prepare_cached(
                "SELECT EXISTS (
                    SELECT 1 FROM json_each(?1) p CROSS JOIN usage_records u ON u.source_file=p.value WHERE u.source!=?2
                 ) OR EXISTS (
                    SELECT 1 FROM usage_timings WHERE source!=?2 AND source_file IN (SELECT value FROM json_each(?1))
                 )",
            )?.query_row(rusqlite::params![paths, source], |row| row.get(0))?;
            if foreign {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

impl SyncExecutor {
    pub(crate) fn sync_triggered(
        &mut self,
        (data, home): (&Path, &Path),
        environment: &Environment,
        clock: Clock,
        cancel: &AtomicBool,
        trigger: &'static str,
        progress: &mut dyn FnMut(Progress<'_>),
    ) -> Result<Value> {
        let mut options = SyncOptions::new(trigger == "reread");
        options.trigger = Some(trigger);
        options.progress = Some(progress);
        // The CLI creates a fresh client for every command. Its idle sync can
        // skip straight from the v7 fingerprints without rebuilding an index.
        options.executor = (trigger != "cli").then_some(self);
        sync_profiled(
            data,
            home,
            environment,
            clock,
            &LocalZone::System,
            cancel,
            options,
        )
        .map(|(result, _)| result)
    }
}

// Rust-only entry point for the synthetic benchmark. Discovery uses no process overrides.
pub fn sync_benchmark(
    data: &Path,
    home: &Path,
    now_millis: i64,
    no_cache: bool,
) -> std::result::Result<(Value, Value), String> {
    let environment = Environment {
        platform: Environment::process().platform,
        ..Environment::default()
    };
    sync_profiled(
        data,
        home,
        &environment,
        Clock::Fixed(now_millis),
        &LocalZone::System,
        &AtomicBool::new(false),
        SyncOptions::new(no_cache),
    )
    .map_err(|error| error.to_string())
}

enum CacheUpdate {
    Keep,
    Reuse {
        fingerprint: String,
        replay: CacheReplay,
    },
    Invalidate,
    Store(CachedFile),
    MarkReplay(String),
}

// Older fingerprints still match the input and can reuse their payloads.
// Their replay classification needs one full source settlement.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CacheReplay {
    Unknown,
    Stable,
    Required,
}

impl CacheReplay {
    fn hit(input: &str, cached: &str) -> Option<Self> {
        match cached.strip_prefix(input)? {
            ";stable" => Some(Self::Stable),
            ";ordered" => Some(Self::Required),
            "" | ";events" | ";other" | ";replay" => Some(Self::Unknown),
            _ => None,
        }
    }

    fn mark_files(parsed: &[Parsed], updates: &mut [CacheUpdate]) {
        let mut keys = HashSet::new();
        for (file, update) in parsed.iter().zip(updates) {
            let mut replay = Self::Stable;
            for key in file.records.iter().filter_map(|r| r["record_key"].as_str()) {
                // After event settlement, repeated keys within or across files
                // can still advance revisions on each replay.
                if !key.is_empty() && !keys.insert(key) {
                    replay = Self::Required;
                }
            }
            match update {
                CacheUpdate::Store(cached) => cached.fingerprint.push_str(replay.suffix()),
                CacheUpdate::Reuse {
                    fingerprint,
                    replay: previous,
                } if *previous != replay => {
                    *update =
                        CacheUpdate::MarkReplay(std::mem::take(fingerprint) + replay.suffix());
                }
                _ => {}
            }
        }
    }

    fn suffix(self) -> &'static str {
        match self {
            Self::Stable => ";stable",
            Self::Required => ";ordered",
            Self::Unknown => unreachable!("only settled files are marked"),
        }
    }
}

#[derive(Default)]
struct SyncOptions<'a> {
    no_cache: bool,
    trigger: Option<&'static str>,
    progress: Option<&'a mut dyn FnMut(Progress<'_>)>,
    executor: Option<&'a mut SyncExecutor>,
    #[cfg(test)]
    revisions: Option<Revisions>,
    #[cfg(test)]
    after_parse: Option<fn(&Path)>,
    #[cfg(test)]
    after_commit: Option<&'a dyn Fn()>,
}

impl SyncOptions<'_> {
    fn new(no_cache: bool) -> Self {
        Self {
            no_cache,
            trigger: None,
            progress: None,
            executor: None,
            #[cfg(test)]
            revisions: None,
            #[cfg(test)]
            after_parse: None,
            #[cfg(test)]
            after_commit: None,
        }
    }
}

struct Input<'a> {
    path: &'a Path,
    file: String,
    fingerprint: Option<String>,
    hit: Option<CacheReplay>,
    had_cache: bool,
}

struct Loaded {
    output: Option<(FileOutput, CacheUpdate)>,
    anomaly: Option<String>,
    rejected: i64,
    parsed: bool,
}

struct InputReader<'a> {
    ledger: &'a Ledger,
    source: &'a str,
    zone: &'a LocalZone,
    preview: Option<&'a Path>,
    revisions: Revisions,
    #[cfg(test)]
    after_parse: Option<fn(&Path)>,
}

impl InputReader<'_> {
    fn read(&self, input: &Input<'_>, phases: &mut SyncPhases) -> Result<Loaded> {
        match discovery::preview_allowed(self.preview, input.path) {
            Ok(true) => {}
            check => {
                let anomaly = check.err().and_then(|error| {
                    let optional = adapters::uses_sqlite(self.source, input.path)
                        || adapters::optional_text_input(self.source)
                        || self.source == "continue"
                            && error.kind() == std::io::ErrorKind::NotFound;
                    (!optional).then(|| {
                        let error = Error::from(error);
                        format!("read_failed: {} {} — {error}", self.source, input.file)
                    })
                });
                let parsed = anomaly.is_some();
                phases.parsed_files += usize::from(parsed);
                return Ok(Loaded {
                    output: None,
                    anomaly,
                    rejected: 0,
                    parsed,
                });
            }
        }
        if let Some(replay) = input.hit {
            let start = Instant::now();
            let (output, bytes) = self.ledger.cached_file(self.source, &input.file)?;
            let elapsed = start.elapsed().as_nanos() as u64;
            phases.cache_read_ns += elapsed;
            phases.cache_payload_read_ns += elapsed;
            phases.cache_decoded_bytes += bytes;
            if let Some(output) = output {
                phases.cached_files += 1;
                return Ok(Loaded {
                    output: Some((
                        output,
                        CacheUpdate::Reuse {
                            fingerprint: input
                                .fingerprint
                                .clone()
                                .expect("cache hit requires a fingerprint"),
                            replay,
                        },
                    )),
                    anomaly: None,
                    rejected: 0,
                    parsed: false,
                });
            }
        }
        phases.parsed_files += 1;
        let result = adapters::parse_profiled(
            self.source,
            &input.file,
            input.path,
            self.zone,
            self.preview,
            &mut phases.adapter,
        );
        let (mut records, mut notes) = match result {
            Ok(output) => output,
            Err(error) => {
                return Ok(Loaded {
                    output: None,
                    anomaly: Some(format!(
                        "read_failed: {} {} — {error}",
                        self.source, input.file
                    )),
                    rejected: 0,
                    parsed: true,
                })
            }
        };
        #[cfg(test)]
        if let Some(after_parse) = self.after_parse {
            after_parse(input.path);
        }
        records.retain(|record| {
            if record.is_object() && !jscompat::truthy(&record["observed_at"]) {
                notes["bad_times"] = json!(notes["bad_times"].as_i64().unwrap() + 1);
                false
            } else {
                true
            }
        });
        let mut output = FileOutput {
            records,
            notes: serde_json::from_value(notes)?,
        };
        let rejected = output
            .notes
            .remove("rejected_missing_time")
            .unwrap_or_default();
        let anomaly = (rejected > 0).then(|| format!(
            "rejected: {} — {rejected} 条用量缺少 observed_at（回复步骤、下一步和会话元数据均无可用时间）", self.source,
        ));
        let mut update = if input.had_cache {
            CacheUpdate::Invalidate
        } else {
            CacheUpdate::Keep
        };
        if let Some(before) = &input.fingerprint {
            let start = Instant::now();
            let zone_after = fingerprint::zone_identity(self.zone);
            let after = fingerprint::fingerprint(
                self.source,
                input.path,
                zone_after.as_deref(),
                self.revisions,
                self.preview,
            );
            let elapsed = start.elapsed().as_nanos() as u64;
            phases.cache_read_ns += elapsed;
            phases.cache_fingerprint_ns += elapsed;
            if after.as_ref() == Some(before) {
                let start = Instant::now();
                update = CacheUpdate::Store(CachedFile {
                    fingerprint: before.clone(),
                    payload: serde_json::to_vec(&output)?,
                    replaces: output
                        .records
                        .iter()
                        .flat_map(replacement_targets)
                        .map(str::to_owned)
                        .collect(),
                });
                phases.cache_write_ns += start.elapsed().as_nanos() as u64;
            }
        }
        Ok(Loaded {
            output: Some((output, update)),
            anomaly,
            rejected,
            parsed: true,
        })
    }
}

fn merge_counts(totals: &mut Value, counts: impl IntoIterator<Item = (impl AsRef<str>, i64)>) {
    for (key, value) in counts {
        let key = key.as_ref();
        totals["counts"][key] = json!(totals["counts"][key].as_i64().unwrap_or(0) + value);
    }
}

fn sync_profiled(
    data: &Path,
    home: &Path,
    environment: &discovery::Environment,
    clock: Clock,
    zone: &LocalZone,
    cancel: &AtomicBool,
    mut options: SyncOptions<'_>,
) -> Result<(Value, Value)> {
    let started = Instant::now();
    let log = crate::diagnostics::RuntimeLog::new(data, Some(home));
    let preview_home = environment.preview.then(|| discovery::normalize(home));
    let preview_home = preview_home.as_deref();
    // Take ownership before any fallible work. An error or unwind drops proofs.
    let mut executor = options.executor.take();
    if options.no_cache {
        if let Some(executor) = &mut executor {
            executor.budget_exceeded = false;
        }
    }
    let budget_fallback = executor
        .as_ref()
        .is_some_and(|executor| executor.budget_exceeded);
    let memory_limit = index::MEMORY_LIMIT;
    #[cfg(test)]
    let memory_limit = executor
        .as_ref()
        .and_then(|executor| executor.memory_limit)
        .unwrap_or(memory_limit);
    let retained = executor
        .as_deref_mut()
        .and_then(|executor| executor.retained.take());
    let _lock = SyncLock::acquire(data)?;
    let ledger_path = data.join("ledger.db");
    let file_before = executor
        .as_ref()
        .and_then(|_| LedgerFile::read(ledger_path.clone()).ok());
    let mut indexes = RoundIndexes::default();
    let zone_identity = executor
        .as_ref()
        .and_then(|_| fingerprint::zone_identity(zone));
    let (ledger, data_version) = match retained {
        Some(mut previous)
            if file_before.as_ref() == Some(&previous.file)
                && previous.ledger.check_read_version().is_ok() =>
        {
            let prices = super::pricing::EffectivePrices::load(Some(data));
            let stamp = (
                previous.ledger.data_version()?,
                previous.ledger.db.total_changes(),
            );
            if stamp == previous.stamp
                && zone_identity.is_some()
                && previous.indexes.zone == zone_identity
                && previous.ledger.prices.version() == prices.version()
                && !options.no_cache
            {
                indexes = previous.indexes;
            }
            previous.ledger.prices = prices;
            previous.ledger.clock = clock;
            (previous.ledger, Some(stamp.0))
        }
        _ => (Ledger::open(&ledger_path, clock)?, None),
    };
    let opened_file = executor
        .as_ref()
        .and_then(|_| LedgerFile::read(ledger_path.clone()).ok());
    if executor.is_some() {
        indexes.data_version = match data_version {
            Some(version) => version,
            None => ledger.data_version()?,
        };
        indexes.zone = zone_identity;
        indexes.usable = !budget_fallback
            && indexes.zone.is_some()
            && !options.no_cache
            && opened_file.is_some()
            && file_before
                .as_ref()
                .is_none_or(|before| opened_file.as_ref() == Some(before));
        indexes.publish = indexes.usable;
        if indexes.usable
            && ledger.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM ingest_pending_sources)",
                [],
                |row| row.get::<_, bool>(0),
            )?
        {
            indexes.sources.clear();
        }
    }
    if let Some(progress) = options.progress.as_deref_mut() {
        progress(Progress::Discovering {
            first_sync: !ledger.has_successful_sync()?,
        });
    }
    let run = ledger.begin_run_triggered(options.trigger)?;
    let mut source_results = json!({});
    let result = (|| {
        let mut totals = json!({"attempted":0,"inserted":0,"updated":0,"unchanged":0,"rejected":0,"repriced":0,"counts":{"read_failed":0,"bad_lines":0,"bad_fields":0,"bad_times":0,"zero_usage":0,"cross_file_copies":0},"anomalies":[]});
        let mut phases = SyncPhases::default();
        let mut source_discovery = BTreeMap::new();
        let start = Instant::now();
        let discovered =
            discovery::discover_profiled(home, environment, Some(&mut source_discovery), false);
        phases.discovery_ns = start.elapsed().as_nanos() as u64;
        if indexes.usable {
            let start = Instant::now();
            // File-wide cleanup is keyed by path even across adapters.
            if !indexes.paths_are_disjoint(&discovered.files, &ledger)? {
                indexes.usable = false;
                indexes.sources.clear();
            }
            phases.index_ns += start.elapsed().as_nanos() as u64;
        }
        for issue in discovered.issues {
            if issue.unreadable_entries > 0 {
                indexes.publish = false;
            }
            let counts = issue
                .counts()
                .into_iter()
                .filter(|(_, count)| *count > 0)
                .map(|(kind, count)| (format!("discovery.{}.{kind}", issue.source), count as i64));
            merge_counts(&mut totals, counts);
            merge_counts(
                &mut totals,
                [("read_failed", issue.unreadable_entries as i64)],
            );
            if options.trigger.is_some() && issue.counts().into_iter().any(|(_, count)| count > 0) {
                source_results[format!("sync_source.{}", issue.source)] = json!(2);
            }
        }
        let total = discovered.files.len();
        if let Some(progress) = options.progress.as_deref_mut() {
            progress(Progress::Discovered {
                files: discovered.files.iter().map(|(_, files)| files.len()).sum(),
            });
        }
        for (index, (source, files)) in discovered.files.into_iter().enumerate() {
            if cancel.load(Ordering::Acquire) {
                return Err(Error("cancelled".into()));
            }
            let source_files = files.len();
            if let Some(progress) = options.progress.as_deref_mut() {
                progress(Progress::Reading {
                    source: &source,
                    index: index + 1,
                    total,
                    source_files,
                });
            }
            let source_started = Instant::now();
            let anomaly_count = totals["anomalies"].as_array().unwrap().len();
            phases.files += source_files;
            let mut process = || -> Result<()> {
                // SQLite adapters are always run. Cursor can have both SQLite and CSV inputs.
                let cache_source = !adapters::sqlite_only(&source);
                let revisions = Revisions {
                    usage: Some(adapters::parser_rev(&source)),
                    timing: adapters::timing_rev(&source),
                };
                #[cfg(test)]
                let revisions = options.revisions.unwrap_or(revisions);
                let start = Instant::now();
                let zone_before = cache_source
                    .then(|| fingerprint::zone_identity(zone))
                    .flatten();
                let mut previous = if cache_source {
                    ledger.cache_fingerprints(&source)?
                } else {
                    HashMap::new()
                };
                let mut candidates = Vec::with_capacity(source_files);
                for path in &files {
                    if cancel.load(Ordering::Acquire) {
                        return Err(Error("cancelled".into()));
                    }
                    let file = path.to_string_lossy().into_owned();
                    let cacheable = !adapters::uses_sqlite(&source, path);
                    let fingerprint = cacheable
                        .then(|| {
                            fingerprint::fingerprint(
                                &source,
                                path,
                                zone_before.as_deref(),
                                revisions,
                                preview_home,
                            )
                        })
                        .flatten();
                    let old = previous.remove(&file);
                    let hit = if options.no_cache {
                        None
                    } else {
                        fingerprint
                            .as_deref()
                            .zip(old.as_deref())
                            .and_then(|(input, cached)| CacheReplay::hit(input, cached))
                    };
                    candidates.push(Input {
                        path,
                        file,
                        fingerprint,
                        hit,
                        had_cache: old.is_some(),
                    });
                }
                let fingerprint_ns = start.elapsed().as_nanos() as u64;
                let target = executor.is_some()
                    && !budget_fallback
                    && !indexes.budget_exceeded
                    && supports_index(&source);
                let indexed = indexes.usable && target;
                let mut remove: Vec<String> = previous.into_keys().collect();
                let mut state = indexes.sources.remove(&source).filter(|state| {
                    indexed
                        && state.revisions == revisions
                        && state.index.compatible(&candidates, &remove)
                });
                if state.is_some()
                    && candidates
                        .iter()
                        .filter(|input| input.hit.is_none())
                        .count()
                        + remove.len()
                        > source_files / 2
                {
                    state = None;
                }
                let reader = InputReader {
                    ledger: &ledger,
                    source: &source,
                    zone,
                    preview: preview_home,
                    revisions,
                    #[cfg(test)]
                    after_parse: options.after_parse,
                };
                let mut staged = HashMap::new();
                let mut changed = HashMap::new();
                let mut affected = None;
                if let Some(previous) = &state {
                    for input in candidates.iter().filter(|input| input.hit.is_none()) {
                        if cancel.load(Ordering::Acquire) {
                            return Err(Error("cancelled".into()));
                        }
                        let loaded = reader.read(input, &mut phases)?;
                        changed.insert(
                            input.file.clone(),
                            loaded
                                .output
                                .as_ref()
                                .map(|(output, _)| Summary::new(output)),
                        );
                        staged.insert(input.file.clone(), loaded);
                    }
                    let start = Instant::now();
                    affected = previous.index.affected(&changed, &remove, source_files);
                    phases.index_ns += start.elapsed().as_nanos() as u64;
                    if affected.is_none() {
                        state = None;
                    }
                }
                let replay_started = Instant::now();
                let skip = if let Some(affected) = &affected {
                    affected.files.is_empty()
                } else {
                    (!target || source_files == 0)
                        && cache_source
                        && !options.no_cache
                        && remove.is_empty()
                        && candidates
                            .iter()
                            .all(|input| input.hit == Some(CacheReplay::Stable))
                        && !ledger.cache_needs_replay(&source)?
                };
                let replay_ns = replay_started.elapsed().as_nanos() as u64;
                phases.cache_read_ns += fingerprint_ns + replay_ns;
                phases.cache_fingerprint_ns += fingerprint_ns;
                phases.cache_replay_check_ns += replay_ns;
                if skip {
                    phases.skipped_files += source_files;
                    if source_files > 0 {
                        if let Some(progress) = options.progress.as_deref_mut() {
                            progress(Progress::FilesProcessed {
                                count: source_files,
                                parsed: false,
                            });
                        }
                    }
                    if let Some(state) = state {
                        indexes.sources.insert(source.clone(), state);
                    }
                    return Ok(());
                }

                let mut parsed = Vec::new();
                let mut updates = Vec::new();
                let mut summaries = Vec::new();
                let mut complete = true;
                let mut summary_bytes = 0;
                let mut omitted = (0, 0, 0);
                for (order, input) in candidates.into_iter().enumerate() {
                    if cancel.load(Ordering::Acquire) {
                        return Err(Error("cancelled".into()));
                    }
                    let file = input.file.as_str();
                    if let Some(skipped) = affected
                        .as_ref()
                        .filter(|affected| !affected.files.contains(file))
                        .and(state.as_mut())
                        .and_then(|state| state.index.summary_mut(file))
                    {
                        merge_counts(
                            &mut totals,
                            skipped
                                .notes
                                .iter()
                                .filter(|(_, count)| **count != 0)
                                .map(|(key, count)| (key, *count)),
                        );
                        omitted.0 += 1;
                        omitted.1 += skipped.attempted as u64;
                        omitted.2 += skipped.copies as i64;
                        skipped.order = order;
                        if let Some(progress) = options.progress.as_deref_mut() {
                            progress(Progress::FilesProcessed {
                                count: 1,
                                parsed: false,
                            });
                        }
                        continue;
                    }
                    if indexed {
                        phases.affected_files += 1;
                    }
                    let loaded = match staged.remove(file) {
                        Some(loaded) => loaded,
                        None => reader.read(&input, &mut phases)?,
                    };
                    if affected.is_some() && input.hit.is_some() && loaded.parsed {
                        return Err(Error("indexed cache payload unavailable".into()));
                    }
                    if let Some(progress) = options.progress.as_deref_mut() {
                        progress(Progress::FilesProcessed {
                            count: 1,
                            parsed: loaded.parsed,
                        });
                    }
                    if let Some(note) = loaded.anomaly {
                        for field in ["attempted", "rejected"] {
                            totals[field] =
                                json!(totals[field].as_i64().unwrap() + loaded.rejected);
                        }
                        if loaded.output.is_none() {
                            merge_counts(&mut totals, [("read_failed", 1)]);
                        }
                        log.write(
                            "WARN",
                            "sync",
                            &crate::diagnostics::safe_anomaly(&note, &files),
                        );
                        totals["anomalies"]
                            .as_array_mut()
                            .unwrap()
                            .push(json!(note));
                    }
                    if let Some((output, update)) = loaded.output {
                        if indexed && complete && indexes.publish {
                            complete &=
                                matches!(update, CacheUpdate::Reuse { .. } | CacheUpdate::Store(_));
                            let mut summary = changed
                                .remove(file)
                                .flatten()
                                .unwrap_or_else(|| Summary::new(&output));
                            summary.order = order;
                            summary_bytes += summary.staging_bytes();
                            if summary_bytes > memory_limit {
                                indexes.budget_exceeded = true;
                                complete = false;
                                summaries.clear();
                            } else {
                                summaries.push(summary);
                            }
                        }
                        merge_counts(&mut totals, output.notes);
                        parsed.push(Parsed {
                            file: input.file,
                            records: output.records,
                        });
                        updates.push(update);
                    } else {
                        complete = false;
                        if input.had_cache {
                            remove.push(input.file);
                        }
                    }
                }
                if omitted.0 > 0 {
                    phases.index_hits += omitted.0;
                    for field in ["attempted", "unchanged"] {
                        totals[field] = json!(totals[field].as_u64().unwrap() + omitted.1);
                    }
                    merge_counts(&mut totals, [("cross_file_copies", omitted.2)]);
                    merge_counts(&mut totals, BATCH_COUNT_FIELDS.map(|key| (key, 0)));
                }
                if cancel.load(Ordering::Acquire) {
                    return Err(Error("cancelled".into()));
                }
                if indexed {
                    indexes.check_external_write(&ledger)?;
                }
                let track_source = cache_source
                    && (source_files > 0
                        || !remove.is_empty()
                        || ledger.cache_needs_replay(&source)?);
                if track_source {
                    let start = Instant::now();
                    let remove: Vec<_> = remove.iter().map(String::as_str).collect();
                    ledger.cache_begin_source(&source, &remove)?;
                    phases.cache_write_ns += start.elapsed().as_nanos() as u64;
                }
                let previous_anomalies = totals["anomalies"].as_array().unwrap().len();
                let start = Instant::now();
                let mut copies = HashMap::new();
                let elsewhere = settle(&mut parsed, &mut totals, indexed.then_some(&mut copies));
                phases.settle_ns += start.elapsed().as_nanos() as u64;
                if track_source {
                    let start = Instant::now();
                    CacheReplay::mark_files(&parsed, &mut updates);
                    phases.cache_write_ns += start.elapsed().as_nanos() as u64;
                }
                for note in totals["anomalies"].as_array().unwrap()[previous_anomalies..]
                    .iter()
                    .filter_map(Value::as_str)
                {
                    log.write(
                        "WARN",
                        "sync",
                        &crate::diagnostics::safe_anomaly(note, &files),
                    );
                }
                let cancelled = || cancel.load(Ordering::Acquire);
                let timing_current = state
                    .as_ref()
                    .is_some_and(|state| state.index.timing_current);
                let write_candidates = |certified: &[bool]| {
                    parsed
                        .iter()
                        .zip(&updates)
                        .enumerate()
                        .map(|(index, (file, update))| WriteCandidate {
                            file: &file.file,
                            records: &file.records,
                            elsewhere: elsewhere.get(&file.file).map_or(&[], Vec::as_slice),
                            cache_unchanged: if certified.is_empty() {
                                matches!(update, CacheUpdate::Keep | CacheUpdate::Reuse { .. })
                            } else {
                                !certified[index]
                            },
                        })
                        .collect::<Vec<_>>()
                };
                let write_skips = if options.no_cache {
                    None
                } else {
                    let start = Instant::now();
                    let skips = ledger.write_skips(
                        &write_candidates(&[]),
                        revisions,
                        timing_current,
                        cancelled,
                    )?;
                    phases.write_skip_check_ns += start.elapsed().as_nanos() as u64;
                    Some(skips)
                };
                let mut certified = vec![false; if indexed { parsed.len() } else { 0 }];
                for (index, (file, update)) in parsed.iter().zip(&updates).enumerate() {
                    if let Some(skips) = &write_skips {
                        if cancelled() {
                            return Err(Error("cancelled".into()));
                        }
                        let start = Instant::now();
                        let skip = skips.contains(index, &ledger)?;
                        phases.write_skip_check_ns += start.elapsed().as_nanos() as u64;
                        if skip {
                            if indexed {
                                certified[index] = true;
                            }
                            if phases.write_skipped_files == 0 {
                                merge_counts(&mut totals, BATCH_COUNT_FIELDS.map(|key| (key, 0)));
                            }
                            phases.write_skipped_files += 1;
                            for field in ["attempted", "unchanged"] {
                                totals[field] = json!(
                                    totals[field].as_u64().unwrap() + file.records.len() as u64
                                );
                            }
                            continue;
                        }
                    }
                    let start = Instant::now();
                    let cache_before = phases.cache_write_ns;
                    let (stats, timing_file_revisions_read_ns) = ledger.batch_with_commit(
                        &file.records,
                        (
                            Some(&file.file),
                            revisions,
                            elsewhere.get(&file.file).map(Vec::as_slice).unwrap_or(&[]),
                        ),
                        |record| ledger.prices.cost_of(record),
                        cancelled,
                        |transaction| {
                            let start = Instant::now();
                            match update {
                                CacheUpdate::Keep | CacheUpdate::Reuse { .. } => return Ok(()),
                                CacheUpdate::Invalidate => {
                                    Ledger::write_ingest_file(
                                        transaction,
                                        &source,
                                        &file.file,
                                        None,
                                    )?;
                                }
                                CacheUpdate::Store(cached) => {
                                    Ledger::write_ingest_file(
                                        transaction,
                                        &source,
                                        &file.file,
                                        Some(cached),
                                    )?;
                                }
                                CacheUpdate::MarkReplay(fingerprint) => {
                                    Ledger::mark_ingest_file(
                                        transaction,
                                        &source,
                                        &file.file,
                                        fingerprint,
                                    )?;
                                }
                            }
                            phases.cache_write_ns += start.elapsed().as_nanos() as u64;
                            Ok(())
                        },
                    )?;
                    #[cfg(test)]
                    if let Some(after_commit) = options.after_commit {
                        after_commit();
                    }
                    phases.write_ns += (start.elapsed().as_nanos() as u64)
                        .saturating_sub(phases.cache_write_ns - cache_before);
                    phases.write_records += file.records.len();
                    phases.write_transactions += 1;
                    phases.timing_file_revisions_read_ns += timing_file_revisions_read_ns;
                    for note in stats["anomalies"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        log.write(
                            "WARN",
                            "sync",
                            &crate::diagnostics::safe_anomaly(note, &files),
                        );
                    }
                    for field in ["attempted", "inserted", "updated", "unchanged", "rejected"] {
                        totals[field] =
                            json!(totals[field].as_i64().unwrap() + stats[field].as_i64().unwrap());
                    }
                    for (key, value) in stats["counts"].as_object().unwrap() {
                        totals["counts"][key] = json!(
                            totals["counts"][key].as_i64().unwrap_or(0) + value.as_i64().unwrap()
                        );
                    }
                    totals["anomalies"]
                        .as_array_mut()
                        .unwrap()
                        .extend(stats["anomalies"].as_array().unwrap().clone());
                }
                if indexed {
                    indexes.check_external_write(&ledger)?;
                    indexes.publish &= complete;
                    if complete && indexes.publish && source_files > 0 {
                        let proof_started = Instant::now();
                        let post = ledger.write_skips(
                            &write_candidates(&certified),
                            revisions,
                            timing_current,
                            cancelled,
                        )?;
                        phases.write_skip_check_ns += proof_started.elapsed().as_nanos() as u64;
                        let index_started = Instant::now();
                        let source_limit = memory_limit.saturating_sub(indexes.bytes());
                        let rebuild = state.is_none();
                        let mut source_index = state.map(|state| state.index).unwrap_or_default();
                        for file in &remove {
                            source_index.remove(file);
                        }
                        for (index, (file, mut summary)) in parsed.iter().zip(summaries).enumerate()
                        {
                            let (count, conflict) = copies.get(&index).copied().unwrap_or_default();
                            summary.attempted = file.records.len();
                            summary.copies = count;
                            summary.replay =
                                conflict || !(certified[index] || post.contains(index, &ledger)?);
                            source_index.put(&file.file, summary);
                            if source_index.bytes() > source_limit {
                                break;
                            }
                        }
                        let within_budget = source_index.bytes() <= source_limit;
                        indexes.publish = within_budget
                            && source_index.refresh_owners(
                                &ledger,
                                &source,
                                revisions,
                                affected.as_ref(),
                                source_limit,
                                cancelled,
                            )?;
                        indexes.budget_exceeded =
                            !within_budget || source_index.bytes() > source_limit;
                        phases.index_ns += index_started.elapsed().as_nanos() as u64;
                        if indexes.publish {
                            if rebuild {
                                phases.index_rebuilds += 1;
                            }
                            indexes.sources.insert(
                                source.clone(),
                                IndexedSource {
                                    revisions,
                                    index: source_index,
                                },
                            );
                        }
                    }
                }
                if track_source {
                    let start = Instant::now();
                    ledger.cache_finish_source(&source)?;
                    phases.cache_write_ns += start.elapsed().as_nanos() as u64;
                }
                Ok(())
            };
            let processed = process();
            if options.trigger.is_some() && (source_files > 0 || processed.is_err()) {
                let had_anomaly = totals["anomalies"].as_array().unwrap().len() > anomaly_count;
                let result = &mut source_results[format!("sync_source.{source}")];
                *result = json!(if processed.is_err() {
                    3
                } else if had_anomaly || *result == 2 {
                    2
                } else {
                    1
                });
            }
            processed?;
            if source_files > 0 {
                if let Some(progress) = options.progress.as_deref_mut() {
                    progress(Progress::SourceFinished(&source));
                }
            }
            let discovery_ns = source_discovery.remove(&source).unwrap_or_default();
            phases.sources.insert(
                source,
                SourcePhases {
                    files: source_files,
                    discovery_ns,
                    total_ns: discovery_ns + source_started.elapsed().as_nanos() as u64,
                },
            );
        }
        if cancel.load(Ordering::Acquire) {
            return Err(Error("cancelled".into()));
        }
        if indexes.usable {
            indexes.check_external_write(&ledger)?;
        }
        let start = Instant::now();
        let repriced = ledger.reprice_cancellable(
            ledger.prices.version(),
            |record| ledger.prices.cost_of(record),
            || cancel.load(Ordering::Acquire),
        )?;
        phases.reprice_ns = start.elapsed().as_nanos() as u64;
        totals["repriced"] = json!(repriced);
        totals["parsedFiles"] = json!(phases.parsed_files);
        totals["cachedFiles"] = json!(phases.cached_files + phases.index_hits);
        totals["skippedFiles"] = json!(phases.skipped_files);
        if indexes.usable {
            indexes.check_external_write(&ledger)?;
            if indexes.publish && fingerprint::zone_identity(zone) == indexes.zone {
                phases.index_memory_bytes = indexes.bytes();
            } else {
                indexes.publish = false;
            }
        }
        let start = Instant::now();
        let counts = totals["counts"].clone();
        totals["counts"]
            .as_object_mut()
            .unwrap()
            .extend(source_results.as_object().unwrap().clone());
        ledger.finish_run(
            run,
            if totals["anomalies"].as_array().unwrap().is_empty() {
                "ok"
            } else {
                "completed_with_anomalies"
            },
            &totals,
        )?;
        totals["counts"] = counts;
        phases.finish_run_ns = start.elapsed().as_nanos() as u64;
        let file_count = phases.files;
        totals["fileCount"] = json!(file_count);
        let duration = started.elapsed();
        totals["durationMs"] = json!(duration.as_millis() as u64);
        phases.total_ns = duration.as_nanos() as u64;
        phases.attempted = totals["attempted"].as_u64().unwrap();
        log.write("INFO", "sync", &format!("end durationMs={} files={file_count} attempted={} inserted={} updated={} unchanged={} rejected={} counts={}", totals["durationMs"], totals["attempted"], totals["inserted"], totals["updated"], totals["unchanged"], totals["rejected"], totals["counts"]));
        let phases = json!(phases);
        log.write("INFO", "sync", &format!("phases {phases}"));
        Ok((totals, phases))
    })();
    if let Err(error) = &result {
        let _ = ledger.fail_run_with_results(
            run,
            &error.to_string(),
            options.trigger.map(|_| &source_results),
        );
        log.write(
            if error.0 == "cancelled" {
                "INFO"
            } else {
                "ERROR"
            },
            "sync",
            &format!(
                "end status={} durationMs={}",
                crate::diagnostics::error_kind(&error.0),
                started.elapsed().as_millis()
            ),
        );
    }
    if let Some(executor) = executor {
        if result.is_ok() && indexes.budget_exceeded {
            // Further rounds use the second-stage path until reread or a new executor.
            executor.budget_exceeded = true;
        }
        if result.is_ok() && indexes.usable && indexes.publish && !cancel.load(Ordering::Acquire) {
            if let Some(file) =
                opened_file.filter(|file| LedgerFile::read(ledger_path).ok().as_ref() == Some(file))
            {
                executor.retained = Some(Retained {
                    stamp: (indexes.data_version, ledger.db.total_changes()),
                    file,
                    ledger,
                    indexes,
                });
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::native_golden_path;
    #[test]
    fn sync_reports_phases_and_counts_without_paths() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("private-synthetic-home");
        let data = directory.path().join("data");
        let log_file = home.join(".claude/projects/synthetic.jsonl");
        std::fs::create_dir_all(log_file.parent().unwrap()).unwrap();
        let text = r#"{"sessionId":"session","timestamp":"2026-01-15T01:00:00Z","message":{"id":"message","model":"claude-opus-5-5","usage":{"input_tokens":10,"output_tokens":2}}}"#;
        std::fs::write(&log_file, text).unwrap();

        let result = sync(
            &data,
            &home,
            &discovery::Environment::default(),
            Clock::Fixed(1768478400000),
            &LocalZone::Fixed(0),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(crate::diagnostics::flush_runtime_log(
            std::time::Duration::from_secs(5)
        ));
        let log = std::fs::read_dir(data.join("logs"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "log"))
            .map(|path| std::fs::read_to_string(path).unwrap())
            .expect("sync runtime log");
        let (end, phases) = log
            .lines()
            .zip(log.lines().skip(1))
            .find(|(end, phases)| end.contains("end durationMs=") && phases.contains("phases "))
            .expect("phase summary follows sync end");
        assert!(end.contains("attempted=1"));
        assert!(phases.contains("INFO"));
        assert!(!phases.contains("private-synthetic-home"));
        assert!(!phases.contains("synthetic.jsonl"));
        let phases: Value = serde_json::from_str(phases.split_once("phases ").unwrap().1).unwrap();
        assert_eq!(phases["files"], result["fileCount"]);
        assert_eq!(phases["attempted"], result["attempted"]);
        assert_eq!(phases["sources"]["claude"]["files"], 1);
        assert_eq!(phases["readFiles"], 1);
        assert_eq!(phases["readBytes"], text.len());
        assert_eq!(phases["parsedFiles"], 1);
        assert_eq!(phases["sqliteFiles"], 0);
        assert_eq!(phases["decompressedFiles"], 0);
        assert_eq!(phases["writeRecords"], 1);
        assert_eq!(phases["writeTransactions"], 1);
        assert_eq!(phases["cachePayloadReadNs"], 0);
        assert_eq!(phases["cacheDecodedBytes"], 0);
        let timing_read_ns = phases["timingFileRevisionsReadNs"].as_u64().unwrap();
        assert!(timing_read_ns > 0 && timing_read_ns <= phases["writeNs"].as_u64().unwrap());
        let phase_ns: u64 = [
            "discoveryNs",
            "readNs",
            "decompressNs",
            "parseNs",
            "sqliteNs",
            "cacheFingerprintNs",
            "cacheReplayCheckNs",
            "cachePayloadReadNs",
            "settleNs",
            "writeSkipCheckNs",
            "writeNs",
            "repriceNs",
            "finishRunNs",
        ]
        .iter()
        .map(|key| phases[key].as_u64().unwrap())
        .sum();
        assert!(phase_ns <= phases["totalNs"].as_u64().unwrap());
    }

    #[test]
    fn warm_sync_counts_cached_payload_and_exports_the_same_phases() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let data = directory.path().join("data");
        let logs = home.join(".codex/sessions");
        std::fs::create_dir_all(&logs).unwrap();
        let text = r#"{"type":"token_usage_record","timestamp":"2026-01-15T01:00:00Z","payload":{"session_id":"session","response_id":"resp_synthetic_original","usage":{"model":"gpt-5.3-codex","input_tokens":10,"output_tokens":2}}}"#;
        std::fs::write(logs.join("rollout-original.jsonl"), text).unwrap();
        let env = Environment::default();
        let clock = Clock::Fixed(1768478400000);
        let run = || {
            sync_profiled(
                &data,
                &home,
                &env,
                clock.clone(),
                &LocalZone::Fixed(0),
                &AtomicBool::new(false),
                SyncOptions::default(),
            )
            .unwrap()
        };
        run();
        let ledger = Ledger::open(&data.join("ledger.db"), clock.clone()).unwrap();
        let blob_bytes: i64 = ledger
            .db
            .query_row("SELECT length(payload) FROM ingest_files", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(blob_bytes > 0);
        std::fs::write(
            logs.join("rollout-changed.jsonl"),
            text.replace("resp_synthetic_original", "resp_synthetic_other"),
        )
        .unwrap();
        let (result, phases) = run();
        assert_eq!(result["cachedFiles"], 1);
        assert_eq!(result["parsedFiles"], 1);
        assert_eq!(phases["cacheDecodedBytes"], blob_bytes);
        assert!(phases["cachePayloadReadNs"].as_u64().unwrap() > 0);
        let cache_read_ns: u64 = [
            "cacheFingerprintNs",
            "cacheReplayCheckNs",
            "cachePayloadReadNs",
        ]
        .iter()
        .map(|key| phases[key].as_u64().unwrap())
        .sum();
        assert_eq!(phases["cacheReadNs"], cache_read_ns);
        assert_eq!(result["attempted"], 2);
        assert_eq!(result["unchanged"], 1);
        assert_eq!(phases["writeTransactions"], 1);
        assert_eq!(phases["writeRecords"], 1);
        assert_eq!(phases["writeSkippedFiles"], 1);

        let export = crate::diagnostics::RuntimeLog::new(&data, Some(&home))
            .export(&ledger, &directory.path().join("export"), &home, &env)
            .unwrap();
        let text = std::fs::read_to_string(export).unwrap();
        let (_, exported) = text
            .lines()
            .rev()
            .find_map(|line| line.split_once("phases "))
            .expect("warm phase summary in diagnostic export");
        let exported: Value = serde_json::from_str(exported).unwrap();
        assert_eq!(exported, phases);
    }

    #[test]
    fn ingestion_matches_node() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/parity");
        for (input, output) in [
            ("ingest-a.jsonl", ".claude/projects/a.jsonl"),
            ("ingest-b.jsonl", ".claude/projects/b.jsonl"),
            ("ingest-codex.jsonl", ".codex/sessions/rollout-test.jsonl"),
        ] {
            let file = home.join(output);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::copy(fixtures.join(input), file).unwrap();
        }
        let cancel = AtomicBool::new(false);
        for line in include_str!("../../tests/golden/ingest.jsonl").lines() {
            let row: Value = serde_json::from_str(line).unwrap();
            if row["type"] == "run" {
                let mut result = reread(
                    &directory.path().join("data"),
                    &home,
                    &discovery::Environment::default(),
                    Clock::Fixed(1768478400000),
                    &LocalZone::Fixed(480),
                    &cancel,
                )
                .unwrap();
                result["durationMs"] = json!("<volatile>");
                assert_eq!(result, row["expected"]);
            }
        }
        let ledger = Ledger::open(
            &directory.path().join("data/ledger.db"),
            Clock::Fixed(1768478400000),
        )
        .unwrap();
        let mut actual = super::super::ledger::rows(
            &ledger.db,
            "SELECT * FROM usage_records ORDER BY record_key",
            &[],
        )
        .unwrap();
        for row in &mut actual {
            row.as_object_mut().unwrap().remove("id");
            row["ingested_at"] = json!("<volatile>");
            row["source_file"] =
                json!(&row["source_file"].as_str().unwrap()[home.to_string_lossy().len() + 1..]);
        }
        let mut expected: Vec<Value> = include_str!("../../tests/golden/ingest.jsonl")
            .lines()
            .map(|s| serde_json::from_str::<Value>(s).unwrap())
            .filter(|r| r["type"] == "ledger_row")
            .map(|r| r["expected"].clone())
            .collect();
        for row in &mut expected {
            super::super::update_golden_price_version(row);
            let source_file = native_golden_path(row["source_file"].as_str().unwrap());
            if row["source"] == "codex" {
                // Explicit Rust-only short-ID divergence; Node golden and all other fields stay pinned.
                assert_eq!(row["record_key"], "codex|codex-s|response-local");
                assert_eq!(row["parser_rev"], 4);
                // The short-ID fallback hashes the native absolute path of the fixture.
                let file = home.join(&source_file);
                row["record_key"] = json!(format!(
                    "codex|codex-s|{}:2",
                    adapters::file_tag(file.to_str().unwrap())
                ));
                row["parser_rev"] = json!(5);
            }
            row["source_file"] = json!(source_file);
        }
        assert_eq!(actual, expected);
    }
    #[test]
    fn corrupt_file_is_discarded_and_cancel_releases_lock() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().join("home");
        let logs = home.join(".codex").join("sessions");
        std::fs::create_dir_all(&logs).unwrap();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/parity");
        std::fs::copy(
            fixtures.join("zstd-garbage.bin"),
            logs.join("rollout-broken.jsonl.zst"),
        )
        .unwrap();
        let data = directory.path().join("data");
        let cancel = AtomicBool::new(false);
        let result = sync(
            &data,
            &home,
            &discovery::Environment::default(),
            Clock::Fixed(1768478400000),
            &LocalZone::Fixed(480),
            &cancel,
        )
        .unwrap();
        assert_eq!(result["counts"]["read_failed"], 1);
        assert_eq!(result["attempted"], 0);
        cancel.store(true, Ordering::Release);
        assert_eq!(
            sync(
                &data,
                &home,
                &discovery::Environment::default(),
                Clock::Fixed(1768478400000),
                &LocalZone::Fixed(480),
                &cancel
            )
            .unwrap_err()
            .0,
            "cancelled"
        );
        drop(SyncLock::acquire(&data).unwrap());
        let ledger = Ledger::open(&data.join("ledger.db"), Clock::System).unwrap();
        assert_eq!(ledger.last_run().unwrap()["status"], "failed");
        assert_eq!(ledger.totals(&json!({})).unwrap()["record_count"], 0);
    }
}
