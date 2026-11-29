//! Zone geometry loads off the host loop (central-6ly1.11 F10).
//!
//! - The frame tests drive `Host::frame` with a loader whose results the test releases, so they
//!   pin what the host does while a load runs: body commands refused, the epoch guard on install.
//! - `a_map_load_past_its_deadline_fails_the_zone` drives `run_host` in-process with a load that
//!   never returns, for the exit and the `zone_failed` event.
//! - `blocked_map_loads_leave_the_host_loop_running` runs `run_host` in a child process with the
//!   real watchdog, the production loader and a FIFO map nobody writes, and reads the child's
//!   stdout as a launcher would.

use super::{
    load_collision, off_loop_loader, run_host,
    tests::{floor, host_with_wiring, MAP_LOAD_DEADLINE_FOR_TEST},
    Frame, Host, Link, LoadResult, Wiring,
};
use crate::process::{Process, Status as ExitStatus};
use axum::{body::Body, http::{Request, StatusCode}};
use eqoxide_core::game_state::GameState;
use eqoxide_net::{gameplay::{GameplayEnd, HeadlessLifecycle}, login::LoginEnd};
use eqoxide_zone_geometry::collision::{Collision, SharedCollision};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{atomic::Ordering, mpsc::{sync_channel, SyncSender, TrySendError}, Arc, Mutex},
    time::{Duration, Instant},
};
use tower::ServiceExt;

fn loaded(collision: &Arc<Collision>, zone: &str) -> LoadResult {
    Ok((collision.clone(), json!({"status":"ready","source":"fixture","zone":zone})))
}

fn in_zone(gs: &mut GameState, epoch: u64, zone: &str) {
    gs.zone_epoch = epoch;
    gs.player_id = 1;
    gs.player_name = "Loader".into();
    gs.player_pos_known = true;
    gs.cur_hp = 100;
    gs.max_hp = 100;
    gs.world.new_zone_applied = true;
    gs.world.zone_name = zone.into();
}

/// `Host::frame` and dispatch in run-loop order on a 20 ms virtual clock. Every load the host
/// starts is held until the test releases it.
struct Rig {
    host: Host,
    collision: SharedCollision,
    frame: Frame,
    gs: GameState,
    started: Instant,
    clock: Instant,
    loads: Vec<(String, SyncSender<LoadResult>)>,
    ready: bool,
}

impl Rig {
    fn new(zone: &str) -> Self {
        let wiring = Wiring::new("/unused".into());
        let mut host = host_with_wiring(&wiring);
        host.body = None;
        host.epoch = 0;
        let started = Instant::now();
        let mut gs = GameState::new();
        in_zone(&mut gs, 1, zone);
        Self {
            host, collision: wiring.collision, frame: Frame::new(started), gs, started,
            clock: started, loads: Vec::new(), ready: false,
        }
    }

    async fn tick(&mut self) {
        self.clock += Duration::from_millis(20);
        let now = self.clock;
        let Self { host, collision, frame, gs, started, loads, .. } = self;
        host.drain_completions();
        let link = || Link { tick_age: 0, inbound_age: 0, link_age: 0, dropped: false };
        let ready = host
            .frame(gs, frame, &None, &|| false, &link, now, 0.02, *started, collision, &mut |zone| {
                let (result, receiver) = sync_channel(1);
                loads.push((zone.to_owned(), result));
                receiver
            })
            .unwrap();
        self.ready = ready;
        for command in self.host.control.drain_actions() {
            self.host.dispatch(command, &self.gs, ready, now).await;
        }
    }

    async fn ticks(&mut self, n: usize) {
        for _ in 0..n {
            self.tick().await;
        }
    }

    /// Release load `index` (in start order) with `result`.
    fn release(&self, index: usize, result: LoadResult) -> Result<(), TrySendError<LoadResult>> {
        self.loads[index].1.try_send(result)
    }

    async fn put(&self, id: &str, operation: Value) -> StatusCode {
        self.host.control.router().oneshot(
            Request::put(format!("/v2/player/commands/{id}"))
                .header("authorization", "Bearer test-credential")
                .header("content-type", "application/json")
                .body(Body::from(json!({
                    "session": "test-session", "zone_epoch": self.gs.zone_epoch, "operation": operation,
                }).to_string()))
                .unwrap(),
        ).await.unwrap().status()
    }

    fn receipt(&self, id: &str) -> Value {
        serde_json::to_value(self.host.control.command(id).unwrap()).unwrap()
    }

    fn completion(&self, id: &str) -> (Value, Value) {
        let completion = &self.receipt(id)["completion"];
        (completion["result"].clone(), completion["reason"].clone())
    }

    fn installed(&self) -> Option<Arc<Collision>> {
        self.collision.read().unwrap().clone()
    }
}

fn move_for() -> Value {
    json!({"kind":"move_for","east":1.0,"north":0.0,"duration_ms":2000})
}

fn body_commands() -> [(&'static str, Value); 4] {
    [
        ("move_for", move_for()),
        ("goto", json!({"kind":"goto","x":50.0,"y":0.0,"timeout_ms":5000})),
        ("face", json!({"kind":"face","heading":90.0})),
        ("jump", json!({"kind":"jump"})),
    ]
}

/// While a load runs there is no collision, so the host is not ready: admission refuses every body
/// command `not_ready`, a command admitted just before the load began is fenced, and a running
/// move ends. The loop keeps publishing meanwhile.
///
/// MUTATION CHECKS: keep the previous zone's collision while a reload runs (drop `col = None` at
/// the load's start) → the host stays ready and admits the body commands sent during gamma's load.
#[tokio::test]
async fn body_commands_are_refused_while_geometry_loads_off_the_loop() {
    let mut rig = Rig::new("alpha");
    rig.tick().await;
    assert_eq!(rig.loads.len(), 1);
    let first = rig.host.control.state()["revision"].as_u64().unwrap();
    rig.ticks(10).await;
    let state = rig.host.control.state();
    assert!(state["revision"].as_u64().unwrap() > first, "the frame keeps publishing during a load");
    assert_eq!(state["phase"], "not_ready");
    assert_eq!(state["geometry"], json!({"status":"unavailable","reason":"loading_geometry"}));
    assert!(!rig.ready && rig.host.body.is_none(), "no body before the collision is installed");
    for (id, operation) in body_commands() {
        assert_eq!(rig.put(&format!("first-{id}"), operation).await, StatusCode::CONFLICT, "{id}");
        assert_eq!(rig.receipt(&format!("first-{id}"))["reason"], "not_ready", "{id}");
    }

    let alpha = Arc::new(floor());
    rig.release(0, loaded(&alpha, "alpha")).unwrap();
    rig.ticks(10).await;
    assert!(rig.ready);
    assert_eq!(rig.host.control.state()["geometry"]["zone"], "alpha");

    // A zone change: a running move and a goto admitted just before it.
    assert_eq!(rig.put("move-1", move_for()).await, StatusCode::ACCEPTED);
    rig.tick().await;
    assert_eq!(rig.receipt("move-1")["status"], "applied_local");
    assert_eq!(rig.put("goto-1", json!({"kind":"goto","x":50.0,"y":0.0,"timeout_ms":5000})).await, StatusCode::ACCEPTED);
    in_zone(&mut rig.gs, 2, "beta");
    rig.tick().await;
    assert_eq!(rig.loads.len(), 2);
    assert_eq!(rig.loads[1].0, "beta");
    let goto = rig.receipt("goto-1");
    assert_eq!((&goto["status"], &goto["reason"]), (&json!("refused"), &json!("zone_epoch_changed")));
    assert_eq!(rig.completion("move-1"), (json!("interrupted"), json!("zone_entry")));

    // During beta's load: every body command is refused at admission; stop is still admitted.
    rig.ticks(5).await;
    for (id, operation) in body_commands() {
        assert_eq!(rig.put(&format!("beta-{id}"), operation).await, StatusCode::CONFLICT, "{id}");
        let receipt = rig.receipt(&format!("beta-{id}"));
        assert_eq!((&receipt["status"], &receipt["reason"]), (&json!("refused"), &json!("not_ready")), "{id}");
    }
    assert_eq!(rig.put("beta-stop", json!({"kind":"stop"})).await, StatusCode::ACCEPTED);
    rig.ticks(2).await;
    assert!(rig.host.body.is_none() && rig.host.active_motion().is_none());

    let beta = Arc::new(floor());
    rig.release(1, loaded(&beta, "beta")).unwrap();
    rig.ticks(10).await;
    assert!(rig.ready);
    assert_eq!(rig.put("move-2", move_for()).await, StatusCode::ACCEPTED);
    rig.tick().await;
    assert_eq!(rig.receipt("move-2")["status"], "applied_local");

    // A reload within the epoch (the zone name changes without a new epoch, a fixture case): the
    // readiness fence at the load's start settles a command admitted just before it.
    let before = rig.host.body.as_ref().unwrap().pos;
    assert_eq!(rig.put("goto-2", json!({"kind":"goto","x":-50.0,"y":0.0,"timeout_ms":5000})).await, StatusCode::ACCEPTED);
    rig.gs.world.zone_name = "gamma".into();
    rig.tick().await;
    assert_eq!(rig.loads.len(), 3);
    let goto = rig.receipt("goto-2");
    assert_eq!((&goto["status"], &goto["reason"]), (&json!("refused"), &json!("not_ready")));
    assert_eq!(rig.completion("move-2"), (json!("interrupted"), json!("not_ready")));
    assert!(rig.installed().is_none(), "the previous zone's collision is not kept during a reload");
    rig.ticks(10).await;
    for (id, operation) in body_commands() {
        assert_eq!(rig.put(&format!("gamma-{id}"), operation).await, StatusCode::CONFLICT, "{id}");
        assert_eq!(rig.receipt(&format!("gamma-{id}"))["reason"], "not_ready", "{id}");
    }
    rig.ticks(5).await;
    let after = rig.host.body.as_ref().unwrap().pos;
    assert_eq!(before[..2], after[..2], "the body does not move while its geometry loads");
}

/// A zone change while a load runs never installs the departed zone's collision, even when its
/// result is already waiting and the new zone has the same name (a zone-in to the same zone): the
/// zone epoch guards the install.
///
/// MUTATION CHECKS: drop both the abandon at the zone fence and the install's epoch check → the
/// stale `first` is installed for epoch 2. Either one alone keeps this test green.
#[tokio::test]
async fn a_zone_change_during_a_load_installs_only_the_new_zones_geometry() {
    let mut rig = Rig::new("alpha");
    rig.tick().await;
    let first = Arc::new(floor());
    rig.release(0, loaded(&first, "alpha")).unwrap();
    // The zone-in to alpha again begins before the host sees the result: epoch 2, no OP_NewZone yet.
    rig.gs.zone_epoch = 2;
    rig.gs.world.new_zone_applied = false;
    rig.ticks(10).await;
    assert!(rig.installed().is_none(), "the departed epoch's result was installed");
    assert!(rig.host.body.is_none() && !rig.ready);
    assert_eq!(rig.loads.len(), 1);
    assert!(matches!(rig.release(0, loaded(&first, "alpha")), Err(TrySendError::Disconnected(_))));

    rig.gs.world.new_zone_applied = true;
    rig.tick().await;
    assert_eq!(rig.loads.len(), 2);
    assert_eq!(rig.loads[1].0, "alpha");
    let second = Arc::new(floor());
    rig.release(1, loaded(&second, "alpha")).unwrap();
    rig.ticks(10).await;
    assert!(Arc::ptr_eq(&rig.installed().unwrap(), &second));
    assert!(rig.ready);

    // A second load replaces one still running within the epoch: only the last zone installs.
    rig.gs.world.zone_name = "gamma".into();
    rig.tick().await;
    rig.gs.world.zone_name = "delta".into();
    rig.tick().await;
    assert_eq!((rig.loads[2].0.as_str(), rig.loads[3].0.as_str()), ("gamma", "delta"));
    let gamma = Arc::new(floor());
    assert!(matches!(rig.release(2, loaded(&gamma, "gamma")), Err(TrySendError::Disconnected(_))));
    let delta = Arc::new(floor());
    rig.release(3, loaded(&delta, "delta")).unwrap();
    rig.ticks(10).await;
    assert!(Arc::ptr_eq(&rig.installed().unwrap(), &delta));
    assert_eq!(rig.host.control.state()["geometry"]["zone"], "delta");
}

/// A load that never returns fails the zone at the deadline: `login_failed` before the first
/// Ready, `zone_failed` and `session_lost` after it, both `map_load_timeout`. A logout that begins
/// during the load stops the deadline: the logout's own outcome ends the session. The test
/// shortens the deadline to 300 ms through `MAP_LOAD_DEADLINE_FOR_TEST`.
///
/// MUTATION CHECKS: drop the deadline check in `run_host` → the deadline cases time out; keep the
/// load (and its deadline) running once shutdown begins → the logout case ends `session_lost`.
#[tokio::test]
async fn a_map_load_past_its_deadline_fails_the_zone() {
    const DEADLINE: Duration = Duration::from_millis(300);
    /// When the simulated network owner completes a logout begun during the load.
    const LOGOUT_TAKES: Duration = Duration::from_millis(600);
    MAP_LOAD_DEADLINE_FOR_TEST.with(|knob| knob.set(Some(DEADLINE)));
    #[derive(Clone, Copy, PartialEq)]
    enum Case { BeforeReady, AfterReady, LogoutDuringLoad }
    for case in [Case::BeforeReady, Case::AfterReady, Case::LogoutDuringLoad] {
        let after_ready = case != Case::BeforeReady;
        let wiring = Wiring::new("/unused".into());
        let mut host = host_with_wiring(&wiring);
        host.body = None;
        host.epoch = 0;
        let control = host.control.clone();
        let mut gs = GameState::new();
        in_zone(&mut gs, 1, if after_ready { "fixture" } else { "blocked" });
        wiring.snapshot.store(Arc::new(gs));
        let process = Process::default();
        let (events, failures) = tokio::sync::mpsc::unbounded_channel();
        let lifecycle = Arc::new(HeadlessLifecycle::new(events));
        process.bound(Instant::now(), Duration::from_secs(60), 1, lifecycle.clone());
        let held = Mutex::new(Vec::new());
        let blocked_at = Arc::new(Mutex::new(None::<Instant>));
        // The network owner: fresh health, the zone change once the host is Ready, and the logout.
        let driver = {
            let (health, snapshot, lifecycle, process, blocked_at) = (
                wiring.health.clone(), wiring.snapshot.clone(), lifecycle.clone(), process.clone(), blocked_at.clone(),
            );
            tokio::spawn(async move {
                let mut changed = false;
                loop {
                    {
                        let mut health = health.lock().unwrap();
                        let now = Instant::now();
                        (health.last_tick, health.last_datagram, health.last_packet) = (now, now, now);
                    }
                    if after_ready && !changed && lifecycle.ready_once.load(Ordering::Acquire) {
                        let mut gs = (*snapshot.load_full()).clone();
                        in_zone(&mut gs, 2, "blocked");
                        snapshot.store(Arc::new(gs));
                        changed = true;
                    }
                    let blocked = *blocked_at.lock().unwrap();
                    if let Some(at) = blocked.filter(|_| case == Case::LogoutDuringLoad) {
                        if lifecycle.logout().is_none() {
                            lifecycle.signal_logout(Instant::now());
                        } else if at.elapsed() >= LOGOUT_TAKES {
                            process.network_ended(Ok(LoginEnd::Gameplay(GameplayEnd::Logout { loss: None })));
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
        };
        let fixture = Arc::new(floor());
        let exit = tokio::time::timeout(Duration::from_secs(5), run_host(
            &mut host, &wiring.snapshot, &wiring.health, &wiring.collision, &lifecycle, failures,
            &process, "test-session", || false,
            |zone: &str| {
                let (result, receiver) = sync_channel(1);
                if zone == "fixture" {
                    let _ = result.send(loaded(&fixture, zone));
                } else {
                    *blocked_at.lock().unwrap() = Some(Instant::now());
                    held.lock().unwrap().push(result);
                }
                receiver
            },
        )).await.expect("the session must end");
        driver.abort();
        let elapsed = blocked_at.lock().unwrap().expect("the blocked load started").elapsed();
        let record = serde_json::to_value(&exit).unwrap();
        let failed: Vec<_> = control.events_after_for_test(0).into_iter()
            .filter(|event| event["kind"] == "zone_failed").collect();
        if case == Case::LogoutDuringLoad {
            assert_eq!(exit.status, ExitStatus::SignalLogout, "{record}");
            assert_eq!(record["observed"], "logout_sent");
            assert!(elapsed >= LOGOUT_TAKES, "{elapsed:?}");
            assert!(failed.is_empty(), "{failed:?}");
            continue;
        }
        assert!(elapsed >= DEADLINE && elapsed < DEADLINE + Duration::from_millis(500), "{elapsed:?}");
        let expected = if after_ready { ExitStatus::SessionLost } else { ExitStatus::LoginFailed };
        assert_eq!(exit.status, expected);
        assert_eq!((&record["reason"], &record["observed"]), (&json!("map_load_timeout"), &Value::Null));
        if after_ready {
            assert_eq!(failed.len(), 1, "{failed:?}");
            assert_eq!((&failed[0]["zone_epoch"], &failed[0]["reason"]), (&json!(2), &json!("map_load_timeout")));
        } else {
            assert!(failed.is_empty(), "no zone_failed before the first Ready: {failed:?}");
        }
        assert!(control.is_closed());
    }
}

const SCENARIO: &str = "EQOXIDE_TEST_MAP_LOAD_SCENARIO";
const MAP_DIR: &str = "EQOXIDE_TEST_MAP_LOAD_DIR";
const DEADLINE_MS: &str = "EQOXIDE_TEST_MAP_LOAD_DEADLINE_MS";
const CHILD: &str = "runtime::map_load_tests::blocked_map_loads_leave_the_host_loop_running";
/// The shortened deadline in the deadline scenarios. The signal scenarios keep `MAP_LOAD_DEADLINE`.
const TEST_DEADLINE_MS: u64 = 2000;

/// `run_host` in a child process with the watchdog, the production off-loop loader and a FIFO map
/// that nobody writes, so the map read blocks for good. Before the first Ready, and after it on a
/// zone change, the child's own checker asserts through the served HTTP API that the loop keeps
/// publishing, that a state GET answers promptly and that body commands are refused `not_ready`.
/// Then the deadline or a SIGTERM ends the child, and the parent reads its one `EQOXIDE_EXIT`.
///
/// Before F10 the blocked read held the loop: no publication, no deadline (`never_ready` at the
/// ready timeout), and after Ready a signal's completed logout waited for the watchdog's 8 s
/// logout deadline.
#[test]
fn blocked_map_loads_leave_the_host_loop_running() {
    if let (Some(scenario), Some(dir)) = (std::env::var_os(SCENARIO), std::env::var_os(MAP_DIR)) {
        child(scenario.to_str().unwrap(), dir.into());
    }
    use std::process::{Command, Stdio};
    // (scenario, status, code, reason, observed)
    let scenarios = [
        ("before_ready_deadline", "login_failed", 4, json!("map_load_timeout"), Value::Null),
        ("after_ready_deadline", "session_lost", 5, json!("map_load_timeout"), Value::Null),
        ("after_ready_signal", "signal_logout", 0, Value::Null, json!("logout_sent")),
        ("before_ready_signal", "signal_logout", 0, Value::Null, json!("before_ready")),
    ];
    let children: Vec<_> = scenarios.iter().map(|(scenario, ..)| {
        let dir = tempfile::tempdir().unwrap();
        assert!(Command::new("mkfifo").arg(dir.path().join("blocked.map")).status().unwrap().success());
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", CHILD, "--nocapture", "--quiet"])
            .env(SCENARIO, scenario).env(MAP_DIR, dir.path())
            .stdout(Stdio::piped()).stderr(Stdio::piped());
        if scenario.ends_with("deadline") {
            child.env(DEADLINE_MS, TEST_DEADLINE_MS.to_string());
        }
        (dir, Instant::now(), child.spawn().unwrap())
    }).collect();

    for ((scenario, status, code, reason, observed), (_dir, spawned, mut child)) in scenarios.into_iter().zip(children) {
        let limit = spawned + Duration::from_secs(15);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= limit {
                child.kill().unwrap();
                panic!("{scenario}: the child did not exit: {:?}", child.wait_with_output().unwrap());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = child.wait_with_output().unwrap();
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        let line = |prefix: &str| -> Vec<Value> {
            stdout.lines().filter_map(|line| line.strip_prefix(prefix))
                .map(|json| serde_json::from_str(json).unwrap()).collect()
        };
        let checks = line("MAP_LOAD_CHECK ");
        let exits = line("EQOXIDE_EXIT ");
        assert_eq!(checks.len(), 1, "{scenario}: {output:?}");
        assert_eq!(exits.len(), 1, "{scenario}: exactly one EXIT record: {output:?}");
        let (check, exit) = (&checks[0], &exits[0]);
        assert_eq!(check["failures"], json!([]), "{scenario}: {check}");
        assert_eq!(output.status.code(), Some(code), "{scenario}: {output:?}");
        assert_eq!(exit["status"], status, "{scenario}: {exit}");
        assert_eq!(exit["reason"], reason, "{scenario}: {exit}");
        assert_eq!(exit["observed"], observed, "{scenario}: {exit}");
        assert!(stdout.lines().last().unwrap().starts_with("EQOXIDE_EXIT "), "{scenario}: EXIT is last");
        let at = exit["clock_ms"].as_u64().unwrap();
        let load_started = check["load_started_ms"].as_u64().unwrap();
        if scenario.ends_with("deadline") {
            // `load_started_ms` is when the checker saw the read begin: up to its 5 ms poll late.
            assert!(at + 50 >= load_started + TEST_DEADLINE_MS && at < load_started + TEST_DEADLINE_MS + 1000,
                "{scenario}: exit at {at} ms for a load started at {load_started} ms");
        } else {
            let signalled = check["signal_at_ms"].as_u64().unwrap();
            assert!(at >= signalled && at < signalled + 2000, "{scenario}: exit at {at} ms, signal at {signalled} ms");
        }
        assert_eq!(scenario.starts_with("after_ready"), stdout.contains("EQOXIDE_READY "), "{scenario}");
    }
}

/// The child: the run loop as `run_bound` drives it, with a simulated network owner.
fn child(scenario: &str, dir: PathBuf) -> ! {
    let after_ready = scenario.starts_with("after_ready");
    if let Some(ms) = std::env::var(DEADLINE_MS).ok().and_then(|ms| ms.parse().ok()) {
        MAP_LOAD_DEADLINE_FOR_TEST.with(|knob| knob.set(Some(Duration::from_millis(ms))));
    }
    let process = Process::default();
    process.start_watchdog().unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let wiring = Wiring::new(dir.clone());
    let mut host = host_with_wiring(&wiring);
    host.body = None;
    host.epoch = 0;
    let control = host.control.clone();
    let (zone_failure, zone_failures) = tokio::sync::mpsc::unbounded_channel();
    let lifecycle = Arc::new(HeadlessLifecycle::new(zone_failure));
    let listener = runtime.block_on(tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))).unwrap();
    let port = listener.local_addr().unwrap().port();
    let started = Instant::now();
    process.bound(started, Duration::from_secs(60), port, lifecycle.clone());
    let router = control.router();
    runtime.spawn(async move { axum::serve(listener, router).await });

    let health = wiring.health.clone();
    std::thread::spawn(move || loop {
        {
            let mut health = health.lock().unwrap();
            let now = Instant::now();
            (health.last_tick, health.last_datagram, health.last_packet) = (now, now, now);
        }
        std::thread::sleep(Duration::from_millis(20));
    });
    if scenario == "after_ready_signal" {
        // The network owner hands logout to the transport and ends the session.
        let (lifecycle, process) = (lifecycle.clone(), process.clone());
        std::thread::spawn(move || loop {
            if lifecycle.logout().is_some() {
                process.network_ended(Ok(LoginEnd::Gameplay(GameplayEnd::Logout { loss: None })));
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        });
    }
    let mut gs = GameState::new();
    in_zone(&mut gs, 1, if after_ready { "fixture" } else { "blocked" });
    wiring.snapshot.store(Arc::new(gs));
    {
        let (snapshot, lifecycle, dir, scenario) =
            (wiring.snapshot.clone(), lifecycle.clone(), dir.clone(), scenario.to_owned());
        std::thread::spawn(move || check(&scenario, port, started, &snapshot, &lifecycle, &dir));
    }

    let fixture = Arc::new(floor());
    let load_dir = dir.clone();
    let exit = runtime.block_on(run_host(
        &mut host, &wiring.snapshot, &wiring.health, &wiring.collision, &lifecycle, zone_failures,
        &process, "test-session", || false,
        off_loop_loader(move |zone| {
            if zone == "fixture" {
                return loaded(&fixture, zone);
            }
            std::fs::write(load_dir.join("loading"), b"").unwrap();
            load_collision(&load_dir, zone)
        }),
    ));
    process.finish(exit)
}

/// The child's checks during the blocked load, reported as one `MAP_LOAD_CHECK` line.
fn check(
    scenario: &str,
    port: u16,
    started: Instant,
    snapshot: &eqoxide_ipc::GameStateSnapshot,
    lifecycle: &HeadlessLifecycle,
    dir: &Path,
) {
    let mut failures = Vec::<String>::new();
    let mut fail = |what: String| failures.push(what);
    let wait = |what: &str, done: &dyn Fn() -> bool| {
        let limit = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < limit, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let mut epoch = 1;
    if scenario.starts_with("after_ready") {
        wait("ready", &|| lifecycle.ready_once.load(Ordering::Acquire));
        let (code, _, _) = http(port, "PUT", "/v2/player/commands/move-before", Some(command(1, move_for())));
        if code != 202 {
            fail(format!("move before the zone change: HTTP {code}"));
        }
        std::thread::sleep(Duration::from_millis(100));
        let mut gs = (*snapshot.load_full()).clone();
        in_zone(&mut gs, 2, "blocked");
        snapshot.store(Arc::new(gs));
        epoch = 2;
    }
    wait("the map read", &|| dir.join("loading").exists());
    let load_started_ms = started.elapsed().as_millis() as u64;
    // Publication and the API while the read is blocked.
    std::thread::sleep(Duration::from_millis(100));
    let (code, first, first_took) = http(port, "GET", "/v2/player/state", None);
    std::thread::sleep(Duration::from_millis(300));
    let (_, second, second_took) = http(port, "GET", "/v2/player/state", None);
    let took = first_took.max(second_took);
    if code != 200 || took >= Duration::from_millis(500) {
        fail(format!("state GET: HTTP {code} in {took:?}"));
    }
    let revisions = (first["revision"].as_u64(), second["revision"].as_u64());
    if !matches!(revisions, (Some(a), Some(b)) if b > a) {
        fail(format!("state not republished during the load: {revisions:?}"));
    }
    if second["phase"] != "not_ready" || second["zone_epoch"] != epoch
        || second["geometry"] != json!({"status":"unavailable","reason":"loading_geometry"})
    {
        fail(format!("state during the load: {second}"));
    }
    for (id, operation) in body_commands() {
        let (code, receipt, _) = http(port, "PUT", &format!("/v2/player/commands/during-{id}"), Some(command(epoch, operation)));
        if code != 409 || receipt["status"] != "refused" || receipt["reason"] != "not_ready" {
            fail(format!("{id} during the load: HTTP {code} {receipt}"));
        }
    }
    if epoch == 2 {
        let (_, receipt, _) = http(port, "GET", "/v2/player/commands/move-before", None);
        let completion = &receipt["completion"];
        if (&completion["result"], &completion["reason"]) != (&json!("interrupted"), &json!("zone_entry")) {
            fail(format!("move running at the zone change: {receipt}"));
        }
    }
    let mut report = json!({"failures": failures, "load_started_ms": load_started_ms});
    let signal = scenario.ends_with("signal");
    if signal {
        report["signal_at_ms"] = json!(started.elapsed().as_millis() as u64);
    }
    let mut out = std::io::stdout().lock();
    writeln!(out, "MAP_LOAD_CHECK {report}").unwrap();
    out.flush().unwrap();
    drop(out);
    if signal {
        // SAFETY: kill(2) on this process with a signal the watchdog has registered.
        assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);
    }
}

fn command(epoch: u64, operation: Value) -> String {
    json!({"session":"test-session","zone_epoch":epoch,"operation":operation}).to_string()
}

/// One HTTP/1.1 request on its own connection, as `eqoxide-headless-ctl` makes them.
fn http(port: u16, method: &str, path: &str, body: Option<String>) -> (u16, Value, Duration) {
    let start = Instant::now();
    let mut stream = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let body = body.unwrap_or_default();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-credential\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    ).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let took = start.elapsed();
    let code = response.split(' ').nth(1).and_then(|code| code.parse().ok()).unwrap_or(0);
    let json = response.split_once("\r\n\r\n")
        .and_then(|(_, body)| serde_json::from_str(body).ok())
        .unwrap_or(Value::Null);
    (code, json, took)
}
