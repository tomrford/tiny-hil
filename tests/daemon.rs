//! End-to-end checks for the hidden `__daemon` stdin handoff.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tiny_hil::config::Settings;
use tiny_hil::daemon::{DAEMON_COMMAND, RUNTIME_DIR_VAR};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tiny-hil-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn daemon_reads_large_settings_from_stdin() {
    let dir = temp_dir("stdin-large");
    // Build a Settings payload larger than Windows' 32 KB argv limit.
    let mut defaults = Map::new();
    for i in 0..1500 {
        defaults.insert(format!("g_signal_{i:04}_with_a_long_path"), json!(i));
    }
    let settings = Settings {
        file: None,
        dslite: None,
        program: dir.join("missing.out"),
        ccxml: dir.join("missing.ccxml"),
        core: None,
        run_to: "main".to_owned(),
        boot_timeout: Duration::from_secs(5),
        idle_timeout: Duration::from_secs(60),
        defaults,
        sim: None,
    };
    let payload = serde_json::to_vec(&settings).unwrap();
    assert!(payload.len() > 40_000, "payload len = {}", payload.len());

    let mut child = Command::new(env!("CARGO_BIN_EXE_tiny-hil"))
        .arg(DAEMON_COMMAND)
        .env(RUNTIME_DIR_VAR, &dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&payload).unwrap();
    let output = child.wait_with_output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    // Settings parsed cleanly from stdin; startup then failed at check_files
    // (no DSLite) and printed the structured config error on stdout.
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["error"]["kind"], "config");
}

#[test]
fn daemon_rejects_unreadable_stdin_settings() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tiny-hil"))
        .arg(DAEMON_COMMAND)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"{not json").unwrap();
    let output = child.wait_with_output().unwrap();

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unreadable settings"), "{stderr}");
}
