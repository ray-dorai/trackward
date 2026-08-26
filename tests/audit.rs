//! The properties that make the trail audit-ready: edits, truncation,
//! day deletion, artifact tampering, and key substitution are all
//! caught by offline verification of the files alone.

use chrono::{Duration, Local};
use serde_json::json;
use trackward::recorder::{day_file, manifest_file, Recorder};
use trackward::signing::SigningService;
use trackward::verify::verify_dir;

const KEY: &str = "1111111111111111111111111111111111111111111111111111111111111111";

fn recorder(dir: &std::path::Path) -> Recorder {
    Recorder::new(dir, SigningService::load("production", Some(KEY)).unwrap())
}

fn key_id() -> String {
    SigningService::load("production", Some(KEY))
        .unwrap()
        .key_id
}

async fn write_two_days(dir: &std::path::Path) -> Recorder {
    let yesterday = Local::now().date_naive() - Duration::days(1);
    {
        // Scoped so the writer lock releases before the "restarted"
        // recorder below takes it.
        let rec = recorder(dir);
        rec.append_on(
            yesterday,
            Some("run-1"),
            "t@l",
            "run_started",
            json!({"agent": "a"}),
        )
        .await
        .unwrap();
        rec.append_on(
            yesterday,
            Some("run-1"),
            "t@l",
            "tool_call",
            json!({"tool": "Bash", "input": {"command": "ls"}}),
        )
        .await
        .unwrap();
    }
    // A fresh Recorder (process restart) must pick up the cross-day chain.
    let rec = recorder(dir);
    rec.append(Some("run-2"), "t@l", "run_started", json!({"agent": "a"}))
        .await
        .unwrap();
    rec.append(
        Some("run-2"),
        "t@l",
        "session_end",
        json!({"reason": "done"}),
    )
    .await
    .unwrap();
    rec
}

fn assert_all_ok(dir: &std::path::Path, expected_files: usize) {
    let reports = verify_dir(dir, &[key_id()]).unwrap();
    assert_eq!(reports.len(), expected_files);
    for r in &reports {
        assert!(r.error.is_none(), "{}: {:?}", r.path.display(), r.error);
    }
}

fn first_error(dir: &std::path::Path) -> String {
    verify_dir(dir, &[key_id()])
        .unwrap()
        .into_iter()
        .find_map(|r| r.error)
        .expect("expected a verification failure")
}

#[tokio::test]
async fn intact_two_day_trail_verifies_including_cross_day_link() {
    let dir = tempfile::tempdir().unwrap();
    write_two_days(dir.path()).await;
    assert_all_ok(dir.path(), 2);
}

#[tokio::test]
async fn edited_record_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    write_two_days(dir.path()).await;
    let file = day_file(dir.path(), Local::now().date_naive() - Duration::days(1));
    let contents = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, contents.replace("\"ls\"", "\"rm -rf /\"")).unwrap();
    let err = first_error(dir.path());
    assert!(err.contains("hash mismatch"), "{err}");
}

#[tokio::test]
async fn truncated_tail_is_caught_by_signed_manifest() {
    let dir = tempfile::tempdir().unwrap();
    write_two_days(dir.path()).await;
    let file = day_file(dir.path(), Local::now().date_naive());
    let contents = std::fs::read_to_string(&file).unwrap();
    let kept: Vec<&str> = contents.lines().collect();
    std::fs::write(&file, format!("{}\n", kept[0])).unwrap();
    let err = first_error(dir.path());
    assert!(err.contains("manifest"), "{err}");
    assert!(
        err.contains("records mismatch") || err.contains("head mismatch"),
        "{err}"
    );
}

#[tokio::test]
async fn deleted_day_is_caught_by_cross_day_chain() {
    let dir = tempfile::tempdir().unwrap();
    write_two_days(dir.path()).await;
    let yesterday = Local::now().date_naive() - Duration::days(1);
    std::fs::remove_file(day_file(dir.path(), yesterday)).unwrap();
    std::fs::remove_file(manifest_file(dir.path(), yesterday)).unwrap();
    let err = first_error(dir.path());
    assert!(err.contains("broken chain"), "{err}");
}

#[tokio::test]
async fn resigned_manifest_with_different_key_is_caught_by_pinning() {
    let dir = tempfile::tempdir().unwrap();
    write_two_days(dir.path()).await;
    // Attacker rewrites the whole day, self-consistently, with their own key.
    let attacker_key = "2222222222222222222222222222222222222222222222222222222222222222";
    let today = Local::now().date_naive();
    std::fs::remove_file(day_file(dir.path(), today)).unwrap();
    std::fs::remove_file(manifest_file(dir.path(), today)).unwrap();
    let attacker = Recorder::new(
        dir.path(),
        SigningService::load("production", Some(attacker_key)).unwrap(),
    );
    attacker
        .append(
            Some("run-2"),
            "t@l",
            "run_started",
            json!({"agent": "innocent"}),
        )
        .await
        .unwrap();

    // Without pinning the rewrite looks fine…
    let unpinned = verify_dir(dir.path(), &[]).unwrap();
    assert!(unpinned.iter().all(|r| r.error.is_none()));
    // …with the pinned key_id it fails.
    let err = first_error(dir.path());
    assert!(err.contains("key_id"), "{err}");
}

#[tokio::test]
async fn manifest_lag_after_crash_is_not_a_tamper_alarm() {
    // Crash window: a record hits the day file but the process dies
    // before the manifest rewrite. The manifest then pins a strict
    // prefix of the file. That's lag, not tamper — verification must
    // accept it (truncation is the *opposite* case: manifest pinning
    // more than the file has, which stays fatal).
    let dir = tempfile::tempdir().unwrap();
    let today = Local::now().date_naive();
    let rec = recorder(dir.path());
    rec.append(Some("run-1"), "t@l", "run_started", json!({"agent": "a"}))
        .await
        .unwrap();
    rec.append(Some("run-1"), "t@l", "tool_call", json!({"tool": "Bash"}))
        .await
        .unwrap();
    let manifest_at_2 = std::fs::read(manifest_file(dir.path(), today)).unwrap();
    rec.append(
        Some("run-1"),
        "t@l",
        "session_end",
        json!({"reason": "crash"}),
    )
    .await
    .unwrap();
    // Simulate the lost manifest write.
    std::fs::write(manifest_file(dir.path(), today), manifest_at_2).unwrap();

    let reports = verify_dir(dir.path(), &[key_id()]).unwrap();
    assert!(
        reports[0].error.is_none(),
        "crash lag must not alarm: {:?}",
        reports[0].error
    );
}

#[tokio::test]
async fn second_recorder_on_same_data_dir_is_refused() {
    // Two writers would fork the chain; the lock makes that loud.
    let dir = tempfile::tempdir().unwrap();
    let rec1 = recorder(dir.path());
    rec1.append(Some("r"), "t@l", "run_started", json!({}))
        .await
        .unwrap();
    let rec2 = recorder(dir.path());
    let err = rec2
        .append(Some("r"), "t@l", "run_started", json!({}))
        .await
        .expect_err("second recorder must be refused");
    assert!(err.to_string().contains("lock"), "{err}");
    // rec1 keeps working.
    rec1.append(Some("r"), "t@l", "tool_call", json!({}))
        .await
        .unwrap();
}

#[tokio::test]
async fn created_dirs_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let rec = recorder(dir.path());
    rec.store_artifact(Some("r"), "t@l", "t", "text/plain", b"secret output")
        .await
        .unwrap();
    let month = day_file(dir.path(), Local::now().date_naive())
        .parent()
        .unwrap()
        .to_path_buf();
    for d in [month.clone(), month.join("artifacts")] {
        let mode = std::fs::metadata(&d).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{} should be 0700, is {mode:o}", d.display());
    }
}

#[tokio::test]
async fn keyring_accepts_any_pinned_key_and_rejects_outsiders() {
    // Rotation reality: a trail legitimately spans several signing keys
    // over its life. Pinning is a set, not a point.
    let dir = tempfile::tempdir().unwrap();
    write_two_days(dir.path()).await;
    let other = SigningService::load(
        "production",
        Some("3333333333333333333333333333333333333333333333333333333333333333"),
    )
    .unwrap();

    let ring = vec![other.key_id.clone(), key_id()];
    let reports = verify_dir(dir.path(), &ring).unwrap();
    assert!(
        reports.iter().all(|r| r.error.is_none()),
        "keyring must accept"
    );

    let wrong_ring = vec![other.key_id];
    let reports = verify_dir(dir.path(), &wrong_ring).unwrap();
    let err = reports
        .iter()
        .find_map(|r| r.error.clone())
        .expect("must reject");
    assert!(err.contains("key_id"), "{err}");
}

#[tokio::test]
async fn wall_clock_regression_is_recorded_as_clock_step() {
    // A backwards clock step must become an observation in the trail,
    // not silent weirdness (or a false tamper alarm downstream).
    let dir = tempfile::tempdir().unwrap();
    let rec = recorder(dir.path());
    rec.append(Some("r"), "t@l", "run_started", json!({}))
        .await
        .unwrap();
    // Inject an artificially-future tip time, then append normally: the
    // recorder sees "now" earlier than the last record and must say so.
    rec.force_last_ts_for_test(chrono::Utc::now() + Duration::hours(2))
        .await;
    rec.append(Some("r"), "t@l", "tool_call", json!({}))
        .await
        .unwrap();

    let day = day_file(dir.path(), Local::now().date_naive());
    let kinds: Vec<String> = std::fs::read_to_string(&day)
        .unwrap()
        .lines()
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap()["kind"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(kinds, ["run_started", "clock_step", "tool_call"]);
    let reports = verify_dir(dir.path(), &[key_id()]).unwrap();
    assert!(reports[0].error.is_none(), "{:?}", reports[0].error);
}

#[tokio::test]
async fn disk_pressure_sheds_artifacts_but_keeps_events() {
    // Graduated shedding: under disk pressure the bulky blobs are
    // refused loudly, but the event stream — the audit signal — keeps
    // flowing. (Threshold set above any real disk to force pressure.)
    let dir = tempfile::tempdir().unwrap();
    let rec = recorder(dir.path()).with_min_free_mb(u64::MAX / (1024 * 1024) - 1);
    let err = rec
        .store_artifact(Some("r"), "t@l", "big", "text/plain", b"blob")
        .await
        .expect_err("artifact must be refused under pressure");
    assert!(err.to_string().contains("disk pressure"), "{err}");
    rec.append(Some("r"), "t@l", "tool_call", json!({}))
        .await
        .expect("events must keep flowing");
}

#[tokio::test]
async fn torn_tail_is_quarantined_and_the_chain_continues() {
    // kill -9 or ENOSPC mid-write leaves a final line without a
    // newline. That's crash evidence, not tamper: on the next append
    // the fragment is quarantined to a .torn sidecar, recorded as a
    // `tail_salvaged` event, and the chain continues. Availability
    // must not require manual surgery after a power cut.
    use std::io::Write as _;
    let dir = tempfile::tempdir().unwrap();
    let today = Local::now().date_naive();
    {
        let rec = recorder(dir.path());
        rec.append(Some("r"), "t@l", "run_started", json!({}))
            .await
            .unwrap();
        rec.append(Some("r"), "t@l", "tool_call", json!({"tool": "Bash"}))
            .await
            .unwrap();
    }
    let day = day_file(dir.path(), today);
    let mut f = std::fs::OpenOptions::new().append(true).open(&day).unwrap();
    write!(f, "{{\"actor\":\"t@l\",\"body\":{{\"half\":\"wri").unwrap(); // no newline
    drop(f);

    // Torn tail with no restart yet: the auditor must not see tamper.
    let reports = verify_dir(dir.path(), &[key_id()]).unwrap();
    assert!(
        reports[0].error.is_none(),
        "torn tail is crash evidence, not tamper: {:?}",
        reports[0].error
    );

    // Restarted recorder salvages and continues.
    let rec = recorder(dir.path());
    rec.append(Some("r"), "t@l", "session_end", json!({}))
        .await
        .expect("append after torn tail must succeed");

    let kinds: Vec<String> = std::fs::read_to_string(&day)
        .unwrap()
        .lines()
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap()["kind"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        kinds,
        ["run_started", "tool_call", "tail_salvaged", "session_end"]
    );

    // The fragment is preserved, not destroyed.
    let torn = std::fs::read_to_string(day.with_extension("jsonl.torn")).unwrap();
    assert!(
        torn.contains("half"),
        "fragment must be quarantined: {torn}"
    );

    let reports = verify_dir(dir.path(), &[key_id()]).unwrap();
    assert!(reports[0].error.is_none(), "{:?}", reports[0].error);
}

#[tokio::test]
async fn complete_but_invalid_line_still_refuses() {
    // A newline-terminated garbage line is NOT a torn write — nothing
    // in the recorder produces one. It's tamper-suspicious, so the
    // recorder keeps refusing and a human investigates.
    use std::io::Write as _;
    let dir = tempfile::tempdir().unwrap();
    let today = Local::now().date_naive();
    {
        let rec = recorder(dir.path());
        rec.append(Some("r"), "t@l", "run_started", json!({}))
            .await
            .unwrap();
    }
    let day = day_file(dir.path(), today);
    let mut f = std::fs::OpenOptions::new().append(true).open(&day).unwrap();
    writeln!(f, "this is complete garbage").unwrap();
    drop(f);

    let rec = recorder(dir.path());
    let err = rec
        .append(Some("r"), "t@l", "tool_call", json!({}))
        .await
        .expect_err("complete invalid line must keep refusing");
    assert!(err.to_string().contains("refusing"), "{err}");
}

#[test]
fn gap_scan_flags_only_silences_longer_than_the_threshold() {
    use chrono::{TimeZone, Utc};
    use trackward::verify::gaps;
    let ts = [
        Utc.with_ymd_and_hms(2026, 7, 17, 10, 0, 0).unwrap(),
        Utc.with_ymd_and_hms(2026, 7, 17, 10, 5, 0).unwrap(), // 5 min — fine
        Utc.with_ymd_and_hms(2026, 7, 17, 11, 30, 0).unwrap(), // 85 min — a silence
        Utc.with_ymd_and_hms(2026, 7, 17, 11, 31, 0).unwrap(),
    ];
    let found = gaps(&ts, chrono::Duration::minutes(20));
    assert_eq!(found.len(), 1);
    let (index, width) = found[0];
    assert_eq!(index, 2, "gap ends at the record after the silence");
    assert_eq!(width, chrono::Duration::minutes(85));
    assert!(gaps(&ts, chrono::Duration::hours(2)).is_empty());
}

#[tokio::test]
async fn tampered_artifact_blob_is_caught() {
    let dir = tempfile::tempdir().unwrap();
    let rec = recorder(dir.path());
    rec.append(Some("run-1"), "t@l", "run_started", json!({"agent": "a"}))
        .await
        .unwrap();
    let record = rec
        .store_artifact(
            Some("run-1"),
            "t@l",
            "transcript",
            "application/x-ndjson",
            b"line1\n",
        )
        .await
        .unwrap();
    let rel = record["body"]["path"].as_str().unwrap().to_string();
    assert_all_ok(dir.path(), 1);

    std::fs::write(dir.path().join(&rel), b"line1 doctored\n").unwrap();
    let err = first_error(dir.path());
    assert!(err.contains("artifact blob"), "{err}");
}
