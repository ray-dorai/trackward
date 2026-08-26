//! Spool harvesting — the recorder as witness, not correspondent.
//!
//! Capture layers append raw lines to per-session spool files
//! (`<spool_dir>/<layer>-<session>.jsonl`); their hot path is a local
//! append that cannot hang and cannot be refused. The harvester tails
//! those spools on its own clock and applies the trust machinery —
//! chain, sign, ship — at ingestion, which is where trust begins
//! anyway (a producer could always have lied; the spool changes
//! nothing about that).
//!
//! Spool line shape (all fields optional except `kind`):
//!
//! ```json
//! {"ts": "<source-claimed>", "actor": "…", "run": "…", "kind": "…", "body": {…}}
//! ```
//!
//! Special kind `artifact_file`: `body.path` names a file on this host;
//! the harvester reads it, verifies `body.sha256` when present, stores
//! the blob content-addressed, and records a proper `artifact` — so
//! capture layers never push bytes, only references.
//!
//! Semantics: **at-least-once**. Cursors persist after the chain
//! append, so a crash between the two duplicates records rather than
//! losing them — duplicates are honest ("recorded twice"), gaps are
//! not. A trailing line without `\n` is a write in progress and waits
//! for the next tick.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::recorder::Recorder;

pub struct Harvester {
    spool_dir: PathBuf,
    cursor_path: PathBuf,
    /// Byte offset already ingested, per spool file name.
    cursors: HashMap<String, u64>,
}

pub struct SpoolStatus {
    pub file: String,
    pub undrained_bytes: u64,
    pub idle_secs: Option<i64>,
}

impl Harvester {
    pub fn new(spool_dir: impl Into<PathBuf>, data_dir: impl Into<PathBuf>) -> Self {
        let cursor_path = data_dir.into().join(".harvest-cursors.json");
        let cursors = fs::read(&cursor_path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Self {
            spool_dir: spool_dir.into(),
            cursor_path,
            cursors,
        }
    }

    /// Drain every complete, un-ingested spool line into the chain.
    /// Returns the number of records ingested.
    pub async fn harvest_once(&mut self, recorder: &Recorder) -> std::io::Result<usize> {
        let mut ingested = 0usize;
        for path in self.spool_files()? {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            let start = *self.cursors.get(&name).unwrap_or(&0);
            let mut file = fs::File::open(&path)?;
            let len = file.metadata()?.len();
            if len <= start {
                continue;
            }
            file.seek(SeekFrom::Start(start))?;
            let mut buf = Vec::with_capacity((len - start) as usize);
            file.take(len - start).read_to_end(&mut buf)?;

            // Only complete lines; a trailing partial write waits.
            let complete = match buf.iter().rposition(|&b| b == b'\n') {
                Some(last_newline) => &buf[..=last_newline],
                None => continue,
            };
            let mut consumed = 0u64;
            for raw in complete.split_inclusive(|&b| b == b'\n') {
                consumed += raw.len() as u64;
                let line = String::from_utf8_lossy(raw);
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                self.ingest_line(recorder, &name, line).await?;
                ingested += 1;
            }
            self.cursors.insert(name, start + consumed);
            self.persist_cursors()?;
        }
        Ok(ingested)
    }

    async fn ingest_line(
        &self,
        recorder: &Recorder,
        spool_name: &str,
        line: &str,
    ) -> std::io::Result<()> {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            // Completeness beats tidiness: a broken producer is itself
            // evidence, and must not be able to hide by being broken.
            recorder
                .append(
                    None,
                    &format!("spool:{spool_name}"),
                    "spool_malformed",
                    json!({ "raw": line }),
                )
                .await?;
            return Ok(());
        };
        let run = value.get("run").and_then(Value::as_str).map(String::from);
        let actor = value
            .get("actor")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let kind = value
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("event")
            .to_string();
        let ts_source = value.get("ts").and_then(Value::as_str).map(String::from);
        let body = value.get("body").cloned().unwrap_or(Value::Null);

        if kind == "artifact_file" {
            return self
                .ingest_artifact_file(
                    recorder,
                    run.as_deref(),
                    &actor,
                    &body,
                    ts_source.as_deref(),
                )
                .await;
        }
        recorder
            .append_spooled(run.as_deref(), &actor, &kind, body, ts_source.as_deref())
            .await?;
        Ok(())
    }

    /// Artifact by reference: read the named file, check the claimed
    /// sha256 when given, store content-addressed. A wrong claim or an
    /// unreadable path is recorded as `artifact_error` — the request
    /// itself is evidence either way.
    async fn ingest_artifact_file(
        &self,
        recorder: &Recorder,
        run: Option<&str>,
        actor: &str,
        body: &Value,
        _ts_source: Option<&str>,
    ) -> std::io::Result<()> {
        let path = body.get("path").and_then(Value::as_str).unwrap_or_default();
        let label = body
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let media_type = body
            .get("media_type")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream");
        let claimed_sha = body.get("sha256").and_then(Value::as_str);

        let error = |msg: String| json!({ "request": body, "error": msg });
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                recorder
                    .append(
                        run,
                        actor,
                        "artifact_error",
                        error(format!("unreadable: {e}")),
                    )
                    .await?;
                return Ok(());
            }
        };
        let actual_sha = hex::encode(Sha256::digest(&bytes));
        if let Some(claimed) = claimed_sha {
            if claimed != actual_sha {
                recorder
                    .append(
                        run,
                        actor,
                        "artifact_error",
                        error(format!(
                            "sha mismatch: claimed {claimed}, file is {actual_sha} — \
                             file changed between capture and harvest"
                        )),
                    )
                    .await?;
                return Ok(());
            }
        }
        // Shedding (disk pressure) or any store failure must not stall
        // the event stream — record the refusal and move on.
        if let Err(e) = recorder
            .store_artifact(run, actor, label, media_type, &bytes)
            .await
        {
            recorder
                .append(run, actor, "artifact_error", error(e.to_string()))
                .await?;
        }
        Ok(())
    }

    /// Per-spool drain state, for `trackward status`: how far behind
    /// the harvester is, and how long each capture source has been
    /// silent.
    pub fn status(&self) -> std::io::Result<Vec<SpoolStatus>> {
        let mut out = Vec::new();
        for path in self.spool_files()? {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            let meta = fs::metadata(&path)?;
            let drained = *self.cursors.get(&name).unwrap_or(&0);
            let idle_secs = meta
                .modified()
                .ok()
                .and_then(|m| m.elapsed().ok())
                .map(|d| d.as_secs() as i64);
            out.push(SpoolStatus {
                file: name,
                undrained_bytes: meta.len().saturating_sub(drained),
                idle_secs,
            });
        }
        Ok(out)
    }

    fn spool_files(&self) -> std::io::Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        let entries = match fs::read_dir(&self.spool_dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(files),
            Err(e) => return Err(e),
        };
        for entry in entries {
            let path = entry?.path();
            if path.is_file() && path.extension().is_some_and(|e| e == "jsonl") {
                files.push(path);
            }
        }
        files.sort();
        Ok(files)
    }

    fn persist_cursors(&self) -> std::io::Result<()> {
        let tmp = self.cursor_path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec(&self.cursors).expect("cursors"))?;
        fs::rename(&tmp, &self.cursor_path)
    }
}

/// Default spool location, shared by convention with every capture
/// layer on this host.
pub fn default_spool_dir() -> PathBuf {
    std::env::var("TRACKWARD_SPOOL_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            Path::new(&std::env::var("HOME").unwrap_or_else(|_| ".".into()))
                .join(".trackward/spool")
        })
}
