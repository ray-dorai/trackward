//! Local control plane: stable installation layout and agent launch adapters.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use uuid::Uuid;

use crate::recorder::Recorder;
use crate::signing::SigningService;
use crate::verify::verify_dir;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Agent {
    Claude,
    Codex,
    Pi,
    Omp,
}

impl Agent {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "claude" | "claude-code" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "pi" => Some(Self::Pi),
            "omp" => Some(Self::Omp),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
            Self::Omp => "omp",
        }
    }
}

#[derive(Clone, Debug)]
pub struct InstallLayout {
    pub root: PathBuf,
    pub data: PathBuf,
    pub spool: PathBuf,
    pub state: PathBuf,
    pub integrations: PathBuf,
    pub signing_key: PathBuf,
}

impl InstallLayout {
    pub fn under(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            data: root.join("data"),
            spool: root.join("spool"),
            state: root.join("state"),
            integrations: root.join("integrations"),
            signing_key: root.join("signing-key.hex"),
            root,
        }
    }

    pub fn from_env() -> Self {
        let root = std::env::var_os("TRACKWARD_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| ".".into()))
                    .join(".trackward")
            });
        Self::under(root)
    }

    pub fn initialize(&self) -> std::io::Result<()> {
        for dir in [
            &self.root,
            &self.data,
            &self.spool,
            &self.state,
            &self.integrations,
        ] {
            private_dir(dir)?;
        }
        if !self.signing_key.exists() {
            let seed: [u8; 32] = rand::random();
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&self.signing_key)?;
            writeln!(file, "{}", hex::encode(seed))?;
            file.sync_all()?;
        }
        fs::set_permissions(&self.signing_key, fs::Permissions::from_mode(0o600))?;
        self.materialize_integrations()
    }

    fn materialize_integrations(&self) -> std::io::Result<()> {
        const ASSETS: &[(&str, &[u8], bool)] = &[
            (
                "codex/trackward-codex-notify.sh",
                include_bytes!("../examples/codex/trackward-codex-notify.sh"),
                true,
            ),
            (
                "pi/trackward-pi.ts",
                include_bytes!("../examples/pi/trackward-pi.ts"),
                false,
            ),
            (
                "omp/trackward-omp.ts",
                include_bytes!("../examples/omp/trackward-omp.ts"),
                false,
            ),
            (
                "claude-code/hooks/trackward-lib.sh",
                include_bytes!("../examples/claude-code/hooks/trackward-lib.sh"),
                false,
            ),
            (
                "claude-code/hooks/trackward-session-start.sh",
                include_bytes!("../examples/claude-code/hooks/trackward-session-start.sh"),
                true,
            ),
            (
                "claude-code/hooks/trackward-user-prompt.sh",
                include_bytes!("../examples/claude-code/hooks/trackward-user-prompt.sh"),
                true,
            ),
            (
                "claude-code/hooks/trackward-pre-tool.sh",
                include_bytes!("../examples/claude-code/hooks/trackward-pre-tool.sh"),
                true,
            ),
            (
                "claude-code/hooks/trackward-post-tool.sh",
                include_bytes!("../examples/claude-code/hooks/trackward-post-tool.sh"),
                true,
            ),
            (
                "claude-code/hooks/trackward-post-tool-failure.sh",
                include_bytes!("../examples/claude-code/hooks/trackward-post-tool-failure.sh"),
                true,
            ),
            (
                "claude-code/hooks/trackward-stop.sh",
                include_bytes!("../examples/claude-code/hooks/trackward-stop.sh"),
                true,
            ),
            (
                "claude-code/hooks/trackward-snapshot.sh",
                include_bytes!("../examples/claude-code/hooks/trackward-snapshot.sh"),
                true,
            ),
            (
                "claude-code/hooks/trackward-session-end.sh",
                include_bytes!("../examples/claude-code/hooks/trackward-session-end.sh"),
                true,
            ),
        ];
        for (relative, bytes, executable) in ASSETS {
            let path = self.integrations.join(relative);
            private_dir(path.parent().expect("asset parent"))?;
            fs::write(&path, bytes)?;
            fs::set_permissions(
                &path,
                fs::Permissions::from_mode(if *executable { 0o700 } else { 0o600 }),
            )?;
        }

        let template = include_str!("../examples/claude-code/settings.json");
        let settings = template.replace(
            "/PATH/TO/trackward/examples",
            &self.integrations.to_string_lossy(),
        );
        let settings_path = self.integrations.join("claude-code/settings.json");
        fs::write(&settings_path, settings)?;
        fs::set_permissions(&settings_path, fs::Permissions::from_mode(0o600))
    }

    pub fn service_unit(&self, executable: &Path) -> String {
        format!(
            "[Unit]\nDescription=Trackward audit trail recorder\nAfter=network.target\n\n\
             [Service]\nType=simple\nExecStart={} serve\nRestart=on-failure\nRestartSec=2\nUMask=0077\n\
             Environment=TRACKWARD_ENV=production\nEnvironment=TRACKWARD_DATA_DIR={}\n\
             Environment=TRACKWARD_SPOOL_DIR={}\nEnvironment=TRACKWARD_SIGNING_KEY_FILE={}\n\
             Environment=TRACKWARD_LISTEN_ADDR=127.0.0.1:3000\n\n\
             [Install]\nWantedBy=default.target\n",
            executable.display(),
            self.data.display(),
            self.spool.display(),
            self.signing_key.display(),
        )
    }
}

/// Durably place a control-plane observation into the same local spool used by
/// capture adapters. Each request gets its own file, avoiding inter-process
/// append races. The caller can then wait for its ID to enter the signed chain.
pub fn enqueue_control_event(
    layout: &InstallLayout,
    kind: &str,
    mut body: Value,
) -> std::io::Result<String> {
    private_dir(&layout.spool)?;
    let request_id = Uuid::now_v7().to_string();
    body.as_object_mut()
        .ok_or_else(|| std::io::Error::other("control event body must be an object"))?
        .insert("request_id".into(), json!(request_id));
    let line = json!({
        "actor": "trackward-control",
        "kind": kind,
        "body": body,
    });
    let path = layout.spool.join(format!("control-{request_id}.jsonl"));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    writeln!(file, "{line}")?;
    file.sync_all()?;
    fs::File::open(&layout.spool)?.sync_all()?;
    Ok(request_id)
}

/// Append a control event and do not return until its signed manifest covers it.
/// If no service owns the chain, a short-lived recorder performs the append.
pub async fn audit_control_event(
    layout: &InstallLayout,
    kind: &str,
    body: Value,
) -> std::io::Result<String> {
    let request_id = Uuid::now_v7().to_string();
    let mut body = body;
    body.as_object_mut()
        .ok_or_else(|| std::io::Error::other("control event body must be an object"))?
        .insert("request_id".into(), json!(request_id));
    if !recorder_running(&layout.data)? {
        let key = fs::read_to_string(&layout.signing_key)?;
        let signing =
            SigningService::load("production", Some(key.trim())).map_err(std::io::Error::other)?;
        let result = Recorder::new(&layout.data, signing)
            .append(None, "trackward-control", kind, body.clone())
            .await;
        match result {
            Ok(_) => return Ok(request_id),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // The service won the lock between our probe and append.
            }
            Err(e) => return Err(e),
        }
    }

    // Reuse the preselected ID when another writer owns the chain.
    let mut body_without_id = body;
    body_without_id
        .as_object_mut()
        .unwrap()
        .remove("request_id");
    let queued_id = enqueue_control_event(layout, kind, body_without_id)?;
    wait_until_signed(&layout.data, &queued_id, Duration::from_secs(10))?;
    Ok(queued_id)
}

pub fn wait_until_signed(
    data_dir: &Path,
    request_id: &str,
    timeout: Duration,
) -> std::io::Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        for month in fs::read_dir(data_dir)? {
            let month = month?;
            if !month.file_type()?.is_dir() {
                continue;
            }
            for entry in fs::read_dir(month.path())? {
                let entry = entry?;
                if entry.path().extension().is_none_or(|ext| ext != "jsonl") {
                    continue;
                }
                let contains_request = fs::read_to_string(entry.path())?.lines().any(|line| {
                    serde_json::from_str::<Value>(line)
                        .ok()
                        .and_then(|v| {
                            v.pointer("/body/request_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        })
                        .as_deref()
                        == Some(request_id)
                });
                if contains_request {
                    // Seeing the JSONL line is insufficient: there is a crash
                    // window before its manifest is rewritten. Acknowledgement
                    // means the complete trail, including signatures, verifies.
                    if verify_dir(data_dir, &[])
                        .is_ok_and(|reports| reports.iter().all(|report| report.error.is_none()))
                    {
                        return Ok(());
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("control event {request_id} was not acknowledged in the signed trail"),
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn private_dir(path: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

/// True while another recorder owns this data directory's writer lock.
pub fn recorder_running(data_dir: &Path) -> std::io::Result<bool> {
    if !data_dir.exists() {
        return Ok(false);
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(data_dir.join(".lock"))?;
    let rc = unsafe {
        libc::flock(
            std::os::fd::AsRawFd::as_raw_fd(&file),
            libc::LOCK_EX | libc::LOCK_NB,
        )
    };
    if rc == 0 {
        unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_UN) };
        Ok(false)
    } else {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Ok(true)
        } else {
            Err(error)
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct LaunchSpec {
    pub program: String,
    pub args: Vec<String>,
}

impl LaunchSpec {
    pub fn for_agent(agent: Agent, layout: &InstallLayout, forwarded: &[String]) -> Self {
        let mut args = match agent {
            Agent::Claude => vec![
                "--settings".into(),
                layout
                    .integrations
                    .join("claude-code/settings.json")
                    .to_string_lossy()
                    .into_owned(),
            ],
            Agent::Codex => {
                let hook = layout.integrations.join("codex/trackward-codex-notify.sh");
                let value = serde_json::to_string(&vec!["bash", &hook.to_string_lossy()])
                    .expect("notify config");
                vec!["-c".into(), format!("notify={value}")]
            }
            Agent::Pi => vec![
                "--extension".into(),
                layout
                    .integrations
                    .join("pi/trackward-pi.ts")
                    .to_string_lossy()
                    .into_owned(),
            ],
            Agent::Omp => vec![
                "--extension".into(),
                layout
                    .integrations
                    .join("omp/trackward-omp.ts")
                    .to_string_lossy()
                    .into_owned(),
            ],
        };
        args.extend_from_slice(forwarded);
        Self {
            program: agent.name().into(),
            args,
        }
    }
}
