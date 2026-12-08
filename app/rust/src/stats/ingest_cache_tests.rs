use super::*;
use std::fs;

#[path = "continue_sync_tests.rs"]
mod continue_sync_tests;

struct Fixture {
    root: tempfile::TempDir,
    home: std::path::PathBuf,
    data: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let data = root.path().join("data");
        Self { root, home, data }
    }

    fn file(&self, relative: &str, bytes: impl AsRef<[u8]>) -> std::path::PathBuf {
        let path = self.home.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        path
    }

    fn run(&self, zone: i32) -> Value {
        sync(
            &self.data,
            &self.home,
            &Environment::default(),
            Clock::Fixed(1768478400000),
            &LocalZone::Fixed(zone),
            &AtomicBool::new(false),
        )
        .unwrap()
    }

    fn ledger(&self) -> Ledger {
        Ledger::open(&self.data.join("ledger.db"), Clock::Fixed(1768478400000)).unwrap()
    }
}

const QWEN: &str = r#"{"sessionId":"synthetic","id":"request","timestamp":"2026-01-15T12:00:00","model":"qwen3-coder","inputTokens":100,"outputTokens":20,"apiDurationMs":800}"#;
const QWEN_PATH: &str = ".qwen/usage/token-usage-synthetic.jsonl";

#[test]
fn trial_progress_counts_unchanged_skipped_files() {
    let fixture = Fixture::new();
    fixture.file(QWEN_PATH, QWEN);
    fixture.run(0);
    let mut files = 0;
    let mut completed = false;
    let mut progress = |event: Progress<'_>| match event {
        Progress::Discovered { files } => assert_eq!(files, 1),
        Progress::Reading {
            source: "qwen",
            source_files,
            ..
        } => assert_eq!(source_files, 1),
        Progress::FilesProcessed { count, parsed } => {
            assert!(!parsed);
            files += count;
        }
        Progress::SourceFinished(source) => {
            assert_eq!(source, "qwen");
            assert_eq!(files, 1);
            completed = true;
        }
        _ => {}
    };
    let result = sync_profiled(
        &fixture.data,
        &fixture.home,
        &Environment::default(),
        Clock::Fixed(1768478400000),
        &LocalZone::Fixed(0),
        &AtomicBool::new(false),
        SyncOptions {
            progress: Some(&mut progress),
            ..SyncOptions::default()
        },
    )
    .unwrap()
    .0;
    assert_eq!(result["parsedFiles"], 0);
    assert_eq!(files, 1);
    assert!(completed);
}

#[test]
fn trial_cancel_after_a_committed_file_resumes_without_reparsing() {
    let fixture = Fixture::new();
    for index in 0..3 {
        fixture.file(
            &format!(".qwen/usage/token-usage-{index}.jsonl"),
            QWEN.replace("\"request\"", &format!("\"request-{index}\"")),
        );
    }
    let cancel = AtomicBool::new(false);
    let result = sync_profiled(
        &fixture.data,
        &fixture.home,
        &Environment::default(),
        Clock::Fixed(1768478400000),
        &LocalZone::Fixed(0),
        &cancel,
        SyncOptions {
            after_commit: Some(&|| cancel.store(true, Ordering::Release)),
            ..SyncOptions::default()
        },
    );
    assert_eq!(result.unwrap_err().0, "cancelled");
    let select = "SELECT record_key, input_tokens, output_tokens, cost_micros FROM usage_records WHERE active=1 ORDER BY record_key";
    assert_eq!(fixture.rows(select).len(), 1);
    let resumed = fixture.run(0);
    assert_eq!(resumed["fileCount"], 3);
    assert_eq!(resumed["parsedFiles"], 2);
    assert_eq!(resumed["cachedFiles"], 1);
    let uninterrupted = Fixture::new();
    for index in 0..3 {
        uninterrupted.file(
            &format!(".qwen/usage/token-usage-{index}.jsonl"),
            QWEN.replace("\"request\"", &format!("\"request-{index}\"")),
        );
    }
    assert_eq!(uninterrupted.run(0)["parsedFiles"], 3);
    assert_eq!(fixture.rows(select), uninterrupted.rows(select));
}

#[cfg(windows)]
#[test]
fn system_timezone_allows_first_source_to_reuse_cache() {
    let fixture = Fixture::new();
    fixture.file(
        ".claude/projects/synthetic.jsonl",
        include_bytes!("../../tests/fixtures/parity/ingest-a.jsonl"),
    );
    let run = || {
        sync(
            &fixture.data,
            &fixture.home,
            &Environment::default(),
            Clock::Fixed(1768478400000),
            &LocalZone::System,
            &AtomicBool::new(false),
        )
        .unwrap()
    };
    run();
    let warm = run();
    assert_eq!(warm["cachedFiles"], 0);
    assert_eq!(warm["parsedFiles"], 0);
    assert_eq!(warm["skippedFiles"], 1);
}

#[test]
fn unchanged_source_skips_parsing_and_all_batches() {
    let fixture = Fixture::new();
    fixture.file(QWEN_PATH, format!("{QWEN}\n{{\n"));
    let cold = fixture.run(0);
    let repeat = fixture.run(0);
    assert_eq!(cold["parsedFiles"], 1);
    assert_eq!(cold["counts"]["bad_lines"], 1);
    assert_eq!(repeat["fileCount"], 1);
    assert_eq!(repeat["skippedFiles"], 1);
    assert_eq!(repeat["parsedFiles"], 0);
    assert_eq!(repeat["attempted"], 0);
    assert_eq!(repeat["counts"]["bad_lines"], 0);
    let last = fixture.ledger().last_run().unwrap();
    assert_eq!(last["skipped_files"], 1);
}

#[test]
fn pending_replacement_reuses_cache_and_only_then_skips() {
    let fixture = Fixture::new();
    fixture.file(
        ".codex/sessions/rollout-replacement.jsonl",
        concat!(
            r#"{"type":"session_meta","payload":{"session_id":"test-session"}}"#, "\n",
            r#"{"type":"token_usage_record","timestamp":"2026-01-15T12:00:10Z","payload":{"turn_id":"resp_synthetic_000001_000000","usage":{"input_tokens":200,"output_tokens":20}}}"#, "\n",
            r#"{"type":"token_usage_record","timestamp":"2026-01-15T12:00:00Z","payload":{"response_id":"resp_synthetic_000001_000000","usage":{"input_tokens":100,"output_tokens":10}}}"#, "\n",
        ),
    );
    let cold = fixture.run(0);
    assert_eq!(cold["counts"]["replaced"], 0);
    let replay = fixture.run(0);
    assert_eq!(replay["counts"]["replaced"], 1);
    assert_eq!(replay["cachedFiles"], 1);
    assert_eq!(replay["parsedFiles"], 0);
    let settled = fixture.run(0);
    assert_eq!(settled["skippedFiles"], 1);
    assert_eq!(settled["cachedFiles"], 0);
    assert_eq!(settled["attempted"], 0);
}

#[test]
fn changed_file_replays_cached_notes_and_timezone_invalidates() {
    let fixture = Fixture::new();
    fixture.file(QWEN_PATH, format!("{QWEN}\n{{\n"));
    fixture.run(0);
    let added = QWEN.replace("\"request\"", "\"new-request\"");
    fixture.file(".qwen/usage/token-usage-new.jsonl", added);
    let changed = fixture.run(0);
    assert_eq!(changed["parsedFiles"], 1);
    assert_eq!(changed["cachedFiles"], 1);
    assert_eq!(changed["counts"]["bad_lines"], 1);
    assert_eq!(changed["attempted"], 2);
    let zone = fixture.run(60);
    assert_eq!(zone["parsedFiles"], 2);
    assert_eq!(zone["updated"], 2);
}

#[test]
fn new_ledger_installs_v7() {
    let fixture = Fixture::new();
    assert!(fixture.root.path().exists());
    let ledger = fixture.ledger();
    let version = ledger
        .db
        .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
        .unwrap();
    assert_eq!(version, 7);
}

#[test]
fn cached_cumulative_decrease_preserves_ledger_until_usage_revision_changes() {
    let fixture = Fixture::new();
    let export = |id: &str, tokens| {
        json!({"sessions":[{"session_id":id,"timestamp":"2026-01-15T12:00:00Z",
            "model":"deepseek-flash","input_token":tokens,"output_token":20}]})
        .to_string()
    };
    fixture.file("synthetic-trae.json", export("owner", 1000));
    fixture.run(0);
    fixture.file("synthetic-trae.json", export("owner", 100));
    let lower = fixture.run(0);
    assert_eq!(lower["counts"]["cumulative_decrease"], 1);
    assert_eq!(
        fixture.rows("SELECT input_tokens FROM usage_records")[0]["input_tokens"],
        1000
    );
    fixture.file("other-trae.json", export("other", 40));
    let replay = fixture.run(0);
    assert_eq!(replay["cachedFiles"], 1);
    assert_eq!(replay["counts"]["cumulative_decrease"], 1);
    let next = fixture.with_options(SyncOptions {
        revisions: Some(Revisions {
            usage: Some(adapters::parser_rev("trae") + 1),
            timing: adapters::timing_rev("trae"),
        }),
        ..Default::default()
    });
    assert_eq!(next["parsedFiles"], 2);
    assert_eq!(next["counts"]["rev_corrections"], 1);
    assert_eq!(
        fixture.rows("SELECT input_tokens FROM usage_records WHERE session_id='owner'")[0]
            ["input_tokens"],
        100
    );
}

#[test]
fn replay_uses_parsed_timing_and_writer_retains_or_replaces_group() {
    let fixture = Fixture::new();
    fixture.file(QWEN_PATH, QWEN);
    fixture.run(0);
    fixture.file(QWEN_PATH, QWEN.replace(",\"apiDurationMs\":800", ""));
    fixture.run(0);
    fixture.file(
        ".qwen/usage/token-usage-other.jsonl",
        QWEN.replace("\"request\"", "\"other\""),
    );
    let next = fixture.run(0);
    assert_eq!(next["cachedFiles"], 1);
    let timing = "SELECT duration_ms,timing_output_tokens FROM usage_timings WHERE record_key='qwen|synthetic|request'";
    assert_eq!(
        fixture.rows(timing),
        [json!({"duration_ms":800,"timing_output_tokens":20})]
    );
    fixture.file(
        QWEN_PATH,
        QWEN.replace("outputTokens\":20", "outputTokens\":25")
            .replace("800", "1050"),
    );
    assert_eq!(fixture.run(0)["updated"], 1);
    assert_eq!(
        fixture.rows(timing),
        [json!({"duration_ms":1050,"timing_output_tokens":25})]
    );
}
fn same_metadata_rewrite(path: &Path, bytes: &[u8]) {
    let metadata = fs::metadata(path).unwrap();
    assert_eq!(metadata.len(), bytes.len() as u64);
    fs::write(path, bytes).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(metadata.modified().unwrap())
        .unwrap();
}

fn qwen_revisions() -> Revisions {
    Revisions {
        usage: Some(adapters::parser_rev("qwen")),
        timing: adapters::timing_rev("qwen"),
    }
}

impl Fixture {
    fn with_options(&self, options: SyncOptions) -> Value {
        self.with_environment(&Environment::default(), options)
    }

    fn preview(&self, options: SyncOptions) -> Value {
        self.with_environment(&Environment::default().preview(), options)
    }

    fn with_environment(&self, environment: &Environment, options: SyncOptions) -> Value {
        sync_profiled(
            &self.data,
            &self.home,
            environment,
            Clock::Fixed(1768478400000),
            &LocalZone::Fixed(0),
            &AtomicBool::new(false),
            options,
        )
        .unwrap()
        .0
    }

    fn rows(&self, sql: &str) -> Vec<Value> {
        super::super::ledger::rows(&self.ledger().db, sql, &[]).unwrap()
    }
}

const PREVIEW_GROK_PATH: &str = ".grok/sessions/p/ledger/updates.jsonl";
const PREVIEW_GROK_LOG: &str = r#"{"timestamp":"2026-01-15T12:00:00Z","params":{"sessionId":"synthetic","update":{"sessionUpdate":"turn_completed","turnId":"turn","usage":{"inputTokens":10}}}}"#;
const PREVIEW_MODEL: &str = "SELECT model FROM usage_records";
const FINGERPRINT: &str = "SELECT fingerprint FROM ingest_files";

fn preview_file_link(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(target, link);
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_file(target, link);
    #[cfg(windows)]
    if let Err(error) = &result {
        if error.raw_os_error() == Some(1314)
            || error.kind() == std::io::ErrorKind::PermissionDenied
        {
            eprintln!("Skipping file symlink assertion for {link:?}: {error}");
            return false;
        }
    }
    result.unwrap();
    true
}

fn outside_summary(main: &Path) -> PathBuf {
    let root = main.ancestors().nth(6).unwrap();
    root.join("outside/summary.json")
}

#[test]
fn preview_scope_d1_fingerprint_ignores_external_sidecar_on_cold_warm_and_reread() {
    let fixture = Fixture::new();
    let main = fixture.file(PREVIEW_GROK_PATH, PREVIEW_GROK_LOG);
    let sidecar = main.with_file_name("summary.json");
    let outside = outside_summary(&main);
    fs::create_dir_all(outside.parent().unwrap()).unwrap();
    fs::write(&outside, r#"{"current_model_id":"outside-mark"}"#).unwrap();
    if !preview_file_link(&outside, &sidecar) {
        return;
    }
    let ((cold, warm, forced), accesses) = fingerprint::observe(|| {
        let cold = fixture.preview(SyncOptions::default());
        fs::write(&outside, r#"{"current_model_id":"outside-changed-marker"}"#).unwrap();
        let warm = fixture.preview(SyncOptions::default());
        let forced = fixture.preview(SyncOptions::new(true));
        (cold, warm, forced)
    });
    assert_eq!(cold["parsedFiles"], 1);
    assert_eq!(
        warm["skippedFiles"], 1,
        "changing an external target invalidated the cache"
    );
    assert_eq!(forced["parsedFiles"], 1);
    assert!(
        !accesses.contains(&sidecar),
        "fingerprinting followed the sidecar link"
    );
    assert_eq!(fixture.rows(PREVIEW_MODEL), [json!({"model":null})]);

    let previous = fixture.rows(FINGERPRINT);
    fs::remove_file(&sidecar).unwrap();
    assert_eq!(fixture.preview(SyncOptions::default())["skippedFiles"], 1);
    assert_eq!(fixture.rows(FINGERPRINT), previous);
    for model in ["local-model", "different-local-model"] {
        fs::write(&sidecar, json!({"current_model_id":model}).to_string()).unwrap();
        assert_eq!(fixture.preview(SyncOptions::default())["parsedFiles"], 1);
        assert_eq!(fixture.rows(PREVIEW_MODEL), [json!({"model":model})]);
        assert_eq!(fixture.preview(SyncOptions::default())["skippedFiles"], 1);
    }
}

#[test]
fn preview_scope_d1_second_fingerprint_ignores_external_sidecar_changes() {
    let fixture = Fixture::new();
    let main = fixture.file(PREVIEW_GROK_PATH, PREVIEW_GROK_LOG);
    let sidecar = main.with_file_name("summary.json");
    let outside = outside_summary(&main);
    fs::create_dir_all(outside.parent().unwrap()).unwrap();
    fs::write(&outside, r#"{"current_model_id":"outside-mark"}"#).unwrap();
    if !preview_file_link(&outside, &sidecar) {
        return;
    }
    let (parsed, accesses) = fingerprint::observe(|| {
        fixture.preview(SyncOptions {
            after_parse: Some(|path| {
                fs::write(
                    outside_summary(path),
                    "longer external content changed after parsing",
                )
                .unwrap()
            }),
            ..Default::default()
        })
    });
    assert_eq!(parsed["parsedFiles"], 1);
    assert_eq!(
        fixture.rows(FINGERPRINT).len(),
        1,
        "the second fingerprint used external metadata"
    );
    assert!(
        !accesses.contains(&sidecar),
        "fingerprinting followed the sidecar link"
    );
    assert_eq!(fixture.preview(SyncOptions::default())["skippedFiles"], 1);
}

#[test]
fn preview_scope_d1_fingerprint_does_not_enumerate_linked_openhands_events() {
    let fixture = Fixture::new();
    let main = fixture.file(
        ".openhands/conversations/s/base_state.json",
        r#"{"id":"s","agent":{"kind":"Agent"},"stats":{"usage_to_metrics":{}}}"#,
    );
    let events = main.with_file_name("events");
    let outside = fixture.root.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &events).unwrap();
    #[cfg(windows)]
    {
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(events.components().collect::<PathBuf>())
            .arg(&outside)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let ((cold, warm), accesses) = fingerprint::observe(|| {
        let cold = fixture.preview(SyncOptions::default());
        fs::write(outside.join("event-00000-aaaaaaaa.json"), "{}").unwrap();
        let warm = fixture.preview(SyncOptions::default());
        (cold, warm)
    });
    assert_eq!(cold["parsedFiles"], 1);
    assert!(
        !accesses.contains(&events),
        "fingerprinting enumerated the linked directory"
    );
    assert_eq!(warm["skippedFiles"], 1);
}

#[test]
fn preview_scope_d1_fingerprint_ignores_linked_openhands_event_metadata() {
    let fixture = Fixture::new();
    let main = fixture.file(
        ".openhands/conversations/s/base_state.json",
        r#"{"id":"s","agent":{"kind":"Agent"},"stats":{"usage_to_metrics":{}}}"#,
    );
    let events = main.with_file_name("events");
    fs::create_dir(&events).unwrap();
    let event = events.join("event-00000-aaaaaaaa.json");
    let outside = fixture.root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let target = outside.join("event.json");
    fs::write(&target, "{}").unwrap();
    if !preview_file_link(&target, &event) {
        return;
    }
    let ((cold, warm), accesses) = fingerprint::observe(|| {
        let cold = fixture.preview(SyncOptions::default());
        fs::write(&target, r#"{"outside-marker":true}"#).unwrap();
        let warm = fixture.preview(SyncOptions::default());
        (cold, warm)
    });
    assert_eq!(cold["parsedFiles"], 1);
    assert!(accesses.contains(&events));
    assert!(
        !accesses.contains(&event),
        "fingerprinting followed the event link"
    );
    assert_eq!(warm["skippedFiles"], 1);
    fs::remove_file(&event).unwrap();
    assert_eq!(fixture.preview(SyncOptions::default())["skippedFiles"], 1);
    fs::write(&event, "{}").unwrap();
    assert_eq!(fixture.preview(SyncOptions::default())["parsedFiles"], 1);
}

#[test]
fn preview_scope_d1_rechecks_main_after_discovery() {
    let fixture = Fixture::new();
    let main = fixture.file(QWEN_PATH, QWEN);
    let outside = fixture.root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let target = outside.join("usage.jsonl");
    fs::write(
        &target,
        QWEN.replace("qwen3-coder", "external-model-marker"),
    )
    .unwrap();
    let link = outside.join("link.jsonl");
    if !preview_file_link(&target, &link) {
        return;
    }
    assert_eq!(fixture.preview(SyncOptions::default())["parsedFiles"], 1);
    let mut replace = |event: Progress<'_>| {
        if matches!(event, Progress::Discovered { .. }) {
            fs::remove_file(&main).unwrap();
            fs::rename(&link, &main).unwrap();
        }
    };
    let (result, accesses) = fingerprint::observe(|| {
        fixture.preview(SyncOptions {
            progress: Some(&mut replace),
            ..Default::default()
        })
    });
    assert_eq!(result["parsedFiles"], 0);
    assert_eq!(result["cachedFiles"], 0);
    assert!(!accesses.contains(&main));
    assert!(fixture.rows(FINGERPRINT).is_empty());
    assert_eq!(
        fixture.rows(PREVIEW_MODEL),
        [json!({"model":"qwen3-coder"})]
    );
}

#[test]
fn preview_scope_d1_old_fingerprint_and_payload_miss_once() {
    let fixture = Fixture::new();
    fixture.file(QWEN_PATH, QWEN);
    assert_eq!(fixture.run(0)["parsedFiles"], 1);
    let old = fixture.rows(FINGERPRINT);
    fixture.ledger().db.execute(
        "UPDATE ingest_files SET fingerprint=replace(fingerprint,';stable',';ordered'),
         payload=CAST(json_set(CAST(payload AS TEXT), '$.records[0].model', 'old-cache-marker') AS BLOB)",
        [],
    ).unwrap();
    let first = fixture.preview(SyncOptions::default());
    assert_eq!(
        first["parsedFiles"], 1,
        "preview matched the old fingerprint"
    );
    assert_eq!(first["cachedFiles"], 0);
    assert_eq!(
        fixture.rows(PREVIEW_MODEL),
        [json!({"model":"qwen3-coder"})]
    );
    assert_ne!(fixture.rows(FINGERPRINT), old);
    assert_eq!(fixture.preview(SyncOptions::default())["skippedFiles"], 1);
}

#[test]
fn reread_detects_same_metadata_rewrite_and_rebuilds_cache() {
    let fixture = Fixture::new();
    let path = fixture.file(QWEN_PATH, QWEN);
    fixture.run(0);
    same_metadata_rewrite(&path, QWEN.replace("100", "200").as_bytes());
    assert_eq!(fixture.run(0)["skippedFiles"], 1);
    assert_eq!(
        fixture.rows("SELECT input_tokens FROM usage_records")[0]["input_tokens"],
        100
    );
    let reread = fixture.with_options(SyncOptions::new(true));
    assert_eq!(reread["parsedFiles"], 1);
    assert_eq!(reread["updated"], 1);
    assert_eq!(
        fixture.rows("SELECT input_tokens FROM usage_records")[0]["input_tokens"],
        200
    );
    assert_eq!(fixture.run(0)["skippedFiles"], 1);
}

#[test]
fn usage_revision_reparses_and_deactivates_only_nonempty_missing_records() {
    let fixture = Fixture::new();
    let second = QWEN.replace("\"request\"", "\"removed\"");
    let path = fixture.file(QWEN_PATH, format!("{QWEN}\n{second}\n"));
    fixture.run(0);
    same_metadata_rewrite(
        &path,
        format!("{QWEN}\n{}\n", " ".repeat(second.len())).as_bytes(),
    );
    assert_eq!(fixture.run(0)["skippedFiles"], 1);
    let mut revisions = qwen_revisions();
    revisions.usage = revisions.usage.map(|rev| rev + 1);
    let outcome = fixture.with_options(SyncOptions {
        revisions: Some(revisions),
        ..Default::default()
    });
    assert_eq!(outcome["parsedFiles"], 1);
    assert_eq!(outcome["counts"]["deactivated"], 1);
    assert_eq!(
        fixture.rows("SELECT active FROM usage_records ORDER BY record_key"),
        [json!({"active":0}), json!({"active":1})]
    );
    assert_eq!(
        fixture.rows("SELECT parser_rev,duration_ms FROM usage_timings"),
        [json!({"parser_rev": revisions.timing, "duration_ms":800})]
    );
}

#[test]
fn timing_revision_reparses_empty_output_and_revokes_timing_but_keeps_usage() {
    let fixture = Fixture::new();
    let path = fixture.file(QWEN_PATH, QWEN);
    fixture.run(0);
    assert_eq!(
        fixture.rows("SELECT duration_ms FROM usage_timings"),
        [json!({"duration_ms":800})]
    );
    same_metadata_rewrite(&path, " ".repeat(QWEN.len()).as_bytes());
    assert_eq!(fixture.run(0)["skippedFiles"], 1);
    let mut revisions = qwen_revisions();
    revisions.timing = revisions.timing.map(|rev| rev + 1);
    let outcome = fixture.with_options(SyncOptions {
        revisions: Some(revisions),
        ..Default::default()
    });
    assert_eq!(outcome["parsedFiles"], 1);
    assert_eq!(outcome["attempted"], 0);
    assert_eq!(
        fixture.rows("SELECT active,parser_rev FROM usage_records"),
        [json!({"active":1,"parser_rev":revisions.usage})]
    );
    assert!(fixture.rows("SELECT * FROM usage_timings").is_empty());

    revisions.usage = revisions.usage.map(|rev| rev + 1);
    let outcome = fixture.with_options(SyncOptions {
        revisions: Some(revisions),
        ..Default::default()
    });
    assert_eq!(outcome["parsedFiles"], 1);
    assert_eq!(
        fixture.rows("SELECT active FROM usage_records"),
        [json!({"active":1})]
    );
}

#[test]
fn file_changed_during_parsing_uses_old_output_once_without_caching_it() {
    let fixture = Fixture::new();
    fixture.file(QWEN_PATH, QWEN);
    let first = fixture.with_options(SyncOptions {
        after_parse: Some(|path| fs::write(path, QWEN.replace("100", "20000")).unwrap()),
        ..Default::default()
    });
    assert_eq!(first["inserted"], 1);
    assert!(fixture.rows("SELECT path FROM ingest_files").is_empty());
    assert_eq!(
        fixture.rows("SELECT input_tokens FROM usage_records")[0]["input_tokens"],
        100
    );
    assert_eq!(fixture.run(0)["parsedFiles"], 1);
    assert_eq!(
        fixture.rows("SELECT input_tokens FROM usage_records")[0]["input_tokens"],
        20000
    );
    assert_eq!(fixture.run(0)["skippedFiles"], 1);
}

#[test]
fn grok_sidecar_add_modify_remove_invalidates_unchanged_log() {
    let fixture = Fixture::new();
    fixture.file(
        ".grok/sessions/p/ledger/updates.jsonl",
        include_bytes!("../../tests/fixtures/parity/grok/.grok/sessions/p/ledger/updates.jsonl"),
    );
    assert_eq!(fixture.run(0)["parsedFiles"], 1);
    let side = ".grok/sessions/p/ledger/summary.json";
    for (input, model) in [
        (r#"{"current_model_id":"grok-first"}"#, "grok-first"),
        (
            r#"{"current_model_id":"grok-second-model"}"#,
            "grok-second-model",
        ),
    ] {
        fixture.file(side, input);
        assert_eq!(fixture.run(0)["parsedFiles"], 1);
        assert_eq!(
            fixture.rows("SELECT model FROM usage_records")[0]["model"],
            model
        );
        assert_eq!(fixture.run(0)["skippedFiles"], 1);
    }
    fs::remove_file(fixture.home.join(side)).unwrap();
    assert_eq!(fixture.run(0)["parsedFiles"], 1);
    assert_eq!(
        fixture.rows("SELECT model FROM usage_records")[0]["model"],
        Value::Null
    );
}

#[test]
fn sqlite_wal_is_read_each_round_without_fingerprinting_main_file() {
    let fixture = Fixture::new();
    let path = fixture.file(".local/share/opencode/opencode.db", []);
    let source = rusqlite::Connection::open(&path).unwrap();
    source
        .execute_batch(include_str!(
            "../../tests/fixtures/parity/opencode/ledger.sql"
        ))
        .unwrap();
    source
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    assert_eq!(fixture.run(0)["parsedFiles"], 1);
    let before = fs::metadata(&path).unwrap();
    source
        .execute(
            "UPDATE message SET data=replace(data,'\"input\":10','\"input\":22')",
            [],
        )
        .unwrap();
    let after = fs::metadata(&path).unwrap();
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
    let next = fixture.run(0);
    assert_eq!(next["parsedFiles"], 1);
    assert_eq!(next["updated"], 1);
    assert!(fixture.rows("SELECT path FROM ingest_files").is_empty());
}

#[test]
fn price_change_is_applied_when_all_logs_skip() {
    let fixture = Fixture::new();
    fixture.file(QWEN_PATH, QWEN);
    fixture.run(0);
    fixture
        .ledger()
        .db
        .execute("UPDATE usage_records SET price_version='test-old'", [])
        .unwrap();
    let next = fixture.run(0);
    assert_eq!(next["skippedFiles"], 1);
    assert_eq!(next["repriced"], 1);
    assert_eq!(
        fixture.rows("SELECT price_version FROM usage_records")[0]["price_version"],
        pricing::PRICE_VERSION
    );
}

#[test]
fn cache_write_error_rolls_back_usage_and_next_run_retries() {
    let fixture = Fixture::new();
    fixture.file(QWEN_PATH, QWEN);
    fixture.run(0);
    let ledger = fixture.ledger();
    let old = fixture.rows("SELECT fingerprint FROM ingest_files");
    fixture.file(QWEN_PATH, QWEN.replace("100", "20000"));
    ledger.db.execute_batch(
        "CREATE TRIGGER fail_cache AFTER UPDATE ON ingest_files BEGIN SELECT RAISE(ABORT,'synthetic cache write failure'); END;",
    ).unwrap();
    let error = sync(
        &fixture.data,
        &fixture.home,
        &Environment::default(),
        Clock::System,
        &LocalZone::Fixed(0),
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(error.0.contains("synthetic cache write failure"));
    assert_eq!(
        fixture.rows("SELECT input_tokens FROM usage_records")[0]["input_tokens"],
        100
    );
    assert_eq!(fixture.rows("SELECT fingerprint FROM ingest_files"), old);
    assert_eq!(
        fixture.rows("SELECT source FROM ingest_pending_sources"),
        [json!({"source":"qwen"})]
    );
    ledger.db.execute_batch("DROP TRIGGER fail_cache").unwrap();
    assert_eq!(fixture.run(0)["updated"], 1);
    assert_eq!(
        fixture.rows("SELECT input_tokens FROM usage_records")[0]["input_tokens"],
        20000
    );
    assert!(fixture
        .rows("SELECT source FROM ingest_pending_sources")
        .is_empty());
}

#[test]
fn cancel_after_cache_write_rolls_back_cache_and_usage() {
    let fixture = Fixture::new();
    let ledger = fixture.ledger();
    let cancel = std::cell::Cell::new(false);
    let record = json!({"record_key":"qwen|test|abc","source":"qwen","observed_at":"2026-01-15T12:00:00.000Z","input_tokens":10});
    let cached = CachedFile {
        fingerprint: "synthetic".into(),
        payload: Vec::new(),
        replaces: vec!["qwen|test|old".into()],
    };
    let err = ledger
        .batch_with_commit(
            std::slice::from_ref(&record),
            (Some("test"), qwen_revisions(), &[]),
            pricing::cost_of,
            || cancel.get(),
            |transaction| {
                Ledger::write_ingest_file(transaction, "qwen", "test", Some(&cached))?;
                cancel.set(true);
                Ok(())
            },
        )
        .unwrap_err();
    assert_eq!(err.0, "cancelled");
    for table in [
        "usage_records",
        "usage_timings",
        "ingest_files",
        "ingest_file_replaces",
    ] {
        assert!(
            fixture.rows(&format!("SELECT * FROM {table}")).is_empty(),
            "{table}"
        );
    }
    let (next, _) = ledger
        .batch_with_commit(
            &[record],
            (Some("test"), qwen_revisions(), &[]),
            pricing::cost_of,
            || false,
            |transaction| Ledger::write_ingest_file(transaction, "qwen", "test", Some(&cached)),
        )
        .unwrap();
    assert_eq!(next["inserted"], 1);
    assert_eq!(
        fixture.rows("SELECT path FROM ingest_files"),
        [json!({"path":"test"})]
    );
}
