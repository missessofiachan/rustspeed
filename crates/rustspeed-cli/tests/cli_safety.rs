use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "rustspeed_{label}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&path).unwrap();
    path
}

#[test]
fn profile_command_does_not_replace_invalid_configuration() {
    let root = temp_dir("invalid_profile");
    let config_dir = root.join("rustspeed");
    fs::create_dir(&config_dir).unwrap();
    let config = config_dir.join("config.json");
    fs::write(&config, "{ invalid").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_rustspeed-cli"))
        .args(["profile", "reset"])
        .env("XDG_CONFIG_HOME", &root)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("invalid configuration"));
    assert_eq!(fs::read_to_string(&config).unwrap(), "{ invalid");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn incomplete_scan_launches_without_injecting() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let root = temp_dir("scan_error");
    let game = root.join("game");
    let blocked = game.join("blocked");
    fs::create_dir_all(&blocked).unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_rustspeed-launch"))
        .args(["--target", "env", "/usr/bin/env"])
        .current_dir(&game)
        .env_remove("LD_PRELOAD")
        .env("RUSTSPEED_PRELOAD_SO", root.join("missing.so"))
        .output()
        .unwrap();
    fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("anti-cheat scan incomplete"));
    assert!(!String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.starts_with("LD_PRELOAD=")));
    fs::remove_dir_all(&root).unwrap();
}
