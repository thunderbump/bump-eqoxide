//! A9 uses a fake launcher and a loopback stub. No game server or account is needed.
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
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
printf "fixture child log\n" >&2
exit_record() {
    reason=${FIXTURE_REASON:-null}
    printf 'EQOXIDE_EXIT {"status":"%s","reason":%s,"command_id":null,"observed":null,"clock_ms":19}\n' "$1" "$reason"
    exit "$2"
}
if [ -n "${FIXTURE_EXIT:-}" ]; then
    exit_record "$FIXTURE_EXIT" "$FIXTURE_CODE"
fi
PORT=${FIXTURE_PORT:-18765}
printf 'API_PORT=%s\n' "$PORT"
term() {
    if [ -n "${FIXTURE_TERM_DELAY:-}" ]; then
        sleep "$FIXTURE_TERM_DELAY"
        sleep "$FIXTURE_HOLD_PIPE" &
    fi
    exit_record signal_logout 0
}
trap term TERM
if [ "${FIXTURE_TIMEOUT:-}" != 1 ]; then
    printf 'EQOXIDE_READY {"api_port":%s,"session":"%s","zone_epoch":7}\n' "${FIXTURE_READY_PORT:-$PORT}" "${FIXTURE_SESSION:-start-session}"
fi
if [ -n "${FIXTURE_CAMP_DELAY:-}" ]; then
    sleep "$FIXTURE_CAMP_DELAY"
    exit_record camped 0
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
    let reason = json!(format!("failure for {PASSWORD}")).to_string();
    let launch = fixture.launch(
        "run",
        &[
            ("FIXTURE_EXIT", "login_failed"),
            ("FIXTURE_CODE", "4"),
            ("FIXTURE_REASON", &reason),
        ],
    );
    let stop = fixture.invoke("run", "stop", &[]);
    let secret = token(&fixture.dir("run"));
    no_secrets(&launch, &secret);
    no_secrets(&stop, &secret);
    assert_eq!(output(&launch, 4)["reason"], "failure for [redacted]");
    assert_eq!(output(&stop, 4)["reason"], "failure for [redacted]");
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
        let mut expected_launch = expected.clone();
        expected_launch["dir"] = json!(dir);
        assert_eq!(output(&launch, code), expected_launch);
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
    let profile = file(&stub.dir.join("profile.json"));
    let password = profile["login"]["password"].as_str().unwrap();
    let session = if password == "1234" {
        "fresh-1234"
    } else {
        "fresh-session"
    };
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
                Json(json!({"id":id,"status":"refused","detail":[&token,password,USERNAME]})),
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
            json!({"session":session,"zone_epoch":19,"event_cursor":format!("{session}:2"),
                   "detail":[&token,password,USERNAME,"reading region 1234",{"message":password}]})
        }
        "/v2/player/events" => json!({"events":[{"detail":[&token,password,USERNAME]}]}),
        "/v2/player/packets" => json!({"packets":[{"detail":[&token,password,USERNAME]}]}),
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
    api_fixture_with_password(drops, PASSWORD).await
}

async fn api_fixture_with_password(drops: usize, password: &str) -> (Fixture, Arc<Mutex<Calls>>) {
    let fixture = Fixture::new();
    write_private(
        &fixture.dir("account.json"),
        &json!({"username":USERNAME,"password":password}),
    );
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
async fn a9_reads_forward_query_without_leaking_credentials() {
    let (fixture, calls) = api_fixture(0).await;
    let secret = token(&fixture.dir("run"));
    let replies = [
        fixture.call("run", "state", &[]).await,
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
        calls.other[1].1,
        "/v2/player/events?after=start-session%3A6&wait=0.25"
    );
    assert_eq!(
        calls.other[2].1,
        "/v2/player/packets?after=30&command=xyz&limit=4&opcode=OP+A&raw=1"
    );
}

#[test]
fn a9_rejects_an_existing_directory_without_mode_0700() {
    let fixture = Fixture::new();
    let dir = fixture.dir("public");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    let result = fixture.launch("public", &[]);
    assert_eq!(
        output(&result, 4)["error"],
        "run directory must have mode 0700"
    );
    assert!(fs::read_dir(dir).unwrap().next().is_none());
}

#[test]
fn a9_keeps_child_stderr_in_a_private_log() {
    let fixture = Fixture::new();
    let launch = fixture.launch("run", &[]);
    let stop = fixture.invoke("run", "stop", &[]);
    output(&stop, 0);
    output(&launch, 0);
    let log = fixture.dir("run").join("client.stderr.log");
    assert_eq!(
        fs::metadata(&log).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(fs::read_to_string(log)
        .unwrap()
        .contains("fixture child log"));
    assert!(!String::from_utf8_lossy(&launch.stderr).contains("fixture child log"));
    no_secrets(&launch, &token(&fixture.dir("run")));
}

#[test]
fn a9_retains_the_full_directory_when_it_contains_the_password() {
    let fixture = Fixture::new();
    let name = format!("run-{PASSWORD}");
    let launch = fixture.launch(&name, &[]);
    let stop = fixture.invoke(&name, "stop", &[]);
    assert_eq!(output(&launch, 0)["dir"], json!(fixture.dir(&name)));
    output(&stop, 0);
}

#[tokio::test]
async fn a9_numeric_password_does_not_corrupt_machine_fields() {
    let (fixture, _) = api_fixture_with_password(0, "1234").await;
    let state = fixture.call("run", "state", &[]).await;
    let command = fixture.call("run", "command", &["stop"]).await;
    fixture.invoke("run", "stop", &[]);
    let state = output(&state, 0);
    assert_eq!(state["session"], "fresh-1234");
    assert_eq!(state["event_cursor"], "fresh-1234:2");
    assert_eq!(
        state["detail"],
        json!(["[redacted]", "[redacted]", "[redacted]", "reading region [redacted]",
               {"message":"[redacted]"}])
    );
    assert!(output(&command, 0)["id"]
        .as_str()
        .unwrap()
        .starts_with("fresh-1234-"));
}

#[tokio::test]
async fn a9_reports_pending_id_and_resume_hint_when_retries_are_exhausted() {
    let (fixture, calls) = api_fixture(4).await;
    let failed = fixture.call("run", "command", &["stop"]).await;
    fixture.invoke("run", "stop", &[]);
    let calls = calls.lock().unwrap();
    let id = &calls.puts[0].0;
    assert_eq!(
        output(&failed, 4),
        json!({
            "error":"control API transport failed","id":id,"resume":["--resume",id]
        })
    );
    assert!(fixture
        .dir("run")
        .join("pending")
        .join(format!("{id}.json"))
        .is_file());
}

#[tokio::test]
async fn a9_revision_flags_are_in_the_envelope_and_preserved_on_resume() {
    let (fixture, calls) = api_fixture(0).await;
    let command = fixture
        .call(
            "run",
            "command",
            &[
                "buy",
                r#"{"slot":1,"quantity":1}"#,
                "--inventory-revision",
                "22",
                "--merchant-revision",
                "41",
            ],
        )
        .await;
    let answer = output(&command, 0);
    let id = answer["id"].as_str().unwrap();
    let resumed = fixture.call("run", "command", &["--resume", id]).await;
    let bad = fixture
        .call(
            "run",
            "command",
            &["--resume", id, "--inventory-revision", "5"],
        )
        .await;
    let malformed = fixture
        .call("run", "command", &["sell", "--merchant-revision", "-1"])
        .await;
    fixture.invoke("run", "stop", &[]);
    output(&resumed, 0);
    output(&bad, 2);
    output(&malformed, 2);
    let calls = calls.lock().unwrap();
    assert_eq!(calls.puts.len(), 2);
    assert_eq!(calls.puts[0], calls.puts[1]);
    assert_eq!(
        serde_json::from_slice::<Value>(&calls.puts[0].1).unwrap(),
        json!({"session":"fresh-session","zone_epoch":19,"inventory_revision":22,
               "merchant_revision":41,"operation":{"kind":"buy","slot":1,"quantity":1}})
    );
}

#[test]
fn a9_stop_waits_for_supervisor_record_after_child_reap() {
    let fixture = Fixture::new();
    let launch = fixture.launch(
        "run",
        &[("FIXTURE_EXIT", "session_lost"), ("FIXTURE_CODE", "5")],
    );
    let mut expected = output(&launch, 5);
    expected.as_object_mut().unwrap().remove("dir");
    let dir = fixture.dir("run");
    fs::rename(dir.join("exit.json"), dir.join("delayed.json")).unwrap();
    let mut child = Command::new(&fixture.ctl)
        .args(["stop", "--dir"])
        .arg(&dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Wait for the exit watcher or an early return before publishing the delayed record.
    let fds = format!("/proc/{}/fd", child.id());
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(600);
    while child.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline {
        let watching = fs::read_dir(&fds)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| fs::read_link(entry.path()).ok())
            .any(|link| link == Path::new("anon_inode:inotify"));
        if watching {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    fs::rename(dir.join("delayed.json"), dir.join("exit.json")).unwrap();
    let stop = child.wait_with_output().unwrap();
    assert_eq!(output(&stop, 5), expected);
    assert!(String::from_utf8_lossy(&stop.stderr).contains("were retained"));
}

#[test]
fn a9_wait_exit_observes_camp_without_signaling() {
    let fixture = Fixture::new();
    output(
        &fixture.launch("camp", &[("FIXTURE_CAMP_DELAY", "0.25")]),
        0,
    );
    let exit = fixture.invoke("camp", "wait-exit", &["--timeout-ms", "1500"]);
    let outcome = output(&exit, 0);
    assert_eq!(outcome["status"], "camped");
    assert_eq!(outcome, file(&fixture.dir("camp").join("exit.json")));
}

#[test]
fn a9_wait_exit_times_out_without_signaling() {
    let fixture = Fixture::new();
    output(&fixture.launch("run", &[]), 0);
    let timeout = fixture.invoke("run", "wait-exit", &["--timeout-ms", "25"]);
    let stop = fixture.invoke("run", "stop", &[]);
    assert_eq!(
        output(&timeout, 4)["error"],
        "timed out waiting for the A6 exit record"
    );
    assert_eq!(output(&stop, 0)["status"], "signal_logout");
}

async fn real_router_fixture() -> (
    Fixture,
    eqoxide_headless::control::Control,
    tokio::task::JoinHandle<()>,
) {
    let fixture = Fixture::new();
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    output(&fixture.launch("run", &[("FIXTURE_PORT", &port)]), 0);
    let control = eqoxide_headless::control::Control::new(
        "start-session".into(),
        token(&fixture.dir("run")),
        32,
        128,
    )
    .unwrap();
    control.publish_state(7, json!({"phase":"ready"})).unwrap();
    control.set_ready(true);
    let router = control.router();
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (fixture, control, server)
}

#[tokio::test]
async fn a9_scrubs_a_password_embedded_in_real_router_diagnostics() {
    let (fixture, _control, server) = real_router_fixture().await;
    let secret = token(&fixture.dir("run"));
    let operation = json!({"heading":90,(PASSWORD):true}).to_string();
    let result = fixture.call("run", "command", &["face", &operation]).await;
    fixture.invoke("run", "stop", &[]);
    server.abort();
    let reply = output(&result, 4);
    assert_eq!(reply["reason"], "invalid_operation");
    assert!(reply["detail"]
        .as_str()
        .is_some_and(|text| text.contains("[redacted]")));
    no_secrets(&result, &secret);
}

#[test]
fn a9_keeps_a_machine_reason_that_equals_the_account_name() {
    let fixture = Fixture::new();
    write_private(
        &fixture.dir("account.json"),
        &json!({"username":"camp","password":PASSWORD}),
    );
    let reason = json!("camp").to_string();
    let result = fixture.launch(
        "run",
        &[
            ("FIXTURE_EXIT", "logout_incomplete"),
            ("FIXTURE_CODE", "6"),
            ("FIXTURE_REASON", &reason),
        ],
    );
    let reply = output(&result, 6);
    assert_eq!(reply["reason"], "camp");
    assert_eq!(reply["dir"], json!(fixture.dir("run")));
}

#[tokio::test]
async fn a9_journey_command_examples_pass_real_router_validation() {
    use eqoxide_headless::control::CommandStatus;
    let (fixture, control, server) = real_router_fixture().await;
    let doc = include_str!("../../../docs/headless-qeynos2-journey.md");
    let mut count = 0;
    for line in doc.lines() {
        let Some((_, command)) = line.split_once("$(submit ").or_else(|| {
            line.trim_start()
                .strip_prefix("submit ")
                .map(|cmd| ("", cmd))
        }) else {
            continue;
        };
        let end = command
            .find(|ch: char| ch.is_whitespace() || ch == ')')
            .unwrap_or(command.len());
        let kind = &command[..end];
        let rest = command[end..].trim_start();
        let operation = if let Some(quoted) = rest.strip_prefix('\'') {
            Some(quoted.split_once('\'').unwrap().0.to_owned())
        } else if kind == "target" {
            assert!(rest.contains("'{entity_id:$id}'"));
            Some(json!({"entity_id":17}).to_string())
        } else {
            None
        };
        let mut args = vec![kind];
        args.extend(operation.as_deref());
        let result = fixture.call("run", "command", &args).await;
        let receipt = output(&result, 0);
        assert_eq!(receipt["status"], "accepted", "{line}");
        control.drain_actions();
        control
            .publish_outcome(
                receipt["id"].as_str().unwrap(),
                CommandStatus::AppliedLocal,
                None,
                Some(json!({"kind":"validation_fixture"})),
            )
            .unwrap();
        count += 1;
    }
    assert_eq!(count, 13);
    assert_eq!(
        output(&fixture.invoke("run", "stop", &[]), 0)["status"],
        "signal_logout"
    );
    server.abort();
}

#[test]
fn a9_live_stop_gives_supervisor_grace_from_the_child_exit() {
    let fixture = Fixture::new();
    output(
        &fixture.launch(
            "run",
            &[("FIXTURE_TERM_DELAY", "9.5"), ("FIXTURE_HOLD_PIPE", "0.8")],
        ),
        0,
    );
    let start = std::time::Instant::now();
    let result = fixture.invoke("run", "stop", &[]);
    println!("stop waited {:?} for late A6 record", start.elapsed());
    assert_eq!(output(&result, 0)["status"], "signal_logout");
}

#[tokio::test]
async fn a9_wait_is_unavailable_without_accessing_the_api_or_run_directory() {
    let (fixture, calls) = api_fixture(0).await;
    let args = [
        r#"{"state":{"pointer":"/phase","eq":"ready"}}"#,
        "--timeout-ms",
        "120",
    ];
    let expected = json!({
        "error":"wait_not_available",
        "detail":"POST /v2/player/wait is not in this build. See central-6ly1.14."
    });
    for dir in ["run", "never-created"] {
        let result = fixture.call(dir, "wait", &args).await;
        assert_eq!(output(&result, 8), expected);
    }
    assert!(calls.lock().unwrap().other.is_empty());
    output(&fixture.invoke("run", "stop", &[]), 0);
}

#[test]
fn a9_redacts_code_shaped_and_token_shaped_passwords_in_exit_reasons() {
    let token_shaped = "aa09".repeat(16);
    for password in [PASSWORD, token_shaped.as_str()] {
        let fixture = Fixture::new();
        write_private(
            &fixture.dir("account.json"),
            &json!({"username":USERNAME,"password":password}),
        );
        let reason = json!(password).to_string();
        let launch = fixture.launch(
            "run",
            &[
                ("FIXTURE_EXIT", "login_failed"),
                ("FIXTURE_CODE", "4"),
                ("FIXTURE_REASON", &reason),
            ],
        );
        let stop = fixture.invoke("run", "stop", &[]);
        for reply in [&launch, &stop] {
            assert_eq!(output(reply, 4)["reason"], "[redacted]");
            assert!(!String::from_utf8_lossy(&reply.stdout).contains(password));
            assert!(!String::from_utf8_lossy(&reply.stderr).contains(password));
        }
    }
}
