//! Off-host custody: ship the trail to storage the recorder can only
//! add to, never rewrite.
//!
//! Local signatures prove nothing against an attacker who owns the
//! recorder host *and* the signing key — they can rewrite a day
//! self-consistently. The countermeasure is anchoring: every manifest
//! state is shipped as an immutable object (named by record count +
//! head hash, never overwritten) to an external sink. An auditor then
//! verifies the local trail *against the anchors*; a rewritten chain
//! cannot reproduce a head that was anchored before the rewrite.
//!
//! Sinks:
//! - `Sink::dir(path)` — a mounted WORM share, an rsync target, or a
//!   test double. Also what an auditor points `verify --anchors` at
//!   after downloading a bucket.
//! - `Sink::s3(...)` — S3 (or compatible) bucket. For audit-grade
//!   custody use Object Lock in compliance mode, put-only credentials,
//!   and a different account/principal than the recorder host.
//!
//! Layout in the sink:
//!
//! ```text
//! days/YYYY-MM/YYYY-MM-DD.jsonl              # re-shipped as it grows
//! manifests/YYYY-MM-DD/<records>-<head16>.json  # immutable, one per state
//! artifacts/<sha256>                         # content-addressed, once
//! ```

use std::path::{Path, PathBuf};

use serde_json::Value;

pub enum Sink {
    Dir(PathBuf),
    S3 {
        client: Box<aws_sdk_s3::Client>,
        bucket: String,
        prefix: String,
    },
}

impl Sink {
    pub fn dir(path: impl Into<PathBuf>) -> Self {
        Sink::Dir(path.into())
    }

    /// S3 sink from ambient AWS config (`AWS_*` env / profile).
    /// `endpoint` covers MinIO and other S3-compatibles.
    pub async fn s3(bucket: String, prefix: String, endpoint: Option<String>) -> Self {
        let base = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
        let mut builder = aws_sdk_s3::config::Builder::from(&base);
        if let Some(ep) = endpoint {
            builder = builder.endpoint_url(ep).force_path_style(true);
        }
        Sink::S3 {
            client: Box::new(aws_sdk_s3::Client::from_conf(builder.build())),
            bucket,
            prefix,
        }
    }

    async fn put(&self, key: &str, bytes: Vec<u8>) -> std::io::Result<()> {
        match self {
            Sink::Dir(root) => {
                let path = root.join(key);
                std::fs::create_dir_all(path.parent().expect("sink key has a parent"))?;
                // Two-phase so a crashed ship never leaves a torn object.
                let tmp = path.with_extension("tmp");
                std::fs::write(&tmp, &bytes)?;
                std::fs::rename(&tmp, &path)
            }
            Sink::S3 {
                client,
                bucket,
                prefix,
            } => client
                .put_object()
                .bucket(bucket)
                .key(format!("{prefix}{key}"))
                .body(bytes.into())
                .send()
                .await
                .map(|_| ())
                .map_err(|e| std::io::Error::other(format!("s3 put {key}: {e}"))),
        }
    }

    /// Size of the shipped object, or None if absent. Sizes are enough
    /// for change detection: day files are append-only, manifests and
    /// artifacts are content-addressed keys.
    async fn size(&self, key: &str) -> std::io::Result<Option<u64>> {
        match self {
            Sink::Dir(root) => match std::fs::metadata(root.join(key)) {
                Ok(m) => Ok(Some(m.len())),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            },
            Sink::S3 {
                client,
                bucket,
                prefix,
            } => {
                match client
                    .head_object()
                    .bucket(bucket)
                    .key(format!("{prefix}{key}"))
                    .send()
                    .await
                {
                    Ok(head) => Ok(head.content_length().map(|l| l as u64)),
                    Err(e) if is_not_found(&e) => Ok(None),
                    Err(e) => Err(std::io::Error::other(format!("s3 head {key}: {e}"))),
                }
            }
        }
    }
}

fn is_not_found(
    e: &aws_sdk_s3::error::SdkError<aws_sdk_s3::operation::head_object::HeadObjectError>,
) -> bool {
    matches!(
        e,
        aws_sdk_s3::error::SdkError::ServiceError(se) if se.err().is_not_found()
    )
}

pub struct ShipSummary {
    pub uploaded: usize,
}

pub struct Shipper {
    data_dir: PathBuf,
    sink: Sink,
}

impl Shipper {
    pub fn new(data_dir: impl Into<PathBuf>, sink: Sink) -> Self {
        Self {
            data_dir: data_dir.into(),
            sink,
        }
    }

    /// Ship everything that changed since the sink last saw it.
    /// Stateless on our side — change detection compares against the
    /// sink itself, so restarts and multiple shippers are safe.
    pub async fn ship_once(&self) -> std::io::Result<ShipSummary> {
        let mut uploaded = 0usize;

        for month in read_dir_sorted(&self.data_dir)? {
            if !month.is_dir() {
                continue;
            }
            let month_name = file_name(&month);

            for entry in read_dir_sorted(&month)? {
                let name = file_name(&entry);

                if name.ends_with(".jsonl") {
                    // Day file: append-only, so "grew" means "re-ship".
                    let bytes = std::fs::read(&entry)?;
                    let key = format!("days/{month_name}/{name}");
                    if self.sink.size(&key).await? != Some(bytes.len() as u64) {
                        self.sink.put(&key, bytes).await?;
                        uploaded += 1;
                    }
                } else if name.ends_with(".manifest.json") {
                    // Manifest: one immutable object per signed state.
                    let bytes = std::fs::read(&entry)?;
                    let m: Value = serde_json::from_slice(&bytes)
                        .map_err(|e| std::io::Error::other(format!("{}: {e}", entry.display())))?;
                    let date = m.get("date").and_then(Value::as_str).unwrap_or("unknown");
                    let records = m.get("records").and_then(Value::as_u64).unwrap_or(0);
                    let head = m.get("head").and_then(Value::as_str).unwrap_or("null");
                    let key = format!(
                        "manifests/{date}/{records:012}-{}.json",
                        &head[..16.min(head.len())]
                    );
                    if self.sink.size(&key).await?.is_none() {
                        self.sink.put(&key, bytes).await?;
                        uploaded += 1;
                    }
                } else if entry.is_dir() && name == "artifacts" {
                    for blob in read_dir_sorted(&entry)? {
                        let key = format!("artifacts/{}", file_name(&blob));
                        if self.sink.size(&key).await?.is_none() {
                            self.sink.put(&key, std::fs::read(&blob)?).await?;
                            uploaded += 1;
                        }
                    }
                }
            }
        }
        Ok(ShipSummary { uploaded })
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_string()
}

fn read_dir_sorted(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut entries = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .map(|e| e.map(|e| e.path()))
            .collect::<Result<Vec<_>, _>>()?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    entries.sort();
    Ok(entries)
}
