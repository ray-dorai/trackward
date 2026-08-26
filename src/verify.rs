//! Offline verification: recompute every line's hash, walk the chain
//! across day files, check each day's signed manifest, and — when an
//! anchor store is supplied — check the local chain against the
//! immutable manifest snapshots shipped off-host. Needs nothing but
//! files — an auditor runs this on copies, with no callback to the
//! service that produced them.
//!
//! What each layer catches:
//! - line hashes + `prev` links → any edited or reordered record
//! - manifest `head`/`records` (Ed25519-signed) → a truncated tail
//! - manifest `prev_day_head` + cross-day `prev` links → a deleted day
//! - `--key-id` pinning → files re-signed by an attacker's key
//! - `--anchors` (shipped snapshots) → a *self-consistent rewrite by
//!   someone holding the signing key*: an anchored head must appear in
//!   the local chain at the anchored record count, and a fresh chain
//!   cannot reproduce it

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::recorder::{canonical, hash_hex};

pub struct FileReport {
    pub path: PathBuf,
    pub records: usize,
    pub key_id: Option<String>,
    /// None = intact. Some(msg) = first problem found.
    pub error: Option<String>,
}

/// Verify a whole data dir: every `YYYY-MM-DD.jsonl` under it, in date
/// order, chained across days, each against its signed manifest, plus
/// every `artifact` record's blob.
pub fn verify_dir(root: &Path, pinned_key_ids: &[String]) -> std::io::Result<Vec<FileReport>> {
    verify_dir_with_anchors(root, pinned_key_ids, None)
}

/// `verify_dir` plus anchor checking. `anchors` is a local copy of the
/// ship sink (a `Sink::dir` target, or an S3 bucket downloaded with
/// `aws s3 sync`): every anchored manifest snapshot for a day must be a
/// prefix of that day's local chain.
pub fn verify_dir_with_anchors(
    root: &Path,
    pinned_key_ids: &[String],
    anchors: Option<&Path>,
) -> std::io::Result<Vec<FileReport>> {
    let mut files = Vec::new();
    collect_day_files(root, &mut files)?;
    // Filenames are YYYY-MM-DD.jsonl, so name order is date order.
    files.sort_by_key(|p| p.file_name().map(|n| n.to_os_string()));

    let mut reports = Vec::new();
    let mut expected_prev: Option<String> = None;
    for path in files {
        let report = verify_day_file(
            &path,
            Some(root),
            expected_prev.as_deref(),
            pinned_key_ids,
            anchors,
        )?;
        if report.error.is_none() {
            expected_prev = read_head(&path)?;
        }
        reports.push(report);
    }
    Ok(reports)
}

/// Verify one day file in isolation. Cross-day linkage can't be checked
/// without the sibling files, so the first record's `prev` is taken at
/// face value; everything else (line hashes, internal chain, signed
/// manifest head/count/signature) is fully checked.
pub fn verify_file(path: &Path, pinned_key_ids: &[String]) -> std::io::Result<FileReport> {
    verify_day_file(path, None, None, pinned_key_ids, None)
}

fn collect_day_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_day_files(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "jsonl") {
            out.push(path);
        }
    }
    Ok(())
}

fn fail(path: &Path, records: usize, key_id: Option<String>, msg: String) -> FileReport {
    FileReport {
        path: path.to_path_buf(),
        records,
        key_id,
        error: Some(msg),
    }
}

fn verify_day_file(
    path: &Path,
    data_root: Option<&Path>,
    expected_first_prev: Option<&str>,
    pinned_key_ids: &[String],
    anchors: Option<&Path>,
) -> std::io::Result<FileReport> {
    let file = fs::File::open(path)?;
    let mut records = 0usize;
    let mut prev: Option<String> = None;
    let mut first_prev: Option<String> = None;
    // Per-line hashes, for manifest and anchor prefix checks.
    let mut line_hashes: Vec<String> = Vec::new();

    let mut reader = BufReader::new(file);
    let mut buf: Vec<u8> = Vec::new();
    let mut lineno = 0usize;
    loop {
        buf.clear();
        let n = std::io::BufRead::read_until(&mut reader, b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        lineno += 1;
        // An unterminated final line is a torn write — crash evidence,
        // not tamper. The recorder quarantines it on its next start;
        // until then the auditor ignores it (the signed manifest can
        // only ever pin complete records).
        if buf.last() != Some(&b'\n') {
            break;
        }
        let line = String::from_utf8_lossy(&buf).into_owned();
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let i = lineno - 1;
        // Cross-day link: only the file's first record is checked
        // against the previous day's head (when a data root gives us
        // one); later records chain within the file.
        let expected = if records == 0 {
            expected_first_prev
        } else {
            prev.as_deref()
        };
        // In dir mode (data_root known) the whole chain is present, so
        // even the very first record is held to its expected prev —
        // null at genesis. A first record pointing at a missing
        // predecessor is how a deleted day shows up. Single-file mode
        // can't know the cross-day head, so the first prev is unchecked.
        let prev_unknown = records == 0 && expected_first_prev.is_none() && data_root.is_none();
        match check_line(&line, expected, prev_unknown) {
            Ok((hash, line_prev)) => {
                if records == 0 {
                    first_prev = line_prev;
                }
                line_hashes.push(hash.clone());
                prev = Some(hash);
                records += 1;
            }
            Err(msg) => return Ok(fail(path, records, None, format!("line {}: {msg}", i + 1))),
        }

        // Artifact blobs: content-addressed, so the blob must exist and
        // hash to the sha256 the chain pinned.
        if let Some(root) = data_root {
            if let Err(msg) = check_artifact(&line, root) {
                return Ok(fail(path, records, None, format!("line {}: {msg}", i + 1)));
            }
        }
    }

    // Manifest: required, signed, and must pin exactly this chain.
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let manifest_path = path.with_file_name(format!("{stem}.manifest.json"));
    let manifest: Value = match fs::read(&manifest_path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(v) => v,
            Err(e) => {
                return Ok(fail(
                    path,
                    records,
                    None,
                    format!("manifest: invalid JSON: {e}"),
                ))
            }
        },
        Err(_) => {
            return Ok(fail(
                path,
                records,
                None,
                format!("manifest missing: {}", manifest_path.display()),
            ))
        }
    };
    let key_id = manifest
        .get("key_id")
        .and_then(Value::as_str)
        .map(String::from);

    if let Err(msg) = check_manifest(
        &manifest,
        &line_hashes,
        first_prev.as_deref(),
        pinned_key_ids,
    ) {
        return Ok(fail(path, records, key_id, format!("manifest: {msg}")));
    }

    if let Some(anchor_root) = anchors {
        if let Err(msg) = check_anchors(anchor_root, &stem, &line_hashes, pinned_key_ids) {
            return Ok(fail(path, records, key_id, msg));
        }
    }

    Ok(FileReport {
        path: path.to_path_buf(),
        records,
        key_id,
        error: None,
    })
}

/// Check one line against the expected previous hash; return
/// (its hash, its stored prev).
fn check_line(
    line: &str,
    expected_prev: Option<&str>,
    prev_unknown: bool,
) -> Result<(String, Option<String>), String> {
    let value: Value = serde_json::from_str(line).map_err(|e| format!("invalid JSON: {e}"))?;
    let Value::Object(mut record) = value else {
        return Err("not a JSON object".into());
    };
    let Some(Value::String(stored_hash)) = record.remove("hash") else {
        return Err("missing string `hash`".into());
    };

    let stored_prev = record.get("prev").and_then(Value::as_str).map(String::from);
    if !prev_unknown && stored_prev.as_deref() != expected_prev {
        return Err(format!(
            "broken chain: prev is {}, expected {}",
            stored_prev.as_deref().unwrap_or("null"),
            expected_prev.unwrap_or("null"),
        ));
    }

    let computed = hash_hex(&canonical(&record));
    if computed != stored_hash {
        return Err(format!(
            "hash mismatch: stored {stored_hash}, computed {computed} — record was altered"
        ));
    }
    Ok((stored_hash, stored_prev))
}

fn check_artifact(line: &str, root: &Path) -> Result<(), String> {
    let value: Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
    if value.get("kind").and_then(Value::as_str) != Some("artifact") {
        return Ok(());
    }
    let body = value.get("body").unwrap_or(&Value::Null);
    let (Some(rel), Some(sha)) = (
        body.get("path").and_then(Value::as_str),
        body.get("sha256").and_then(Value::as_str),
    ) else {
        return Err("artifact record missing path/sha256".into());
    };
    let bytes =
        fs::read(root.join(rel)).map_err(|e| format!("artifact blob {rel} unreadable: {e}"))?;
    let computed = hex::encode(Sha256::digest(&bytes));
    if computed != sha {
        return Err(format!(
            "artifact blob {rel} altered: recorded sha256 {sha}, computed {computed}"
        ));
    }
    Ok(())
}

/// Timestamps whose distance from their predecessor exceeds `max_gap`.
/// Returns (index of the record *after* the silence, gap width).
/// Heartbeats make recorder downtime show up here instead of hiding as
/// an innocent-looking quiet stretch.
pub fn gaps(
    timestamps: &[chrono::DateTime<chrono::Utc>],
    max_gap: chrono::Duration,
) -> Vec<(usize, chrono::Duration)> {
    timestamps
        .windows(2)
        .enumerate()
        .filter_map(|(i, w)| {
            let width = w[1] - w[0];
            (width > max_gap).then_some((i + 1, width))
        })
        .collect()
}

/// Walk every day file in order and report inter-record silences longer
/// than `max_gap_secs`, as human-readable findings.
pub fn scan_gaps(root: &Path, max_gap_secs: i64) -> std::io::Result<Vec<String>> {
    let mut files = Vec::new();
    collect_day_files(root, &mut files)?;
    files.sort_by_key(|p| p.file_name().map(|n| n.to_os_string()));

    let mut timestamps: Vec<chrono::DateTime<chrono::Utc>> = Vec::new();
    let mut locations: Vec<String> = Vec::new();
    for path in &files {
        for (i, line) in BufReader::new(fs::File::open(path)?).lines().enumerate() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if let Some(ts) = serde_json::from_str::<Value>(&line)
                .ok()
                .and_then(|v| v.get("ts").and_then(Value::as_str).map(String::from))
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
            {
                timestamps.push(ts.with_timezone(&chrono::Utc));
                locations.push(format!("{}:{}", path.display(), i + 1));
            }
        }
    }
    Ok(gaps(&timestamps, chrono::Duration::seconds(max_gap_secs))
        .into_iter()
        .map(|(i, width)| {
            format!(
                "gap of {}s before {} (previous record at {})",
                width.num_seconds(),
                locations[i],
                locations[i - 1],
            )
        })
        .collect())
}

/// Verify a manifest-shaped object's signature; return the public key
/// bytes that verified it. An attacker who can rewrite files can
/// rewrite an unsigned manifest to match, so nothing else means
/// anything until the signature holds.
pub(crate) fn manifest_signature_ok(map: &Map<String, Value>) -> Result<[u8; 32], String> {
    let mut unsigned: Map<String, Value> = map.clone();
    let Some(Value::String(signature_hex)) = unsigned.remove("signature") else {
        return Err("missing signature".into());
    };
    let public_key_hex = map
        .get("public_key_hex")
        .and_then(Value::as_str)
        .ok_or("missing public_key_hex")?;
    let pk: [u8; 32] = hex::decode(public_key_hex)
        .map_err(|e| format!("public_key_hex: {e}"))?
        .try_into()
        .map_err(|_| "public_key_hex must be 32 bytes".to_string())?;
    let vk = VerifyingKey::from_bytes(&pk).map_err(|_| "invalid public key".to_string())?;
    let sig: [u8; 64] = hex::decode(&signature_hex)
        .map_err(|e| format!("signature: {e}"))?
        .try_into()
        .map_err(|_| "signature must be 64 bytes".to_string())?;
    vk.verify(
        canonical(&unsigned).as_bytes(),
        &Signature::from_bytes(&sig),
    )
    .map_err(|_| "bad signature".to_string())?;
    Ok(pk)
}

/// Pinning is a set, not a point: rotation legitimately leaves a trail
/// signed by several keys over its life. Empty ring = no pinning.
fn check_pinned_key(
    map: &Map<String, Value>,
    pk: [u8; 32],
    pinned_key_ids: &[String],
) -> Result<(), String> {
    if pinned_key_ids.is_empty() {
        return Ok(());
    }
    // Bind to the key that actually verified the signature, not just
    // the claimed key_id string (which is inside the signed bytes).
    let computed = hex::encode(Sha256::digest(pk));
    let key_id = map.get("key_id").and_then(Value::as_str).unwrap_or("");
    if computed != key_id {
        return Err(format!(
            "manifest key_id {key_id} does not match its own public key (sha256(pubkey) = {computed})"
        ));
    }
    if !pinned_key_ids.iter().any(|p| p == &computed) {
        return Err(format!(
            "signed by key_id {computed}, not in the pinned keyring ({})",
            pinned_key_ids.join(", ")
        ));
    }
    Ok(())
}

/// The manifest must pin a *prefix* of the file's chain. Strict
/// equality would turn the crash window (record durably appended,
/// manifest rewrite lost) into a false tamper alarm; prefix semantics
/// keep truncation fatal — a manifest pinning more records than the
/// file has, or a head the chain never produced, cannot be lag.
fn check_manifest(
    manifest: &Value,
    line_hashes: &[String],
    first_prev: Option<&str>,
    pinned_key_ids: &[String],
) -> Result<(), String> {
    let Value::Object(map) = manifest else {
        return Err("not a JSON object".into());
    };
    let pk = manifest_signature_ok(map)?;
    check_pinned_key(map, pk, pinned_key_ids)?;

    let m_records = map.get("records").and_then(Value::as_u64).unwrap_or(0) as usize;
    if m_records > line_hashes.len() {
        return Err(format!(
            "records mismatch: manifest pins {m_records}, file has {} — file truncated",
            line_hashes.len()
        ));
    }
    let m_head = map.get("head").and_then(Value::as_str);
    let expected_head = m_records.checked_sub(1).map(|i| line_hashes[i].as_str());
    if m_head != expected_head {
        return Err(format!(
            "head mismatch: manifest pins {} at record {m_records}, file chain has {} there — tail was altered",
            m_head.unwrap_or("null"),
            expected_head.unwrap_or("null"),
        ));
    }
    let m_prev_day = map.get("prev_day_head").and_then(Value::as_str);
    if m_prev_day != first_prev {
        return Err(format!(
            "prev_day_head mismatch: manifest pins {}, first record chains to {}",
            m_prev_day.unwrap_or("null"),
            first_prev.unwrap_or("null"),
        ));
    }
    Ok(())
}

/// Every anchored manifest snapshot for this day must be a *prefix* of
/// the local chain: the anchored head must be exactly the hash of local
/// record #records. A day rewritten after shipping — even
/// self-consistently, by someone holding the signing key — cannot
/// reproduce a head that was anchored before the rewrite.
///
/// No snapshots for the day is not an error (shipping may lag or
/// postdate the day); the anchors prove what they cover, no more.
fn check_anchors(
    anchor_root: &Path,
    day_stem: &str,
    line_hashes: &[String],
    pinned_key_ids: &[String],
) -> Result<(), String> {
    let dir = anchor_root.join("manifests").join(day_stem);
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("anchor store {}: {e}", dir.display())),
    };
    for entry in entries {
        let path = entry.map_err(|e| format!("anchor store: {e}"))?.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?")
            .to_string();
        let value: Value = fs::read(&path)
            .map_err(|e| format!("anchor {name}: {e}"))
            .and_then(|b| {
                serde_json::from_slice(&b).map_err(|e| format!("anchor {name}: invalid JSON: {e}"))
            })?;
        let Value::Object(map) = &value else {
            return Err(format!("anchor {name}: not a JSON object"));
        };
        let pk = manifest_signature_ok(map).map_err(|e| format!("anchor {name}: {e}"))?;
        check_pinned_key(map, pk, pinned_key_ids).map_err(|e| format!("anchor {name}: {e}"))?;

        let a_records = map.get("records").and_then(Value::as_u64).unwrap_or(0) as usize;
        let a_head = map.get("head").and_then(Value::as_str);
        if a_records > line_hashes.len() {
            return Err(format!(
                "anchor {name}: pins {a_records} records, local file has {} — \
                 local trail truncated or rewritten after shipping",
                line_hashes.len()
            ));
        }
        if a_records > 0 && a_head != Some(line_hashes[a_records - 1].as_str()) {
            return Err(format!(
                "anchor {name}: anchored head {} is not the local chain's hash at record \
                 {a_records} — local trail rewritten after shipping",
                a_head.unwrap_or("null"),
            ));
        }
    }
    Ok(())
}

/// Hash of the last record in a day file (assumes the file just verified).
fn read_head(path: &Path) -> std::io::Result<Option<String>> {
    let file = fs::File::open(path)?;
    let mut head = None;
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        head = serde_json::from_str::<Value>(&line)
            .ok()
            .and_then(|v| v.get("hash").and_then(Value::as_str).map(String::from));
    }
    Ok(head)
}
