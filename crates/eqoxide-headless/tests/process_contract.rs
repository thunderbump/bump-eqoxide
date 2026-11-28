use serde_json::{json, Value};
use std::{
    fs::OpenOptions,
    io::{BufRead, BufReader, Write},
    net::{TcpStream, UdpSocket},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

fn profile(dir: &Path, login_port: u16, ready_timeout_ms: Option<u64>) -> PathBuf {
    let mut config = json!({
        "login": {
            "login_host": "127.0.0.1",
            "login_port": login_port,
            "world_port": 1,
            "username": "fixture",
            "password": "unused",
            "character_name": "Fixture"
        },
        "expected_world": {"name": "Fixture", "host": "127.0.0.1"},
        "api_port": 0,
        "control_token": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "maps_dir": dir,
    });
    if let Some(ms) = ready_timeout_ms {
        config["ready_timeout_ms"] = json!(ms);
    }
    let path = dir.join("profile.json");
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path).unwrap();
    writeln!(file, "{config}").unwrap();
    path
}

fn binary(profile: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_eqoxide-headless"));
    command.args(["--profile"]).arg(profile).env("RUST_LOG", "off");
    command
}

fn assert_exit(output: &Output, code: i32, status: &str, has_bind_line: bool) -> Value {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(output.stderr.is_empty(), "RUST_LOG=off: {output:?}");
    let stdout = std::str::from_utf8(&output.stdout).unwrap();
    let mut lines = stdout.lines();
    if has_bind_line {
        let port: u16 = lines.next().unwrap().strip_prefix("API_PORT=").unwrap().parse().unwrap();
        assert_ne!(port, 0);
    }
    let exit: Value = serde_json::from_str(lines.next().unwrap().strip_prefix("EQOXIDE_EXIT ").unwrap()).unwrap();
    assert_eq!(exit["status"], status);
    assert_eq!(exit.as_object().unwrap().len(), 5);
    assert!(lines.next().is_none(), "{stdout:?}");
    exit
}

#[test]
fn closed_loopback_login_exits_four() {
    let closed = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let dir = tempfile::tempdir().unwrap();
    let profile = profile(dir.path(), port, None);
    let output = binary(&profile).output().unwrap();
    assert_exit(&output, 4, "login_failed", true);
}

#[test]
fn silent_loopback_login_exits_at_the_readiness_deadline() {
    // An open UDP socket with no replies keeps login pending without running a server.
    let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let profile = profile(dir.path(), silent.local_addr().unwrap().port(), Some(80));
    let output = binary(&profile).output().unwrap();
    let exit = assert_exit(&output, 7, "never_ready", true);
    assert!(exit["clock_ms"].as_u64().unwrap() >= 80);
}

#[test]
fn printed_ephemeral_port_is_listening_and_sighup_exits_before_ready() {
    let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let profile = profile(dir.path(), silent.local_addr().unwrap().port(), Some(5_000));
    let mut child = binary(&profile).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let port: u16 = line.trim_end().strip_prefix("API_PORT=").unwrap().parse().unwrap();
    assert_ne!(port, 0);
    TcpStream::connect(("127.0.0.1", port)).unwrap();
    assert!(Command::new("sh").args(["-c", "kill -s HUP \"$1\"", "sh"]).arg(child.id().to_string()).status().unwrap().success());
    let output = child.wait_with_output().unwrap();
    stdout.read_line(&mut line).unwrap();
    assert_eq!(stdout.read_line(&mut line).unwrap(), 0);
    let output = Output { stdout: line.into_bytes(), ..output };
    let exit = assert_exit(&output, 0, "signal_logout", true);
    assert_eq!(exit["observed"], "before_ready");
}


#[test]
fn zero_readiness_timeout_is_a_profile_error() {
    let dir = tempfile::tempdir().unwrap();
    let profile = profile(dir.path(), 1, Some(0));
    assert_exit(&binary(&profile).output().unwrap(), 2, "profile_error", false);
}


#[test]
fn runtime_construction_panic_exits_one_with_one_exit_record() {
    let dir = tempfile::tempdir().unwrap();
    let profile = profile(dir.path(), 1, None);
    let mut output = binary(&profile).env("TOKIO_WORKER_THREADS", "0").output().unwrap();
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    assert!(stderr.contains("TOKIO_WORKER_THREADS"), "{output:?}");
    output.stderr.clear(); // The panic hook reports the cause on stderr.
    assert_exit(&output, 1, "internal_error", false);
}
