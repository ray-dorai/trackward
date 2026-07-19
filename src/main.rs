use std::sync::Arc;
use std::time::Duration;

use trackward::recorder::Recorder;
use trackward::server::{build_router, AppState};
use trackward::ship::{Shipper, Sink};
use trackward::signing::SigningService;
use trackward::harvest::{default_spool_dir, Harvester};
use trackward::verify::{verify_dir_with_anchors, verify_file};

const USAGE: &str = "usage:
  trackward serve                      start the recorder (default)
  trackward harvest                    one-shot spool drain (serve runs this
                                       continuously); capture layers append to
                                       $TRACKWARD_SPOOL_DIR
  trackward ship                       one-shot ship to the configured sink
                                       (for cron; serve also ships on an
                                       interval when a sink is configured)
  trackward verify [PATH] [--key-id H] [--anchors DIR] [--max-gap SECS]
                                       audit chains + signed manifests in
                                       PATH (file or dir; default
                                       $TRACKWARD_DATA_DIR or ./trackward-data);
                                       --key-id pins the signing key,
                                       --anchors cross-checks against a copy
                                       of the ship sink, --max-gap reports
                                       recording silences longer than SECS
  trackward export <run-id> [-o FILE]  write a self-contained dossier for one
                                       run (records + artifacts + signed
                                       manifests); FILE defaults to
                                       trackward-run-<id>.json
  trackward status                     pre-flight check: last record age,
                                       per-spool capture liveness, drain
                                       backlog, disk free, key/ship config
  trackward keygen                     generate a signing key for production

env:
  TRACKWARD_DATA_DIR          output root (default ./trackward-data)
  TRACKWARD_LISTEN_ADDR       bind address (default 0.0.0.0:3000)
  TRACKWARD_AUTH_TOKEN        if set, POST routes require this bearer token
  TRACKWARD_ENV               `production` makes the signing key mandatory
  TRACKWARD_SIGNING_KEY_HEX   32-byte Ed25519 seed, hex-encoded
  TRACKWARD_SIGNING_KEY_FILE  file holding the seed (preferred: keeps the
                              key out of the environment)
  TRACKWARD_SHIP_S3_BUCKET    ship to this S3 bucket (Object Lock advised)
  TRACKWARD_SHIP_S3_PREFIX    key prefix in the bucket (default empty)
  TRACKWARD_SHIP_S3_ENDPOINT  custom endpoint (MinIO etc.)
  TRACKWARD_SHIP_DIR          ship to a directory (WORM mount / rsync target)
  TRACKWARD_SHIP_INTERVAL_SECS  ship cadence in serve (default 300)
  TRACKWARD_HEARTBEAT_SECS    heartbeat record cadence (default 600; 0 = off)";

fn data_dir() -> String {
    std::env::var("TRACKWARD_DATA_DIR").unwrap_or_else(|_| "./trackward-data".into())
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|s| !s.is_empty())
}

/// Build the ship sink from env; None when shipping is unconfigured.
async fn sink_from_env() -> Option<Sink> {
    let bucket = env_nonempty("TRACKWARD_SHIP_S3_BUCKET");
    let dir = env_nonempty("TRACKWARD_SHIP_DIR");
    match (bucket, dir) {
        (Some(_), Some(_)) => {
            eprintln!("set TRACKWARD_SHIP_S3_BUCKET or TRACKWARD_SHIP_DIR, not both");
            std::process::exit(2);
        }
        (Some(bucket), None) => Some(
            Sink::s3(
                bucket,
                env_nonempty("TRACKWARD_SHIP_S3_PREFIX").unwrap_or_default(),
                env_nonempty("TRACKWARD_SHIP_S3_ENDPOINT"),
            )
            .await,
        ),
        (None, Some(dir)) => Some(Sink::dir(dir)),
        (None, None) => None,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("serve") => serve(),
        Some("ship") => ship(),
        Some("harvest") => harvest(),
        Some("verify") => verify(&args[1..]),
        Some("export") => export(&args[1..]),
        Some("status") => status(),
        Some("keygen") => keygen(),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

fn keygen() {
    let seed: [u8; 32] = rand::random();
    let svc = SigningService::load("production", Some(&hex::encode(seed))).expect("keygen");
    println!("TRACKWARD_SIGNING_KEY_HEX={}", hex::encode(seed));
    println!("# public key: {}", svc.public_key_hex);
    println!("# key_id:     {}  <- pin this in verifiers", svc.key_id);
    println!("# Store the seed in your secret manager. Keep every public key");
    println!("# you have ever used: discarding one orphans the files it signed.");
}

fn ship() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let Some(sink) = sink_from_env().await else {
            eprintln!(
                "no ship sink configured: set TRACKWARD_SHIP_S3_BUCKET or TRACKWARD_SHIP_DIR"
            );
            std::process::exit(2);
        };
        match Shipper::new(data_dir(), sink).ship_once().await {
            Ok(summary) => println!("shipped {} object(s)", summary.uploaded),
            Err(e) => {
                eprintln!("trackward ship: {e}");
                std::process::exit(1);
            }
        }
    });
}

fn export(args: &[String]) {
    let mut run_id = None;
    let mut out = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-o" => out = it.next().cloned(),
            _ => run_id = Some(a.clone()),
        }
    }
    let Some(run_id) = run_id else {
        eprintln!("{USAGE}");
        std::process::exit(2);
    };
    let bundle = match trackward::export::export_run(std::path::Path::new(&data_dir()), &run_id) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("trackward export: {e}");
            std::process::exit(1);
        }
    };
    // Prove the bundle before handing it over.
    if let Err(e) = trackward::export::verify_export(&bundle) {
        eprintln!("trackward export: bundle failed self-verification: {e}");
        std::process::exit(1);
    }
    let out = out.unwrap_or_else(|| format!("trackward-run-{run_id}.json"));
    let records = bundle["records"].as_array().map(|r| r.len()).unwrap_or(0);
    std::fs::write(&out, serde_json::to_vec_pretty(&bundle).expect("bundle"))
        .unwrap_or_else(|e| {
            eprintln!("trackward export: write {out}: {e}");
            std::process::exit(1);
        });
    println!("wrote {out} ({records} records, self-verified)");
}

/// The pre-dive check: is capture working *now*, and is anything
/// backing up? Reads only local files — safe to run alongside serve.
fn status() {
    let dir = std::path::PathBuf::from(data_dir());
    let spool = default_spool_dir();
    println!("data dir:  {}", dir.display());
    println!("spool dir: {}", spool.display());

    match trackward::recorder::free_mb(if dir.exists() { &dir } else { std::path::Path::new(".") }) {
        Ok(mb) => {
            let min: u64 = std::env::var("TRACKWARD_MIN_FREE_MB")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(500);
            let note = if mb < min { "  ** BELOW THRESHOLD: artifacts are being shed **" } else { "" };
            println!("disk free: {mb} MiB (shed threshold {min} MiB){note}");
        }
        Err(e) => println!("disk free: unknown ({e})"),
    }

    // Latest chain state: newest day file's record count, verify, key.
    let mut newest: Option<(std::path::PathBuf, String)> = None;
    if let Ok(reports) = trackward::verify::verify_dir(&dir, &[]) {
        if let Some(last) = reports.last() {
            newest = Some((
                last.path.clone(),
                format!(
                    "{} records, key_id {}…{}",
                    last.records,
                    last.key_id.as_deref().map(|k| &k[..12.min(k.len())]).unwrap_or("?"),
                    last.error
                        .as_deref()
                        .map(|e| format!("  ** VERIFY FAIL: {e} **"))
                        .unwrap_or_default(),
                ),
            ));
        }
    }
    match newest {
        Some((path, summary)) => {
            let age = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| m.elapsed().ok())
                .map(|d| format!("{}s ago", d.as_secs()))
                .unwrap_or_else(|| "unknown".into());
            println!("last record: {age} — {} ({summary})", path.display());
        }
        None => println!("last record: none — no trail yet"),
    }

    // Capture liveness + drain backlog, per spool.
    let harvester = Harvester::new(&spool, &dir);
    match harvester.status() {
        Ok(spools) if spools.is_empty() => {
            println!("spools:    none — no capture layer has written yet")
        }
        Ok(spools) => {
            for s in spools {
                let idle = s
                    .idle_secs
                    .map(|v| format!("idle {v}s"))
                    .unwrap_or_else(|| "idle unknown".into());
                let backlog = if s.undrained_bytes > 0 {
                    format!("{} bytes undrained", s.undrained_bytes)
                } else {
                    "drained".into()
                };
                println!("spool:     {} — {idle}, {backlog}", s.file);
            }
        }
        Err(e) => println!("spools:    unreadable ({e})"),
    }

    let ship = if env_nonempty("TRACKWARD_SHIP_S3_BUCKET").is_some() {
        "s3 configured"
    } else if env_nonempty("TRACKWARD_SHIP_DIR").is_some() {
        "dir configured"
    } else {
        "NOT CONFIGURED — no off-host custody"
    };
    println!("shipping:  {ship}");
    let signing = if env_nonempty("TRACKWARD_SIGNING_KEY_HEX").is_some()
        || env_nonempty("TRACKWARD_SIGNING_KEY_FILE").is_some()
    {
        "pinned key configured"
    } else {
        "EPHEMERAL DEV KEY — trails will not verify against a pinned key"
    };
    println!("signing:   {signing}");
}

fn harvest() {
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let signing = SigningService::from_env();
        let recorder = Recorder::new(data_dir(), signing);
        let mut harvester = Harvester::new(default_spool_dir(), data_dir());
        match harvester.harvest_once(&recorder).await {
            Ok(n) => println!("harvested {n} record(s) from {}", default_spool_dir().display()),
            Err(e) => {
                eprintln!("trackward harvest: {e}");
                std::process::exit(1);
            }
        }
    });
}

fn verify(args: &[String]) {
    let mut path = None;
    let mut key_ids: Vec<String> = Vec::new();
    let mut anchors = None;
    let mut max_gap: Option<i64> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--key-id" => key_ids.extend(it.next().cloned()),
            "--anchors" => anchors = it.next().cloned(),
            "--max-gap" => max_gap = it.next().and_then(|v| v.parse().ok()),
            _ => path = Some(a.clone()),
        }
    }
    let path = path.unwrap_or_else(data_dir);
    let target = std::path::Path::new(&path);

    let reports = if target.is_file() {
        if anchors.is_some() {
            eprintln!("--anchors needs a data dir, not a single file\n{USAGE}");
            std::process::exit(2);
        }
        verify_file(target, &key_ids).map(|r| vec![r])
    } else {
        verify_dir_with_anchors(
            target,
            &key_ids,
            anchors.as_deref().map(std::path::Path::new),
        )
    };
    let reports = match reports {
        Ok(r) => r,
        Err(e) => {
            eprintln!("trackward verify: {path}: {e}");
            std::process::exit(2);
        }
    };
    if reports.is_empty() {
        println!("no day files under {path}");
        return;
    }
    let mut failed = false;
    for r in &reports {
        let key = r.key_id.as_deref().map(|k| &k[..12.min(k.len())]).unwrap_or("?");
        match &r.error {
            None => println!(
                "ok    {} ({} records, key_id {key}…)",
                r.path.display(),
                r.records
            ),
            Some(msg) => {
                failed = true;
                println!("FAIL  {} ({} records verified, then) {msg}", r.path.display(), r.records);
            }
        }
    }
    if let Some(secs) = max_gap {
        match trackward::verify::scan_gaps(target, secs) {
            Ok(findings) if findings.is_empty() => println!("no gaps over {secs}s"),
            Ok(findings) => {
                failed = true;
                for f in &findings {
                    println!("GAP   {f}");
                }
            }
            Err(e) => {
                eprintln!("trackward verify: gap scan: {e}");
                std::process::exit(2);
            }
        }
    }
    if failed {
        std::process::exit(1);
    }
}

fn serve() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();

    let signing = SigningService::from_env();
    let production = std::env::var("TRACKWARD_ENV").as_deref() == Ok("production");
    if production {
        tracing::info!(key_id = %signing.key_id, "signing key loaded — pin this in verifiers");
    } else {
        tracing::warn!(
            key_id = %signing.key_id,
            "ephemeral dev signing key — manifests from past runs will NOT verify \
             against it; set TRACKWARD_ENV=production and TRACKWARD_SIGNING_KEY_HEX \
             (or _FILE) for anything you plan to audit later"
        );
    }

    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let dir = data_dir();
        let recorder = Arc::new(Recorder::new(&dir, signing));
        let state = AppState {
            recorder: recorder.clone(),
            auth_token: env_nonempty("TRACKWARD_AUTH_TOKEN"),
        };

        // Heartbeats make recorder silence visible in the trail itself:
        // an auditor asking "how do you know nothing is missing?" gets
        // "gaps longer than the cadence are visible in the data".
        let heartbeat_secs: u64 = std::env::var("TRACKWARD_HEARTBEAT_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(600);
        if heartbeat_secs > 0 {
            let rec = recorder.clone();
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(heartbeat_secs));
                loop {
                    tick.tick().await;
                    if let Err(e) = rec
                        .append(None, "trackward", "heartbeat", serde_json::json!({}))
                        .await
                    {
                        tracing::error!(error = %e, "heartbeat append failed");
                    }
                }
            });
            tracing::info!(interval_secs = heartbeat_secs, "heartbeat loop spawned");
        }

        // Harvest loop: drain capture-layer spools into the chain. This
        // is the primary ingress; HTTP remains for remote producers.
        {
            let rec = recorder.clone();
            let interval_ms: u64 = std::env::var("TRACKWARD_HARVEST_INTERVAL_MS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(1000);
            let spool = default_spool_dir();
            let mut harvester = Harvester::new(&spool, &dir);
            tokio::spawn(async move {
                let mut tick =
                    tokio::time::interval(Duration::from_millis(interval_ms.max(100)));
                loop {
                    tick.tick().await;
                    match harvester.harvest_once(&rec).await {
                        Ok(n) if n > 0 => tracing::debug!(harvested = n, "spool drained"),
                        Ok(_) => {}
                        Err(e) => tracing::error!(error = %e, "harvest failed — will retry"),
                    }
                }
            });
            tracing::info!(spool = %spool.display(), "harvest loop spawned");
        }

        // Off-host custody: ship changed files to the sink on a cadence.
        if let Some(sink) = sink_from_env().await {
            let ship_secs: u64 = std::env::var("TRACKWARD_SHIP_INTERVAL_SECS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(300);
            let shipper = Shipper::new(&dir, sink);
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(ship_secs.max(1)));
                loop {
                    tick.tick().await;
                    match shipper.ship_once().await {
                        Ok(s) if s.uploaded > 0 => {
                            tracing::info!(uploaded = s.uploaded, "shipped to sink")
                        }
                        Ok(_) => {}
                        Err(e) => tracing::error!(error = %e, "ship failed — will retry"),
                    }
                }
            });
            tracing::info!(interval_secs = ship_secs, "ship loop spawned");
        } else {
            tracing::warn!(
                "no ship sink configured — the trail has no off-host copy; \
                 set TRACKWARD_SHIP_S3_BUCKET or TRACKWARD_SHIP_DIR for audit-grade custody"
            );
        }

        let addr = std::env::var("TRACKWARD_LISTEN_ADDR").unwrap_or_else(|_| "0.0.0.0:3000".into());
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .expect("failed to bind TRACKWARD_LISTEN_ADDR");
        tracing::info!(addr = %addr, data_dir = %dir, "trackward recording");
        axum::serve(listener, build_router(state))
            .await
            .expect("server error");
    });
}
