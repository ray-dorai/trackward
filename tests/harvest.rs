//! Spool → harvester: the capture path's only duty is a local append;
//! the harvester applies all trust machinery (chain, sign, ship) on its
//! own clock. These tests pin the harvest semantics: at-least-once,
//! partial-line safety, source-time preservation, malformed-line
//! capture, and artifact ingestion by reference.

use serde_json::json;
use trackward::harvest::Harvester;
use trackward::recorder::Recorder;
use trackward::signing::SigningService;
use trackward::verify::verify_dir;

const KEY: &str = "1111111111111111111111111111111111111111111111111111111111111111";

fn recorder(dir: &std::path::Path) -> Recorder {
    Recorder::new(dir, SigningService::load("production", Some(KEY)).unwrap())
}

fn spool_line(kind: &str, body: serde_json::Value) -> String {
    serde_json::to_string(&json!({
        "ts": "2026-07-17T10:00:00.000000Z",
        "actor": "claude-code@ray",
        "run": "run-1",
        "kind": kind,
        "body": body,
    }))
    .unwrap()
}

fn kinds(data: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    for entry in walkdir(data) {
        let text = std::fs::read_to_string(&entry).unwrap();
        for line in text.lines() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            out.push(v["kind"].as_str().unwrap().to_string());
        }
    }
    out
}

fn walkdir(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files: Vec<_> = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "jsonl") {
                files.push(p);
            }
        }
    }
    files.sort();
    files
}

#[tokio::test]
async fn spool_lines_are_chained_with_source_time_preserved() {
    let data = tempfile::tempdir().unwrap();
    let spool = tempfile::tempdir().unwrap();
    std::fs::write(
        spool.path().join("claude-code-s1.jsonl"),
        format!(
            "{}\n{}\n",
            spool_line("run_started", json!({"agent": "claude-code"})),
            spool_line(
                "tool_call",
                json!({"tool": "Bash", "input": {"command": "ls"}})
            ),
        ),
    )
    .unwrap();

    let rec = recorder(data.path());
    let mut h = Harvester::new(spool.path(), data.path());
    let ingested = h.harvest_once(&rec).await.unwrap();
    assert_eq!(ingested, 2);

    let day = &walkdir(data.path())[0];
    let text = std::fs::read_to_string(day).unwrap();
    let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    assert_eq!(first["kind"], "run_started");
    assert_eq!(first["run"], "run-1");
    assert_eq!(first["actor"], "claude-code@ray");
    // Source-claimed time is preserved; chain time (`ts`) is the
    // harvester's own clock.
    assert_eq!(first["ts_source"], "2026-07-17T10:00:00.000000Z");
    assert_ne!(first["ts"], first["ts_source"]);

    let reports = verify_dir(data.path(), &[]).unwrap();
    assert!(reports.iter().all(|r| r.error.is_none()));
}

#[tokio::test]
async fn partial_trailing_line_waits_for_completion() {
    let data = tempfile::tempdir().unwrap();
    let spool = tempfile::tempdir().unwrap();
    let f = spool.path().join("pi-s1.jsonl");
    let complete = spool_line("run_started", json!({}));
    let partial = &spool_line("tool_call", json!({"tool": "bash"}))[..20];
    std::fs::write(&f, format!("{complete}\n{partial}")).unwrap();

    let rec = recorder(data.path());
    let mut h = Harvester::new(spool.path(), data.path());
    assert_eq!(
        h.harvest_once(&rec).await.unwrap(),
        1,
        "partial line must wait"
    );

    // Writer finishes the line → next tick picks up exactly that line.
    let rest = &spool_line("tool_call", json!({"tool": "bash"}))[20..];
    use std::io::Write as _;
    let mut file = std::fs::OpenOptions::new().append(true).open(&f).unwrap();
    writeln!(file, "{rest}").unwrap();
    assert_eq!(h.harvest_once(&rec).await.unwrap(), 1);
    assert_eq!(kinds(data.path()), ["run_started", "tool_call"]);
}

#[tokio::test]
async fn cursors_survive_restart_without_duplicates() {
    let data = tempfile::tempdir().unwrap();
    let spool = tempfile::tempdir().unwrap();
    std::fs::write(
        spool.path().join("codex-t1.jsonl"),
        format!("{}\n", spool_line("run_started", json!({}))),
    )
    .unwrap();

    let rec = recorder(data.path());
    let mut h = Harvester::new(spool.path(), data.path());
    assert_eq!(h.harvest_once(&rec).await.unwrap(), 1);
    drop(h);

    // Fresh harvester (process restart) reloads persisted cursors.
    let mut h2 = Harvester::new(spool.path(), data.path());
    assert_eq!(h2.harvest_once(&rec).await.unwrap(), 0);
    assert_eq!(kinds(data.path()).len(), 1);
}

#[tokio::test]
async fn lost_cursor_write_duplicates_rather_than_loses() {
    // At-least-once: if the cursor persist is lost (crash between chain
    // append and cursor write), re-harvest duplicates records — the
    // chain stays valid and nothing is lost.
    let data = tempfile::tempdir().unwrap();
    let spool = tempfile::tempdir().unwrap();
    std::fs::write(
        spool.path().join("pi-s2.jsonl"),
        format!("{}\n", spool_line("tool_call", json!({"tool": "bash"}))),
    )
    .unwrap();

    let rec = recorder(data.path());
    let mut h = Harvester::new(spool.path(), data.path());
    assert_eq!(h.harvest_once(&rec).await.unwrap(), 1);

    // Simulate the lost cursor write.
    std::fs::remove_file(data.path().join(".harvest-cursors.json")).unwrap();
    let mut h2 = Harvester::new(spool.path(), data.path());
    assert_eq!(h2.harvest_once(&rec).await.unwrap(), 1);

    assert_eq!(kinds(data.path()), ["tool_call", "tool_call"]);
    let reports = verify_dir(data.path(), &[]).unwrap();
    assert!(
        reports.iter().all(|r| r.error.is_none()),
        "duplicates are not tamper"
    );
}

#[tokio::test]
async fn malformed_spool_line_is_captured_not_dropped() {
    let data = tempfile::tempdir().unwrap();
    let spool = tempfile::tempdir().unwrap();
    std::fs::write(
        spool.path().join("claude-code-s3.jsonl"),
        "this is not json{{{\n",
    )
    .unwrap();

    let rec = recorder(data.path());
    let mut h = Harvester::new(spool.path(), data.path());
    assert_eq!(h.harvest_once(&rec).await.unwrap(), 1);
    assert_eq!(kinds(data.path()), ["spool_malformed"]);
}

#[tokio::test]
async fn artifact_file_request_pins_blob_by_reference() {
    let data = tempfile::tempdir().unwrap();
    let spool = tempfile::tempdir().unwrap();
    // The referenced file lives outside the spool — it's the agent's
    // own session file, not a spool.
    let elsewhere = tempfile::tempdir().unwrap();
    let transcript = elsewhere.path().join("transcript.jsonl");
    std::fs::write(&transcript, b"ground truth\n").unwrap();
    let sha = hex::encode(sha2::Sha256::digest(b"ground truth\n"));
    use sha2::Digest;

    std::fs::write(
        spool.path().join("pi-s4.jsonl"),
        format!(
            "{}\n",
            spool_line(
                "artifact_file",
                json!({"path": transcript.to_str().unwrap(), "label": "pi-session",
                       "media_type": "application/x-ndjson", "sha256": sha}),
            )
        ),
    )
    .unwrap();

    let rec = recorder(data.path());
    let mut h = Harvester::new(spool.path(), data.path());
    assert_eq!(h.harvest_once(&rec).await.unwrap(), 1);

    let day = &walkdir(data.path())[0];
    let record: serde_json::Value = serde_json::from_str(
        std::fs::read_to_string(day)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(record["kind"], "artifact");
    assert_eq!(record["body"]["sha256"].as_str().unwrap(), sha);
    // Blob landed content-addressed and the whole trail verifies
    // (verify re-hashes artifact blobs).
    let reports = verify_dir(data.path(), &[]).unwrap();
    assert!(
        reports.iter().all(|r| r.error.is_none()),
        "{:?}",
        reports[0].error
    );
}

#[tokio::test]
async fn artifact_file_with_wrong_sha_is_recorded_as_error() {
    let data = tempfile::tempdir().unwrap();
    let spool = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let transcript = elsewhere.path().join("t.txt");
    std::fs::write(&transcript, b"actual contents\n").unwrap();
    std::fs::write(
        spool.path().join("pi-s5.jsonl"),
        format!(
            "{}\n",
            spool_line(
                "artifact_file",
                json!({"path": transcript.to_str().unwrap(), "label": "t",
                       "media_type": "text/plain",
                       "sha256": "0000000000000000000000000000000000000000000000000000000000000000"}),
            )
        ),
    )
    .unwrap();

    let rec = recorder(data.path());
    let mut h = Harvester::new(spool.path(), data.path());
    assert_eq!(h.harvest_once(&rec).await.unwrap(), 1);
    assert_eq!(kinds(data.path()), ["artifact_error"]);
}
