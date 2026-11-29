//! A9 uses a fake launcher and a loopback stub. No game server or account is needed.
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::{Arc, Mutex},
};

use axum::{
    body::{to_bytes, Body},
    extract::State,
    http::{Method, Request, StatusCode},
    Json, Router,
};
use serde_json::{json, Value};

const USERNAME: &str = "fixture_private_username";
const PASSWORD: &str = "fixture_private_password";

const LAUNCHER: &str = r#"#!/bin/sh
set -eu
[ "$1" = --profile ]
cat "$2" >&2
exit_record() {
    printf 'EQOXIDE_EXIT {"status":"%s","reason":null,"command_id":null,"observed":null,"clock_ms":19}\n' "$1"
    exit "$2"
}
if [ -n "${FIXTURE_EXIT:-}" ]; then
    exit_record "$FIXTURE_EXIT" "$FIXTURE_CODE"
fi
PORT=${FIXTURE_PORT:-18765}
printf 'API_PORT=%s\n' "$PORT"
trap 'exit_record signal_logout 0' TERM
if [ "${FIXTURE_TIMEOUT:-}" != 1 ]; then
    printf 'EQOXIDE_READY {"api_port":%s,"session":"%s","zone_epoch":7}\n' "${FIXTURE_READY_PORT:-$PORT}" "${FIXTURE_SESSION:-start-session}"
fi
count=0
while [ "$count" -lt 400 ]; do
    sleep 0.025
    count=$((count + 1))
done
exit_record never_ready 7
"#;

struct Fixture {
    tmp: tempfile::TempDir,
    ctl: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let ctl = tmp.path().join("eqoxide-headless-ctl");
        let real = env!("CARGO_BIN_EXE_eqoxide-headless-ctl");
        fs::hard_link(real, &ctl)
            .or_else(|_| fs::copy(real, &ctl).map(|_| ()))
            .unwrap();
        let launcher = tmp.path().join("eqoxide-headless");
        fs::write(&launcher, LAUNCHER).unwrap();
        fs::set_permissions(launcher, fs::Permissions::from_mode(0o700)).unwrap();
        write_private(
            &tmp.path().join("account.json"),
            &json!({"username":USERNAME,"password":PASSWORD}),
        );
        Self { tmp, ctl }
    }

    fn dir(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name)
    }

    fn launch(&self, name: &str, extra: &[(&str, &str)]) -> Output {
        Command::new(&self.ctl)
            .args(["launch", "--account"])
            .arg(self.dir("account.json"))
            .args([
                "--login",
                "127.0.0.1:5999",
                "--world-port",
                "9000",
                "--world-name",
                "Fixture",
                "--world-host",
                "127.0.0.1",
                "--character",
                "Fixture",
                "--maps",
            ])
            .arg(self.tmp.path())
            .args(["--dir"])
            .arg(self.dir(name))
            .args(["--timeout-ms", "2000"])
            .envs(extra.iter().copied())
            .output()
            .unwrap()
    }

    fn invoke(&self, name: &str, verb: &str, args: &[&str]) -> Output {
        Command::new(&self.ctl)
            .arg(verb)
            .arg("--dir")
            .arg(self.dir(name))
            .args(args)
            .output()
            .unwrap()
    }

    async fn call(&self, name: &str, verb: &str, args: &[&str]) -> Output {
        tokio::process::Command::new(&self.ctl)
            .arg(verb)
            .arg("--dir")
            .arg(self.dir(name))
            .args(args)
            .output()
            .await
            .unwrap()
    }
}

fn output(result: &Output, code: i32) -> Value {
    assert_eq!(
        result.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&result.stdout)
    );
    serde_json::from_slice(&result.stdout).unwrap()
}

fn file(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn write_private(path: &Path, data: &Value) {
    fs::write(path, data.to_string()).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn token(dir: &Path) -> String {
    file(&dir.join("profile.json"))["control_token"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn no_secrets(result: &Output, token: &str) {
    for output in [&result.stdout, &result.stderr] {
        let text = std::str::from_utf8(output).unwrap();
        for secret in [PASSWORD, USERNAME, token] {
            assert!(!text.contains(secret), "a credential escaped the CLI");
        }
    }
}

#[test]
fn a9_launch_records_bound_port_and_stop_preserves_exit() {
    let fixture = Fixture::new();
    let launch = fixture.launch("run", &[]);
    let dir = fixture.dir("run");
    let stop = fixture.invoke("run", "stop", &[]);
    let success = output(&launch, 0);
    assert_eq!(
        success,
        json!({"dir":dir,"api_port":18765,"session":"start-session","zone_epoch":7})
    );
    assert_eq!(
        success["api_port"],
        file(&dir.join("ready.json"))["api_port"]
    );
    let profile = file(&dir.join("profile.json"));
    assert_eq!(profile["api_port"], 0);
    assert_eq!(profile["login"]["username"], USERNAME);
    assert_eq!(profile["login"]["password"], PASSWORD);
    assert_eq!(profile["login"]["login_port"], 5999);
    assert_eq!(profile["login"]["world_port"], 9000);
    assert_eq!(profile["expected_world"]["name"], "Fixture");
    assert_eq!(profile["login"]["character_name"], "Fixture");
    assert_eq!(profile["maps_dir"], json!(fixture.tmp.path()));
    let secret = token(&dir);
    assert_eq!(secret.len(), 64);
    no_secrets(&launch, &secret);
    no_secrets(&stop, &secret);
    let expected_exit = file(&dir.join("exit.json"));
    assert_eq!(expected_exit["status"], "signal_logout");
    assert_eq!(output(&stop, 0), expected_exit);
    let stop_again = fixture.invoke("run", "stop", &[]);
    assert_eq!(output(&stop_again, 0), expected_exit);
    assert!(String::from_utf8_lossy(&stop.stderr).contains("were retained"));
    assert!(String::from_utf8_lossy(&launch.stderr).contains("will be retained after exit"));
    assert!(output(&fixture.launch("run", &[]), 4)["error"].is_string());
}

#[test]
fn a9_permissions_are_private_even_with_a_permissive_umask() {
    let fixture = Fixture::new();
    let status = Command::new("sh")
        .args(["-c", "umask 000; exec \"$@\"", "ctl"])
        .arg(&fixture.ctl)
        .args(["launch", "--account"])
        .arg(fixture.dir("account.json"))
        .args([
            "--login",
            "127.0.0.1:5999",
            "--world-port",
            "9000",
            "--world-name",
            "Fixture",
            "--world-host",
            "127.0.0.1",
            "--character",
            "Fixture",
            "--maps",
        ])
        .arg(fixture.tmp.path())
        .arg("--dir")
        .arg(fixture.dir("run"))
        .output()
        .unwrap();
    let stop = fixture.invoke("run", "stop", &[]);
    output(&status, 0);
    let dir = fixture.dir("run");
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&dir.join("pending")), 0o700);
    // The stop command independently checks every private file before consuming it.
    for name in ["profile.json", "process.json", "ready.json", "exit.json"] {
        assert_eq!(mode(&dir.join(name)), 0o600, "{name}");
    }
    output(&stop, 0);
}

#[test]
fn a9_launch_default_directory_and_create_profile() {
    let fixture = Fixture::new();
    let create = json!({"race":1,"class":7,"gender":0,"deity":396,"start_zone":2,"str":80,
        "sta":80,"agi":105,"dex":85,"wis":75,"int":75,"cha":75});
    let launch = Command::new(&fixture.ctl)
        .env("TMPDIR", fixture.tmp.path())
        .args(["launch", "--account"])
        .arg(fixture.dir("account.json"))
        .args([
            "--login",
            "127.0.0.1:5999",
            "--world-port",
            "9000",
            "--world-name",
            "Fixture",
            "--world-host",
            "127.0.0.1",
            "--character",
            "Fixture",
            "--maps",
        ])
        .arg(fixture.tmp.path())
        .args(["--create", &create.to_string()])
        .output()
        .unwrap();
    let data = output(&launch, 0);
    let dir = PathBuf::from(data["dir"].as_str().unwrap());
    let stop = Command::new(&fixture.ctl)
        .args(["stop", "--dir"])
        .arg(&dir)
        .output()
        .unwrap();
    output(&stop, 0);
    assert_eq!(dir.parent(), Some(fixture.tmp.path()));
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        file(&dir.join("profile.json"))["login"]["character_create"],
        create
    );

    let account = fixture.dir("account.json");
    fs::set_permissions(&account, fs::Permissions::from_mode(0o644)).unwrap();
    let invalid = fixture.launch("rejected", &[]);
    output(&invalid, 2);
    no_secrets(&invalid, &token(&dir));
    assert!(!fixture.dir("rejected").exists());
}

#[test]
fn a9_launch_redacts_echoed_credentials() {
    let fixture = Fixture::new();
    let launch = fixture.launch("run", &[("FIXTURE_SESSION", PASSWORD)]);
    let stop = fixture.invoke("run", "stop", &[]);
    let secret = token(&fixture.dir("run"));
    no_secrets(&launch, &secret);
    no_secrets(&stop, &secret);
    assert_eq!(output(&launch, 0)["session"], "[redacted]");
    output(&stop, 0);
}

#[test]
fn a9_launch_preserves_an_account_name_inside_a_directory_path() {
    let fixture = Fixture::new();
    let launch = fixture.launch(USERNAME, &[]);
    let stop = fixture.invoke(USERNAME, "stop", &[]);
    assert_eq!(output(&launch, 0)["dir"], json!(fixture.dir(USERNAME)));
    output(&stop, 0);
}

#[test]
fn a9_client_exit_codes_and_records_survive_launch_and_stop() {
    let fixture = Fixture::new();
    let mut tokens = std::collections::HashSet::new();
    for (status, code) in [
        ("camped", 0),
        ("signal_logout", 0),
        ("internal_error", 1),
        ("network_panic", 1),
        ("profile_error", 2),
        ("usage_error", 2),
        ("bind_failed", 3),
        ("login_failed", 4),
        ("session_lost", 5),
        ("logout_incomplete", 6),
        ("signal_forced", 6),
        ("never_ready", 7),
    ] {
        let launch = fixture.launch(
            status,
            &[
                ("FIXTURE_EXIT", status),
                ("FIXTURE_CODE", &code.to_string()),
            ],
        );
        let dir = fixture.dir(status);
        let expected =
            json!({"status":status,"reason":null,"command_id":null,"observed":null,"clock_ms":19});
        assert_eq!(output(&launch, code), expected);
        assert_eq!(file(&dir.join("exit.json")), expected);
        let stop = fixture.invoke(status, "stop", &[]);
        assert_eq!(output(&stop, code), expected);
        let secret = token(&dir);
        no_secrets(&launch, &secret);
        no_secrets(&stop, &secret);
        assert!(tokens.insert(secret));
    }
}

#[test]
fn a9_ready_requires_the_bound_api_port() {
    let fixture = Fixture::new();
    let launch = fixture.launch("bad-port", &[("FIXTURE_READY_PORT", "12345")]);
    assert_eq!(
        output(&launch, 4)["error"],
        "supervisor exited without an A6 exit record"
    );
    assert!(!fixture.dir("bad-port").join("ready.json").exists());
}

#[test]
fn a9_stop_rejects_a_reused_pid() {
    let fixture = Fixture::new();
    output(&fixture.launch("run", &[]), 0);
    let path = fixture.dir("run").join("process.json");
    let identity = file(&path);
    let mut stale = identity.clone();
    stale["start_time"] = json!(identity["start_time"].as_u64().unwrap() + 1);
    write_private(&path, &stale);
    let rejected = fixture.invoke("run", "stop", &[]);
    let wrote_exit = fixture.dir("run").join("exit.json").exists();
    write_private(&path, &identity);
    let cleanup = fixture.invoke("run", "stop", &[]);
    assert!(!wrote_exit);
    output(&rejected, 3);
    assert_eq!(output(&cleanup, 0)["status"], "signal_logout");
}

#[test]
fn a9_launch_timeout_leaves_a_stoppable_private_run() {
    let fixture = Fixture::new();
    let result = fixture.launch("timeout", &[("FIXTURE_TIMEOUT", "1")]);
    let stopped = fixture.invoke("timeout", "stop", &[]);
    assert_eq!(
        output(&result, 4),
        json!({"error":"launch timed out","dir":fixture.dir("timeout")})
    );
    assert_eq!(output(&stopped, 0)["status"], "signal_logout");
}

#[derive(Default)]
struct Calls {
    puts: Vec<(String, Vec<u8>)>,
    other: Vec<(Method, String, Value)>,
    refuse_puts: bool,
    drops: usize,
}

#[derive(Clone)]
struct Stub {
    dir: PathBuf,
    calls: Arc<Mutex<Calls>>,
}

async fn stub(State(stub): State<Stub>, request: Request<Body>) -> (StatusCode, Json<Value>) {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, 65_536).await.unwrap().to_vec();
    let data: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let token = token(&stub.dir);
    assert_eq!(parts.headers["authorization"], format!("Bearer {token}"));
    let uri = parts.uri.to_string();
    if let Some(id) = parts.uri.path().strip_prefix("/v2/player/commands/") {
        assert_eq!(parts.method, Method::PUT);
        let pending = stub.dir.join("pending").join(format!("{id}.json"));
        let persisted = fs::read(&pending)
            .ok()
            .and_then(|v| serde_json::from_slice::<Value>(&v).ok());
        let (drop, refuse) = {
            let mut calls = stub.calls.lock().unwrap();
            calls.puts.push((id.to_owned(), bytes.clone()));
            (calls.puts.len() <= calls.drops, calls.refuse_puts)
        };
        assert_eq!(
            persisted.unwrap_or_default(),
            json!({"id":id,"body":std::str::from_utf8(&bytes).unwrap()})
        );
        assert_eq!(
            fs::metadata(pending).unwrap().permissions().mode() & 0o777,
            0o600
        );
        if drop {
            // Unwind the single HTTP connection after the request was read.
            panic!("stub simulates a lost PUT response");
        }
        return if refuse {
            (
                StatusCode::CONFLICT,
                Json(json!({"id":id,"status":"refused","detail":[&token,PASSWORD]})),
            )
        } else {
            (
                StatusCode::ACCEPTED,
                Json(json!({"id":id,"status":"accepted"})),
            )
        };
    }
    stub.calls
        .lock()
        .unwrap()
        .other
        .push((parts.method, uri, data));
    let body = match parts.uri.path() {
        "/v2/player/state" => {
            json!({"session":"fresh-session","zone_epoch":19,"echo":[&token,PASSWORD]})
        }
        "/v2/player/wait" => json!({"result":"impossible","detail":format!("{token} {PASSWORD}")}),
        "/v2/player/events" => json!({"events":[{"detail":format!("{token} {PASSWORD}")}]}),
        "/v2/player/packets" => json!({"packets":[{"detail":format!("{token} {PASSWORD}")}]}),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"fixture has no such route"})),
            )
        }
    };
    (StatusCode::OK, Json(body))
}

async fn api_fixture(drops: usize) -> (Fixture, Arc<Mutex<Calls>>) {
    let fixture = Fixture::new();
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let calls = Arc::new(Mutex::new(Calls {
        drops,
        ..Calls::default()
    }));
    let app = Router::new().fallback(stub).with_state(Stub {
        dir: fixture.dir("run"),
        calls: calls.clone(),
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    output(&fixture.launch("run", &[("FIXTURE_PORT", &port)]), 0);
    (fixture, calls)
}

#[tokio::test]
async fn a9_command_saves_before_send_and_reuses_identity_across_retry_and_resume() {
    let (fixture, calls) = api_fixture(4).await;
    let failed = fixture
        .call("run", "command", &["goto", r#"{"x":5,"y":9}"#])
        .await;
    let (id, first_body, attempts) = {
        let calls = calls.lock().unwrap();
        let Some((id, bytes)) = calls.puts.first() else {
            panic!("command did not reach stub")
        };
        (id.clone(), bytes.clone(), calls.puts.len())
    };
    let resumed = fixture.call("run", "command", &["--resume", &id]).await;
    let next = fixture.call("run", "command", &["stop"]).await;
    fixture.invoke("run", "stop", &[]);
    assert_eq!(output(&failed, 4)["error"], "control API transport failed");
    assert_eq!(attempts, 4);
    assert_eq!(output(&resumed, 0)["id"], id);
    let nonce = id.strip_prefix("fresh-session-").unwrap();
    assert!(nonce.len() == 16 && nonce.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_ne!(output(&next, 0)["id"], id);
    let calls = calls.lock().unwrap();
    assert_eq!(
        calls
            .other
            .iter()
            .filter(|(_, path, _)| path == "/v2/player/state")
            .count(),
        2
    );
    assert_eq!(calls.puts[..5], vec![(id, first_body.clone()); 5]);
    assert_eq!(
        serde_json::from_slice::<Value>(&first_body).unwrap(),
        json!({"session":"fresh-session","zone_epoch":19,"operation":{"kind":"goto","x":5,"y":9}})
    );
}

#[tokio::test]
async fn a9_reads_forward_query_and_wait_body_without_leaking_credentials() {
    let (fixture, calls) = api_fixture(0).await;
    let secret = token(&fixture.dir("run"));
    let replies = [
        fixture.call("run", "state", &[]).await,
        fixture
            .call(
                "run",
                "wait",
                &[r#"{"command":"x","terminal":true}"#, "--timeout-ms", "120"],
            )
            .await,
        fixture
            .call(
                "run",
                "events",
                &["--after", "start-session:6", "--wait", "0.25"],
            )
            .await,
        fixture
            .call(
                "run",
                "packets",
                &[
                    "--after",
                    "30",
                    "--limit",
                    "4",
                    "--opcode",
                    "OP A",
                    "--command",
                    "xyz",
                    "--raw",
                    "1",
                ],
            )
            .await,
    ];
    calls.lock().unwrap().refuse_puts = true;
    let refused = fixture.call("run", "command", &["stop"]).await;
    let bad = fixture
        .call("run", "command", &["--resume", "../bad"])
        .await;
    let stop = fixture.invoke("run", "stop", &[]);
    no_secrets(&stop, &secret);
    for reply in &replies {
        output(reply, 0);
        no_secrets(reply, &secret);
    }
    no_secrets(&refused, &secret);
    no_secrets(&bad, &secret);
    assert_eq!(output(&refused, 4)["status"], "refused");
    output(&bad, 2);
    let calls = calls.lock().unwrap();
    assert_eq!(calls.puts.len(), 1, "an HTTP refusal must not be retried");
    assert_eq!(
        calls.other[0],
        (Method::GET, "/v2/player/state".into(), Value::Null)
    );
    assert_eq!(
        calls.other[1],
        (
            Method::POST,
            "/v2/player/wait".into(),
            json!({"timeout_ms":120,"until":{"command":"x","terminal":true}})
        )
    );
    assert_eq!(
        calls.other[2].1,
        "/v2/player/events?after=start-session%3A6&wait=0.25"
    );
    assert_eq!(
        calls.other[3].1,
        "/v2/player/packets?after=30&command=xyz&limit=4&opcode=OP+A&raw=1"
    );
}
