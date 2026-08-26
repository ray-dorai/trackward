//! Off-host custody: shipping the trail to an external sink, and
//! verification against those anchors. This is the control that holds
//! even when the attacker owns the recorder host *and* the signing
//! key — anchored manifests live where the recorder can only add,
//! never rewrite.

use chrono::Local;
use serde_json::json;
use trackward::recorder::{day_file, manifest_file, Recorder};
use trackward::ship::{Shipper, Sink};
use trackward::signing::SigningService;
use trackward::verify::verify_dir_with_anchors;

const KEY: &str = "1111111111111111111111111111111111111111111111111111111111111111";

fn recorder(dir: &std::path::Path) -> Recorder {
    Recorder::new(dir, SigningService::load("production", Some(KEY)).unwrap())
}

async fn record_day(dir: &std::path::Path) {
    let rec = recorder(dir);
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
    rec.store_artifact(Some("run-1"), "t@l", "transcript", "text/plain", b"hello\n")
        .await
        .unwrap();
}

#[tokio::test]
async fn ship_once_uploads_day_manifest_and_artifacts_idempotently() {
    let data = tempfile::tempdir().unwrap();
    let anchors = tempfile::tempdir().unwrap();
    record_day(data.path()).await;

    let shipper = Shipper::new(data.path(), Sink::dir(anchors.path()));
    let first = shipper.ship_once().await.unwrap();
    // Day file + one manifest snapshot + one artifact blob.
    assert_eq!(
        first.uploaded, 3,
        "expected 3 uploads, got {}",
        first.uploaded
    );

    let today = Local::now().date_naive();
    let day_name = today.format("%Y-%m-%d");
    let month = today.format("%Y-%m");
    assert!(anchors
        .path()
        .join(format!("days/{month}/{day_name}.jsonl"))
        .exists());
    // Manifest snapshots are immutable-by-construction: one object per
    // (records, head) state, never overwritten.
    let manifests: Vec<_> = std::fs::read_dir(anchors.path().join(format!("manifests/{day_name}")))
        .unwrap()
        .collect();
    assert_eq!(manifests.len(), 1);
    assert!(anchors.path().join("artifacts").exists());

    // Nothing changed → nothing to upload.
    let second = shipper.ship_once().await.unwrap();
    assert_eq!(second.uploaded, 0);

    // One more record → day file re-ships (append-only growth) and a
    // new manifest snapshot lands beside the old one.
    recorder(data.path())
        .append(
            Some("run-1"),
            "t@l",
            "session_end",
            json!({"reason": "done"}),
        )
        .await
        .unwrap();
    let third = shipper.ship_once().await.unwrap();
    assert_eq!(third.uploaded, 2);
    let manifests: Vec<_> = std::fs::read_dir(anchors.path().join(format!("manifests/{day_name}")))
        .unwrap()
        .collect();
    assert_eq!(manifests.len(), 2);
}

#[tokio::test]
async fn anchors_catch_self_consistent_rewrite_by_key_holder() {
    let data = tempfile::tempdir().unwrap();
    let anchors = tempfile::tempdir().unwrap();
    record_day(data.path()).await;
    Shipper::new(data.path(), Sink::dir(anchors.path()))
        .ship_once()
        .await
        .unwrap();

    // Attacker with host access AND the signing key rewrites the day
    // from scratch, self-consistently: fresh chain, valid manifest,
    // right key. Local-only verification is blind to this…
    let today = Local::now().date_naive();
    std::fs::remove_file(day_file(data.path(), today)).unwrap();
    std::fs::remove_file(manifest_file(data.path(), today)).unwrap();
    recorder(data.path())
        .append(
            Some("run-1"),
            "t@l",
            "run_started",
            json!({"agent": "innocent"}),
        )
        .await
        .unwrap();

    let local_only = verify_dir_with_anchors(data.path(), &[], None).unwrap();
    assert!(local_only.iter().all(|r| r.error.is_none()));

    // …but the anchored manifest pins a head the rewritten chain can't
    // reproduce.
    let anchored = verify_dir_with_anchors(data.path(), &[], Some(anchors.path())).unwrap();
    let err = anchored
        .iter()
        .find_map(|r| r.error.clone())
        .expect("anchored verification must fail");
    assert!(err.contains("anchor"), "{err}");
}

#[tokio::test]
async fn anchors_catch_truncation_shorter_than_every_local_check() {
    let data = tempfile::tempdir().unwrap();
    let anchors = tempfile::tempdir().unwrap();
    record_day(data.path()).await;
    Shipper::new(data.path(), Sink::dir(anchors.path()))
        .ship_once()
        .await
        .unwrap();

    // Key-holding attacker truncates to one record and re-signs a
    // matching manifest. Locally consistent; anchored records count
    // says otherwise.
    let today = Local::now().date_naive();
    std::fs::remove_file(day_file(data.path(), today)).unwrap();
    std::fs::remove_file(manifest_file(data.path(), today)).unwrap();
    recorder(data.path())
        .append(Some("run-1"), "t@l", "run_started", json!({"agent": "a"}))
        .await
        .unwrap();

    let anchored = verify_dir_with_anchors(data.path(), &[], Some(anchors.path())).unwrap();
    let err = anchored
        .iter()
        .find_map(|r| r.error.clone())
        .expect("anchored verification must fail");
    assert!(err.contains("anchor"), "{err}");
}

#[tokio::test]
async fn intact_trail_verifies_against_its_anchors() {
    let data = tempfile::tempdir().unwrap();
    let anchors = tempfile::tempdir().unwrap();
    record_day(data.path()).await;
    let shipper = Shipper::new(data.path(), Sink::dir(anchors.path()));
    shipper.ship_once().await.unwrap();

    // More records after the last ship are fine — anchors pin a
    // prefix, not the final state.
    recorder(data.path())
        .append(
            Some("run-1"),
            "t@l",
            "session_end",
            json!({"reason": "done"}),
        )
        .await
        .unwrap();

    let key_id = SigningService::load("production", Some(KEY))
        .unwrap()
        .key_id;
    let reports = verify_dir_with_anchors(data.path(), &[key_id], Some(anchors.path())).unwrap();
    assert!(!reports.is_empty());
    for r in &reports {
        assert!(r.error.is_none(), "{}: {:?}", r.path.display(), r.error);
    }
}
