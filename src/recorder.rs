//! Append-only, hash-chained JSONL writer with signed day manifests.
//!
//! One `Recorder` per process; a mutex serializes appends so the chain
//! tip can't race. Files are partitioned by *local* calendar day (the
//! folder a human looks in should match their wall clock); timestamps
//! inside records are UTC.
//!
//! Every append also rewrites the day's manifest — a small JSON doc
//! pinning the chain head, record count, and the previous day's head,
//! signed with the pinned Ed25519 key. The manifest is what turns the
//! chain from "edits are detectable" into "truncation and deletion are
//! detectable too".

use std::fs;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};

use chrono::{Local, NaiveDate, SecondsFormat, Utc};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;

use crate::signing::SigningService;

pub struct Recorder {
    data_dir: PathBuf,
    signing: SigningService,
    tip: Mutex<Option<Tip>>,
    /// Held for the recorder's lifetime once the first append succeeds.
    /// flock on `<data_dir>/.lock` — two writers would fork the chain,
    /// so the second one is refused loudly instead.
    lock: std::sync::Mutex<Option<fs::File>>,
    /// Graduated shedding threshold: below this much free space,
    /// artifacts are refused (bulky blobs first) while events — the
    /// audit signal — keep flowing. `TRACKWARD_MIN_FREE_MB`, default 500.
    min_free_mb: u64,
}

/// Free space (MiB) on the filesystem holding `path`.
pub fn free_mb(path: &Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(std::io::Error::other)?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((st.f_bavail as u64).saturating_mul(st.f_frsize as u64) / (1024 * 1024))
}

/// mkdir -p with 0700 on every created component. The trail records
/// everything an agent sees — prompts, tool output, whatever secrets
/// scroll past — so it is private by construction.
fn create_private_dirs(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

struct Tip {
    date: NaiveDate,
    /// Hash of the last record in today's file (None: file empty/absent).
    prev: Option<String>,
    /// Head of the most recent earlier day file, chained into today's
    /// first record and pinned in today's manifest.
    prev_day_head: Option<String>,
    records: u64,
    /// Wall-clock time of the last append; a later "now" earlier than
    /// this is a clock step, recorded as an observation in the trail.
    last_ts: Option<chrono::DateTime<Utc>>,
    /// Set when `load_tip` quarantined a torn tail; the next append
    /// queues it as a `tail_salvaged` record so the surgery is itself
    /// in the chain.
    pending_salvage: Option<Value>,
}

/// `data_dir/2026-07/2026-07-14.jsonl` for the given date.
pub fn day_file(data_dir: &Path, date: NaiveDate) -> PathBuf {
    data_dir
        .join(date.format("%Y-%m").to_string())
        .join(format!("{}.jsonl", date.format("%Y-%m-%d")))
}

/// `data_dir/2026-07/2026-07-14.manifest.json` for the given date.
pub fn manifest_file(data_dir: &Path, date: NaiveDate) -> PathBuf {
    data_dir
        .join(date.format("%Y-%m").to_string())
        .join(format!("{}.manifest.json", date.format("%Y-%m-%d")))
}

/// Canonical bytes of a JSON object: serde_json with the given key
/// absent. serde_json's default `Map` is a `BTreeMap`, so keys
/// serialize sorted and re-serializing a parsed line reproduces the
/// exact bytes.
pub fn canonical(record: &Map<String, Value>) -> String {
    serde_json::to_string(&Value::Object(record.clone())).expect("record serialization")
}

pub fn hash_hex(canonical: &str) -> String {
    hex::encode(Sha256::digest(canonical.as_bytes()))
}

impl Recorder {
    pub fn new(data_dir: impl Into<PathBuf>, signing: SigningService) -> Self {
        Self {
            data_dir: data_dir.into(),
            signing,
            tip: Mutex::new(None),
            lock: std::sync::Mutex::new(None),
            min_free_mb: std::env::var("TRACKWARD_MIN_FREE_MB")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(500),
        }
    }

    /// Override the artifact-shedding threshold (tests).
    #[doc(hidden)]
    pub fn with_min_free_mb(mut self, mb: u64) -> Self {
        self.min_free_mb = mb;
        self
    }

    /// Take (or confirm) the exclusive writer lock. Advisory flock,
    /// released automatically when the recorder (or its process) dies —
    /// no stale-pidfile problem.
    fn ensure_writer_lock(&self) -> std::io::Result<()> {
        let mut guard = self.lock.lock().expect("lock mutex");
        if guard.is_some() {
            return Ok(());
        }
        create_private_dirs(&self.data_dir)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(self.data_dir.join(".lock"))?;
        let rc = unsafe {
            libc::flock(
                std::os::fd::AsRawFd::as_raw_fd(&file),
                libc::LOCK_EX | libc::LOCK_NB,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::other(format!(
                "data dir lock on {}: held by another trackward recorder",
                self.data_dir.display()
            )));
        }
        *guard = Some(file);
        Ok(())
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn signing(&self) -> &SigningService {
        &self.signing
    }

    /// Append one record to today's file, re-sign today's manifest, and
    /// return the record (including its `hash`).
    pub async fn append(
        &self,
        run: Option<&str>,
        actor: &str,
        kind: &str,
        body: Value,
    ) -> std::io::Result<Value> {
        self.append_spooled(run, actor, kind, body, None).await
    }

    /// `append` plus a source-claimed timestamp (`ts_source`), as
    /// harvested from a capture layer's spool. `ts` stays the
    /// recorder's own clock — it governs chain order and day placement,
    /// so an agent-side clock problem can't misroute evidence.
    pub async fn append_spooled(
        &self,
        run: Option<&str>,
        actor: &str,
        kind: &str,
        body: Value,
        ts_source: Option<&str>,
    ) -> std::io::Result<Value> {
        self.append_on_full(Local::now().date_naive(), run, actor, kind, body, ts_source)
            .await
    }

    /// Test hook: pretend the previous append happened at `ts`, so
    /// clock-regression handling can be exercised without a real step.
    #[doc(hidden)]
    pub async fn force_last_ts_for_test(&self, ts: chrono::DateTime<Utc>) {
        if let Some(tip) = self.tip.lock().await.as_mut() {
            tip.last_ts = Some(ts);
        }
    }

    /// Testable core of `append` with the day made explicit. Not for
    /// production callers — appending to a past date would fork that
    /// day's chain.
    #[doc(hidden)]
    pub async fn append_on(
        &self,
        date: NaiveDate,
        run: Option<&str>,
        actor: &str,
        kind: &str,
        body: Value,
    ) -> std::io::Result<Value> {
        self.append_on_full(date, run, actor, kind, body, None)
            .await
    }

    async fn append_on_full(
        &self,
        date: NaiveDate,
        run: Option<&str>,
        actor: &str,
        kind: &str,
        body: Value,
        ts_source: Option<&str>,
    ) -> std::io::Result<Value> {
        let mut tip = self.tip.lock().await;
        self.ensure_writer_lock()?;

        // (Re)load the chain tip on first append and at day rollover, so
        // restarting the service continues an existing chain.
        if tip.as_ref().map(|t| t.date) != Some(date) {
            *tip = Some(self.load_tip(date)?);
        }
        let t = tip.as_mut().expect("tip set above");

        // A backwards wall-clock step becomes an observation in the
        // trail, not silent weirdness. (Chain order never depended on
        // the clock; this is for the humans reading timestamps later.)
        let now = Utc::now();
        type Queued = (Option<String>, String, String, Value, Option<String>);
        let mut queue: Vec<Queued> = Vec::new();
        if let Some(salvage) = t.pending_salvage.take() {
            queue.push((
                None,
                "trackward".into(),
                "tail_salvaged".into(),
                salvage,
                None,
            ));
        }
        if let Some(last) = t.last_ts {
            if now + chrono::Duration::seconds(1) < last {
                queue.push((
                    None,
                    "trackward".into(),
                    "clock_step".into(),
                    serde_json::json!({
                        "from": last.to_rfc3339_opts(SecondsFormat::Micros, true),
                        "to": now.to_rfc3339_opts(SecondsFormat::Micros, true),
                    }),
                    None,
                ));
            }
        }
        queue.push((
            run.map(String::from),
            actor.to_string(),
            kind.to_string(),
            body,
            ts_source.map(String::from),
        ));

        let path = day_file(&self.data_dir, date);
        create_private_dirs(path.parent().expect("day file has a parent"))?;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;

        let mut last_record = None;
        for (run, actor, kind, body, ts_source) in queue {
            let prev = t.prev.clone().or_else(|| t.prev_day_head.clone());
            let mut record = Map::new();
            record.insert(
                "ts".into(),
                Value::String(now.to_rfc3339_opts(SecondsFormat::Micros, true)),
            );
            if let Some(src) = ts_source {
                record.insert("ts_source".into(), Value::String(src));
            }
            record.insert("run".into(), run.map(Value::String).unwrap_or(Value::Null));
            record.insert("actor".into(), Value::String(actor));
            record.insert("kind".into(), Value::String(kind));
            record.insert("body".into(), body);
            record.insert(
                "prev".into(),
                prev.map(Value::String).unwrap_or(Value::Null),
            );

            let hash = hash_hex(&canonical(&record));
            record.insert("hash".into(), Value::String(hash.clone()));

            let line = serde_json::to_string(&Value::Object(record.clone()))
                .expect("record serialization");
            writeln!(file, "{line}")?;

            t.prev = Some(hash);
            t.records += 1;
            last_record = Some(record);
        }
        // The record is evidence the moment we acknowledge it; a power
        // loss must not un-happen it.
        file.sync_all()?;

        t.last_ts = Some(now);
        self.write_manifest(date, t)?;

        Ok(Value::Object(last_record.expect("queue is never empty")))
    }

    /// Store a blob content-addressed under the month's `artifacts/`
    /// folder and append an `artifact` record pinning its sha256 into
    /// the chain. Returns the record. Idempotent per content.
    pub async fn store_artifact(
        &self,
        run: Option<&str>,
        actor: &str,
        label: &str,
        media_type: &str,
        bytes: &[u8],
    ) -> std::io::Result<Value> {
        create_private_dirs(&self.data_dir)?;
        let free = free_mb(&self.data_dir)?;
        if free < self.min_free_mb {
            return Err(std::io::Error::other(format!(
                "disk pressure: {free} MiB free < {} MiB threshold — refusing artifact \
                 ({} bytes); events keep flowing",
                self.min_free_mb,
                bytes.len()
            )));
        }
        let sha256 = hex::encode(Sha256::digest(bytes));
        let date = Local::now().date_naive();
        let rel_path = format!("{}/artifacts/{}", date.format("%Y-%m"), sha256);
        let abs_path = self.data_dir.join(&rel_path);
        create_private_dirs(abs_path.parent().expect("artifact dir"))?;
        if !abs_path.exists() {
            fs::write(&abs_path, bytes)?;
        }
        self.append(
            run,
            actor,
            "artifact",
            serde_json::json!({
                "label": label,
                "media_type": media_type,
                "sha256": sha256,
                "bytes": bytes.len(),
                "path": rel_path,
            }),
        )
        .await
    }

    fn load_tip(&self, date: NaiveDate) -> std::io::Result<Tip> {
        let path = day_file(&self.data_dir, date);
        let mut tail = read_chain_tail(&path)?;

        // A final line with no terminating newline is a torn write —
        // kill -9 or ENOSPC mid-append. Quarantine it (never destroy
        // evidence), truncate back to the last complete record, and
        // queue a `tail_salvaged` record so the surgery is itself in
        // the chain. A *newline-terminated* invalid line is different:
        // nothing we write produces one, so that stays a hard refusal.
        let mut pending_salvage = None;
        if let Some((offset, fragment)) = tail.torn.take() {
            let sidecar = path.with_extension("jsonl.torn");
            {
                let mut sc = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&sidecar)?;
                sc.write_all(&fragment)?;
                sc.write_all(b"\n")?;
                sc.sync_all()?;
            }
            let f = fs::OpenOptions::new().write(true).open(&path)?;
            f.set_len(offset)?;
            f.sync_all()?;
            let sha256 = hex::encode(Sha256::digest(&fragment));
            tracing::warn!(
                file = %path.display(),
                bytes = fragment.len(),
                sha256 = %sha256,
                "torn tail quarantined — crash mid-append recovered"
            );
            pending_salvage = Some(serde_json::json!({
                "bytes": fragment.len(),
                "sha256": sha256,
                "sidecar": sidecar
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default(),
            }));
        }

        let prev_day_head = match self.latest_day_before(date)? {
            Some(d) => read_chain_tail(&day_file(&self.data_dir, d))?.last_hash,
            None => None,
        };
        Ok(Tip {
            date,
            prev: tail.last_hash,
            prev_day_head,
            records: tail.records,
            // Regression detection restarts fresh after a reload; a
            // step across a restart is indistinguishable from downtime.
            last_ts: None,
            pending_salvage,
        })
    }

    /// Most recent day strictly before `date` that has a day file.
    fn latest_day_before(&self, date: NaiveDate) -> std::io::Result<Option<NaiveDate>> {
        let mut best: Option<NaiveDate> = None;
        let months = match fs::read_dir(&self.data_dir) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        for month in months {
            let month = month?.path();
            if !month.is_dir() {
                continue;
            }
            for entry in fs::read_dir(&month)? {
                let path = entry?.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let Some(stem) = name.strip_suffix(".jsonl") else {
                    continue;
                };
                let Ok(d) = NaiveDate::parse_from_str(stem, "%Y-%m-%d") else {
                    continue;
                };
                if d < date && best.is_none_or(|b| d > b) {
                    best = Some(d);
                }
            }
        }
        Ok(best)
    }

    /// Rewrite the day's signed manifest (atomic: tmp + rename).
    fn write_manifest(&self, date: NaiveDate, tip: &Tip) -> std::io::Result<()> {
        let mut m = Map::new();
        m.insert(
            "date".into(),
            Value::String(date.format("%Y-%m-%d").to_string()),
        );
        m.insert(
            "file".into(),
            Value::String(format!("{}.jsonl", date.format("%Y-%m-%d"))),
        );
        m.insert("records".into(), Value::Number(tip.records.into()));
        m.insert(
            "head".into(),
            tip.prev.clone().map(Value::String).unwrap_or(Value::Null),
        );
        m.insert(
            "prev_day_head".into(),
            tip.prev_day_head
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        m.insert("key_id".into(), Value::String(self.signing.key_id.clone()));
        m.insert(
            "public_key_hex".into(),
            Value::String(self.signing.public_key_hex.clone()),
        );
        m.insert(
            "signed_at".into(),
            Value::String(Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)),
        );
        let signature = self.signing.sign_hex(canonical(&m).as_bytes());
        m.insert("signature".into(), Value::String(signature));

        let path = manifest_file(&self.data_dir, date);
        let tmp = path.with_extension("json.tmp");
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&serde_json::to_vec(&Value::Object(m)).expect("manifest"))?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &path)
    }
}

struct ChainTail {
    last_hash: Option<String>,
    records: u64,
    /// A final line with no terminating newline — a torn write from a
    /// crash mid-append: (byte offset where it starts, its bytes).
    torn: Option<(u64, Vec<u8>)>,
}

/// Walk a day file's records. A *complete* malformed line means a
/// corrupt file — refuse to chain onto it rather than silently forking
/// the chain. An *unterminated* final line is a torn write, returned
/// for the caller to salvage.
fn read_chain_tail(path: &Path) -> std::io::Result<ChainTail> {
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ChainTail {
                last_hash: None,
                records: 0,
                torn: None,
            })
        }
        Err(e) => return Err(e),
    };
    let mut reader = BufReader::new(file);
    let mut last: Option<String> = None;
    let mut count = 0u64;
    let mut offset = 0u64;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        buf.clear();
        let n = std::io::BufRead::read_until(&mut reader, b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if buf.last() != Some(&b'\n') {
            return Ok(ChainTail {
                last_hash: last,
                records: count,
                torn: Some((offset, buf.clone())),
            });
        }
        offset += n as u64;
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let hash = serde_json::from_str::<Value>(line)
            .ok()
            .and_then(|v| v.get("hash").and_then(Value::as_str).map(String::from))
            .ok_or_else(|| {
                std::io::Error::other(format!(
                    "{}: line {} is not a trackward record; refusing to append",
                    path.display(),
                    count + 1
                ))
            })?;
        last = Some(hash);
        count += 1;
    }
    Ok(ChainTail {
        last_hash: last,
        records: count,
        torn: None,
    })
}
