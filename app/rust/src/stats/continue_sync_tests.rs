use super::*;

const SESSION_PATH: &str = ".continue/sessions/sample.json";
const ZONE: LocalZone = LocalZone::Fixed(0);

fn write_session(fixture: &Fixture, detailed: bool) -> PathBuf {
    let mut session = json!({
        "sessionId": "sample",
        "dateCreated": "2026-01-15T12:00:00Z",
        "modelTitle": "claude-sonnet-5-5",
        "tokenCount": {"input": 80, "output": 20}
    });
    if detailed {
        session["history"] = json!([
            {"role":"assistant","messageId":"one","promptTokens":30,"completionTokens":5},
            {"role":"assistant","messageId":"two","promptTokens":50,"completionTokens":15}
        ]);
    }
    fixture.file(SESSION_PATH, session.to_string())
}

fn totals(fixture: &Fixture) -> (i64, i64) {
    let totals = fixture.ledger().totals(&json!({})).unwrap();
    (
        totals["gross_tokens"].as_i64().unwrap(),
        totals["cost_micros"].as_i64().unwrap(),
    )
}

fn assert_replaced(fixture: &Fixture) {
    assert_eq!(
        fixture.rows("SELECT e.kind, e.active FROM usage_records c JOIN usage_records e ON e.id=c.superseded_by WHERE c.record_key='continue|sample' AND c.active=0"),
        [json!({"kind":"event","active":1})]
    );
}

#[test]
fn incremental_and_full_sync_count_continue_usage_and_cost_once() {
    let fresh = Fixture::new();
    write_session(&fresh, true);
    fresh.preview(SyncOptions::default());
    assert_eq!(totals(&fresh), (100, 360));

    let incremental = Fixture::new();
    write_session(&incremental, false);
    incremental.preview(SyncOptions::default());
    assert_eq!(totals(&incremental), (100, 360));
    write_session(&incremental, true);
    incremental.preview(SyncOptions::default());
    assert_eq!(totals(&incremental), totals(&fresh));
    assert_replaced(&incremental);
    assert_eq!(
        incremental.preview(SyncOptions::new(true))["parsedFiles"],
        1
    );
    assert_eq!(totals(&incremental), totals(&fresh));
}

#[test]
fn unchanged_continue_file_repairs_cached_rev3_duplicates_on_upgrade() {
    let fixture = Fixture::new();
    let rev3 = Revisions {
        usage: Some(3),
        timing: None,
    };
    write_session(&fixture, false);
    fixture.preview(SyncOptions {
        revisions: Some(rev3),
        ..Default::default()
    });

    // Reproduce rev 3's second sync: the event rows and file cache had no replacement targets.
    let path = discovery::normalize(&write_session(&fixture, true));
    let file = path.to_str().unwrap();
    let (mut records, notes) = adapters::parse("continue", file, &path, &ZONE).unwrap();
    for record in &mut records {
        record.as_object_mut().unwrap().remove("replaces");
    }
    let output = FileOutput {
        records,
        notes: serde_json::from_value(notes).unwrap(),
    };
    let cached = CachedFile {
        fingerprint: fingerprint::fingerprint(
            "continue",
            &path,
            fingerprint::zone_identity(&ZONE).as_deref(),
            rev3,
            Some(&fixture.home),
        )
        .unwrap()
            + CacheReplay::Stable.suffix(),
        payload: serde_json::to_vec(&output).unwrap(),
        replaces: vec![],
    };
    fixture
        .ledger()
        .batch_with_commit(
            &output.records,
            (Some(file), rev3, &[]),
            pricing::cost_of,
            || false,
            |tx| Ledger::write_ingest_file(tx, "continue", file, Some(&cached)),
        )
        .unwrap();
    assert_eq!(
        fixture.preview(SyncOptions {
            revisions: Some(rev3),
            ..Default::default()
        })["skippedFiles"],
        1
    );
    assert_eq!(totals(&fixture), (200, 720));

    let upgrade = fixture.preview(SyncOptions::default());
    assert_eq!(totals(&fixture), (100, 360));
    assert_eq!(upgrade["parsedFiles"], 1);
    assert_eq!(
        fixture.rows("SELECT DISTINCT parser_rev FROM usage_records WHERE active=1"),
        [json!({"parser_rev":4})]
    );
    assert_replaced(&fixture);
}
