//! Per-run dossier export — the thing you hand an investigator.
//!
//! A bundle is one JSON document holding every record of a run (in
//! chain order), the bytes of every artifact those records pinned
//! (base64, keyed by sha256), and the signed manifests of the days the
//! run touched. `verify_export` re-proves all of it offline: record
//! hashes, artifact digests, manifest signatures.
//!
//! Scope honesty: the bundle proves its records are *authentic*
//! (hashes recompute) and its manifests are *signed*, but proving the
//! records' membership in the full chain still requires the day files
//! (and anchors) the bundle references — a run's records interleave
//! with other runs', so their `prev` links point outside the bundle.
//! The bundle records each source file so an auditor can go one level
//! deeper when they need to.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;

use base64::Engine as _;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::recorder::{canonical, hash_hex};

/// Collect a run's dossier from the data dir.
pub fn export_run(data_dir: &Path, run_id: &str) -> std::io::Result<Value> {
    let mut records: Vec<Value> = Vec::new();
    let mut artifacts = Map::new();
    let mut manifests: Vec<Value> = Vec::new();

    let mut day_files: Vec<_> = Vec::new();
    collect_jsonl(data_dir, &mut day_files)?;
    day_files.sort_by_key(|p| p.file_name().map(|n| n.to_os_string()));

    for day in &day_files {
        let mut touched = false;
        for line in BufReader::new(fs::File::open(day)?).lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if value.get("run").and_then(Value::as_str) != Some(run_id) {
                continue;
            }
            touched = true;
            // Artifact records carry their blob into the bundle.
            if value.get("kind").and_then(Value::as_str) == Some("artifact") {
                if let (Some(rel), Some(sha)) = (
                    value.pointer("/body/path").and_then(Value::as_str),
                    value.pointer("/body/sha256").and_then(Value::as_str),
                ) {
                    let bytes = fs::read(data_dir.join(rel))?;
                    artifacts.insert(
                        sha.to_string(),
                        Value::String(base64::engine::general_purpose::STANDARD.encode(&bytes)),
                    );
                }
            }
            let mut record = value;
            record["source_file"] = Value::String(
                day.strip_prefix(data_dir)
                    .unwrap_or(day)
                    .to_string_lossy()
                    .into_owned(),
            );
            records.push(record);
        }
        if touched {
            let manifest_path = day.with_file_name(format!(
                "{}.manifest.json",
                day.file_stem().and_then(|s| s.to_str()).unwrap_or_default()
            ));
            if let Ok(bytes) = fs::read(&manifest_path) {
                if let Ok(m) = serde_json::from_slice::<Value>(&bytes) {
                    manifests.push(m);
                }
            }
        }
    }

    if records.is_empty() {
        return Err(std::io::Error::other(format!(
            "no records for run {run_id}"
        )));
    }
    Ok(json!({
        "trackward_export": 1,
        "run": run_id,
        "generated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        "records": records,
        "artifacts": Value::Object(artifacts),
        "manifests": manifests,
    }))
}

/// Re-prove a bundle offline: every record's hash, every artifact's
/// digest, every manifest's signature. Returns the first problem found.
pub fn verify_export(bundle: &Value) -> Result<(), String> {
    let records = bundle
        .get("records")
        .and_then(Value::as_array)
        .ok_or("missing records")?;
    for (i, record) in records.iter().enumerate() {
        let Value::Object(map) = record else {
            return Err(format!("record {i}: not an object"));
        };
        let mut map = map.clone();
        map.remove("source_file"); // export metadata, not part of the hash
        let Some(Value::String(stored)) = map.remove("hash") else {
            return Err(format!("record {i}: missing hash"));
        };
        let computed = hash_hex(&canonical(&map));
        if computed != stored {
            return Err(format!(
                "record {i}: hash mismatch (stored {stored}, computed {computed}) — record altered"
            ));
        }
    }

    let artifacts = bundle
        .get("artifacts")
        .and_then(Value::as_object)
        .ok_or("missing artifacts")?;
    for (sha, b64) in artifacts {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64.as_str().ok_or("artifact not base64 string")?)
            .map_err(|e| format!("artifact {sha}: {e}"))?;
        let computed = hex::encode(Sha256::digest(&bytes));
        if &computed != sha {
            return Err(format!(
                "artifact {sha}: bytes hash to {computed} — blob altered"
            ));
        }
    }

    let manifests = bundle
        .get("manifests")
        .and_then(Value::as_array)
        .ok_or("missing manifests")?;
    for (i, m) in manifests.iter().enumerate() {
        let Value::Object(map) = m else {
            return Err(format!("manifest {i}: not an object"));
        };
        crate::verify::manifest_signature_ok(map).map_err(|e| format!("manifest {i}: {e}"))?;
    }
    Ok(())
}

fn collect_jsonl(dir: &Path, out: &mut Vec<std::path::PathBuf>) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_jsonl(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "jsonl") {
            out.push(path);
        }
    }
    Ok(())
}
