use std::os::unix::fs::PermissionsExt;

use tempfile::TempDir;
use trackward::control::{Agent, InstallLayout, LaunchSpec};

#[test]
fn init_is_private_stable_and_materializes_every_integration() {
    let tmp = TempDir::new().unwrap();
    let layout = InstallLayout::under(tmp.path());
    layout.initialize().unwrap();
    let first_key = std::fs::read(&layout.signing_key).unwrap();
    layout.initialize().unwrap();

    assert_eq!(first_key, std::fs::read(&layout.signing_key).unwrap());
    assert_eq!(first_key.len(), 65, "64 hex characters plus newline");
    assert_eq!(
        std::fs::metadata(&layout.root)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&layout.signing_key)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    for rel in [
        "integrations/codex/trackward-codex-notify.sh",
        "integrations/claude-code/settings.json",
        "integrations/claude-code/hooks/trackward-pre-tool.sh",
        "integrations/pi/trackward-pi.ts",
        "integrations/omp/trackward-omp.ts",
    ] {
        assert!(layout.root.join(rel).is_file(), "missing {rel}");
    }
    let settings =
        std::fs::read_to_string(layout.root.join("integrations/claude-code/settings.json"))
            .unwrap();
    assert!(!settings.contains("/PATH/TO/trackward"));
    assert!(settings.contains(&layout.root.join("integrations").display().to_string()));
}

#[test]
fn launch_specs_inject_each_agent_without_consuming_its_arguments() {
    let tmp = TempDir::new().unwrap();
    let layout = InstallLayout::under(tmp.path());
    layout.initialize().unwrap();
    let forwarded = vec!["--resume".to_string(), "abc".to_string()];

    let claude = LaunchSpec::for_agent(Agent::Claude, &layout, &forwarded);
    assert_eq!(claude.program, "claude");
    assert_eq!(&claude.args[claude.args.len() - 2..], forwarded);
    assert!(claude.args.iter().any(|a| a == "--settings"));

    let codex = LaunchSpec::for_agent(Agent::Codex, &layout, &forwarded);
    assert_eq!(codex.program, "codex");
    assert!(codex.args.iter().any(|a| a.contains("notify=")));
    assert_eq!(&codex.args[codex.args.len() - 2..], forwarded);

    for agent in [Agent::Pi, Agent::Omp] {
        let spec = LaunchSpec::for_agent(agent, &layout, &forwarded);
        assert!(spec.args.iter().any(|a| a == "--extension"));
        assert_eq!(&spec.args[spec.args.len() - 2..], forwarded);
    }
}

#[test]
fn service_unit_uses_stable_production_paths() {
    let tmp = TempDir::new().unwrap();
    let layout = InstallLayout::under(tmp.path());
    let unit = layout.service_unit(std::path::Path::new("/opt/bin/trackward"));
    assert!(unit.contains("ExecStart=/opt/bin/trackward serve"));
    assert!(unit.contains("TRACKWARD_ENV=production"));
    assert!(unit.contains("TRACKWARD_LISTEN_ADDR=127.0.0.1:3000"));
    assert!(unit.contains(&format!("TRACKWARD_DATA_DIR={}", layout.data.display())));
    assert!(unit.contains(&format!("TRACKWARD_SPOOL_DIR={}", layout.spool.display())));
    assert!(unit.contains(&format!(
        "TRACKWARD_SIGNING_KEY_FILE={}",
        layout.signing_key.display()
    )));
}

#[test]
fn run_command_supervises_recorder_and_forwards_agent_arguments() {
    let tmp = TempDir::new().unwrap();
    let bin_dir = tmp.path().join("bin");
    let captures = tmp.path().join("captures");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&captures).unwrap();
    let fake = b"#!/bin/sh\nprintf '%s\\n' \"$TRACKWARD_ENV|$TRACKWARD_DATA_DIR|$TRACKWARD_SPOOL_DIR\" \"$@\" > \"$CAPTURE_DIR/$(basename \"$0\")\"\n";
    for agent in ["claude", "codex", "pi", "omp"] {
        let path = bin_dir.join(agent);
        std::fs::write(&path, fake).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    for agent in ["claude", "codex", "pi", "omp"] {
        let status = std::process::Command::new(env!("CARGO_BIN_EXE_trackward"))
            .args(["run", agent, "--", "--resume", "session-1"])
            .env("TRACKWARD_HOME", tmp.path().join("home"))
            .env("CAPTURE_DIR", &captures)
            .env("PATH", &path)
            .status()
            .unwrap();
        assert!(status.success(), "{agent} launcher failed");
        let captured = std::fs::read_to_string(captures.join(agent)).unwrap();
        assert!(captured.starts_with("production|"));
        assert!(captured.contains("--resume\nsession-1\n"));
    }

    let records = std::fs::read_dir(tmp.path().join("home/data"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().unwrap().is_dir())
        .flat_map(|month| std::fs::read_dir(month.path()).unwrap())
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
        .flat_map(|entry| {
            std::fs::read_to_string(entry.path())
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .map(|line| serde_json::from_str::<serde_json::Value>(&line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        records
            .iter()
            .filter(|r| r["kind"] == "recorder_started")
            .count(),
        4
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r["kind"] == "recorder_initialized")
            .count(),
        1
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r["kind"] == "recorder_stopping")
            .count(),
        4
    );
    assert!(
        records.iter().all(|r| r["kind"] != "recorder_stopped"),
        "a process cannot attest to an event after it has stopped"
    );
}

#[test]
fn on_and_off_manage_only_the_user_service() {
    let tmp = TempDir::new().unwrap();
    let bin_dir = tmp.path().join("bin");
    let calls = tmp.path().join("systemctl-calls");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let systemctl = bin_dir.join("systemctl");
    std::fs::write(
        &systemctl,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n\
             case \"$*\" in\n\
             *'enable --now'*) TRACKWARD_ENV=production TRACKWARD_DATA_DIR=\"$TRACKWARD_HOME/data\" \\\n+               TRACKWARD_SPOOL_DIR=\"$TRACKWARD_HOME/spool\" TRACKWARD_SIGNING_KEY_FILE=\"$TRACKWARD_HOME/signing-key.hex\" \\\n+               TRACKWARD_LISTEN_ADDR=127.0.0.1:0 TRACKWARD_HEARTBEAT_SECS=0 \\\n+               \"$TRACKWARD_TEST_BIN\" serve >/dev/null 2>&1 & echo $! > \"$TRACKWARD_HOME/service.pid\";;\n\
             *'disable --now'*) kill \"$(cat \"$TRACKWARD_HOME/service.pid\")\";;\n\
             esac\n",
            calls.display()
        )
        .replace("\n+", "\n"),
    )
    .unwrap();
    std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let home = tmp.path().join("home");
    let config = tmp.path().join("config");

    for action in ["on", "off"] {
        let status = std::process::Command::new(env!("CARGO_BIN_EXE_trackward"))
            .arg(action)
            .env("TRACKWARD_HOME", &home)
            .env("XDG_CONFIG_HOME", &config)
            .env("PATH", &path)
            .env("TRACKWARD_TEST_BIN", env!("CARGO_BIN_EXE_trackward"))
            .status()
            .unwrap();
        assert!(status.success(), "trackward {action} failed");
    }
    let unit = std::fs::read_to_string(config.join("systemd/user/trackward.service")).unwrap();
    assert!(unit.contains("TRACKWARD_ENV=production"));
    let calls = std::fs::read_to_string(calls).unwrap();
    assert!(calls.contains("--user daemon-reload"));
    assert!(calls.contains("--user enable --now trackward.service"));
    assert!(calls.contains("--user disable --now trackward.service"));

    let records = std::fs::read_dir(home.join("data"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().unwrap().is_dir())
        .flat_map(|month| std::fs::read_dir(month.path()).unwrap())
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "jsonl"))
        .flat_map(|entry| {
            std::fs::read_to_string(entry.path())
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .map(|line| serde_json::from_str::<serde_json::Value>(&line).unwrap())
        .collect::<Vec<_>>();
    let kinds = records
        .iter()
        .map(|r| r["kind"].as_str().unwrap())
        .collect::<Vec<_>>();
    for expected in [
        "recorder_initialized",
        "recorder_enable_requested",
        "recorder_started",
        "recorder_enabled",
        "recorder_disable_requested",
        "recorder_stopping",
        "recorder_disabled",
    ] {
        assert!(kinds.contains(&expected), "missing {expected}: {kinds:?}");
    }
}
