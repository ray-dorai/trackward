//! Per-run dossier export: the thing you hand an investigator. Must be
//! self-contained (records + artifact bytes + covering signed
//! manifests) and self-checkable offline.

use serde_json::json;
use trackward::export::{export_run, verify_export};
use trackward::recorder::Recorder;
use trackward::signing::SigningService;

const KEY: &str = "1111111111111111111111111111111111111111111111111111111111111111";

fn recorder(dir: &std::path::Path) -> Recorder {
    Recorder::new(dir, SigningService::load("production", Some(KEY)).unwrap())
}

#[tokio::test]
async fn export_is_self_contained_and_scoped_to_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let rec = recorder(dir.path());
    rec.append(Some("run-1"), "t@l", "run_started", json!({"agent": "a"}))
        .await
        .unwrap();
    rec.append(
        Some("run-1"),
        "t@l",
        "tool_call",
        json!({"tool": "Bash", "input": {"command": "ls"}}),
    )
    .await
    .unwrap();
    rec.store_artifact(
        Some("run-1"),
        "t@l",
        "transcript",
        "text/plain",
        b"ground truth\n",
    )
    .await
    .unwrap();
    // Noise from another run must not leak into the dossier.
    rec.append(Some("run-2"), "t@l", "run_started", json!({"agent": "b"}))
        .await
        .unwrap();

    let bundle = export_run(dir.path(), "run-1").unwrap();

    let records = bundle["records"].as_array().unwrap();
    assert_eq!(records.len(), 3);
    assert!(records.iter().all(|r| r["run"] == "run-1"));
    let kinds: Vec<&str> = records
        .iter()
        .map(|r| r["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["run_started", "tool_call", "artifact"]);

    // Artifact bytes travel inside the bundle, keyed by sha256.
    let artifacts = bundle["artifacts"].as_object().unwrap();
    assert_eq!(artifacts.len(), 1);

    // Covering day manifests (signed) are included.
    let manifests = bundle["manifests"].as_array().unwrap();
    assert!(!manifests.is_empty());
    assert!(manifests[0].get("signature").is_some());

    // The bundle proves itself: record hashes, artifact bytes, manifest
    // signatures.
    verify_export(&bundle).expect("intact bundle must verify");

    // …and a doctored record inside it is caught.
    let mut doctored = bundle.clone();
    doctored["records"][1]["body"]["input"]["command"] = json!("rm -rf /");
    let err = verify_export(&doctored).expect_err("doctored bundle must fail");
    assert!(err.contains("hash"), "{err}");
}

#[tokio::test]
async fn export_of_unknown_run_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let rec = recorder(dir.path());
    rec.append(Some("run-1"), "t@l", "run_started", json!({}))
        .await
        .unwrap();
    assert!(export_run(dir.path(), "no-such-run").is_err());
}
