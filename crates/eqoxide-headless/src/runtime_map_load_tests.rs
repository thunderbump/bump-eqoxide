//! Zone geometry loads off the host loop (central-6ly1.11 F10).
//!
//! - The frame tests drive `Host::frame` with a loader whose results the test releases on a
//!   virtual clock. They pin what the host does while a load runs: body commands refused, the
//!   install guard, a reload's swap, the deadline before an install, the outstanding-load count.
//! - The `run_host` tests drive the run loop in-process to its exit: the deadline, a crashed
//!   load, the timeout window against a logout or a network outcome, the outstanding-load limit,
//!   and a snapshot that moves on while a result is in flight.
//! - `blocked_map_loads_leave_the_host_loop_running` runs `run_host` in child processes with the
//!   real watchdog, the production loader and a FIFO map nobody writes. It reads each child's
//!   stdout as a launcher would.

use super::{
    load_collision, map_load_deadline, off_loop_loader, off_loop_loader_with, run_host,
    tests::{floor, host_with_wiring, MAP_LOAD_DEADLINE_FOR_TEST},
    decide_map_timeout, Frame, Host, Link, LoadResult, Loaded, MapLoad, Wiring, ZoneNow,
    MAP_LOAD_DEADLINE, MAP_LOAD_OUTSTANDING_LIMIT,
};
use crate::process::{Exit, Process, Status as ExitStatus};
use axum::{body::Body, http::{Request, StatusCode}};
use eqoxide_core::game_state::GameState;
use eqoxide_net::{
    gameplay::{GameplayEnd, HeadlessLifecycle, SessionLoss},
    login::LoginEnd,
};
use eqoxide_zone_geometry::collision::{Collision, SharedCollision};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{sync_channel, Receiver, SyncSender, TrySendError},
        Arc, Mutex,
    },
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
    gs.world.zone_in_failed = false;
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
    loads: Vec<(String, SyncSender<Loaded>)>,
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
        let current = ZoneNow::of(&self.gs);
        self.tick_with(&|| current.clone()).await.unwrap();
    }

    /// One tick whose latest network snapshot is `latest`, where the frame's own is `self.gs`.
    async fn tick_with(&mut self, latest: &dyn Fn() -> ZoneNow) -> Result<bool, String> {
        self.clock += Duration::from_millis(20);
        let now = self.clock;
        let Self { host, collision, frame, gs, started, loads, .. } = self;
        let gs: &GameState = gs;
        host.drain_completions();
        let link = || Link { tick_age: 0, inbound_age: 0, link_age: 0, dropped: false };
        let ready = host
            .frame(gs, frame, &None, &|| false, &link, now, 0.02, *started, collision, &mut |zone| {
                let (result, receiver) = sync_channel(1);
                loads.push((zone.to_owned(), result));
                receiver
            }, latest)?;
        self.ready = ready;
        for command in self.host.control.drain_actions() {
            self.host.dispatch(command, &self.gs, ready, now).await;
        }
        Ok(ready)
    }

    fn step_seq(&self) -> u64 {
        self.host.controller_slots.controller_view.lock().unwrap().step_seq
    }

    async fn ticks(&mut self, n: usize) {
        for _ in 0..n {
            self.tick().await;
        }
    }

    /// Release load `index` (in start order) with `result`.
    fn release(&self, index: usize, result: LoadResult) -> Result<(), TrySendError<Loaded>> {
        self.loads[index].1.try_send(Loaded::Done(result))
    }

    async fn ready_in(zone: &str) -> (Self, Arc<Collision>) {
        let mut rig = Self::new(zone);
        rig.tick().await;
        let collision = Arc::new(floor());
        rig.release(0, loaded(&collision, zone)).unwrap();
        rig.ticks(10).await;
        assert!(rig.ready);
        (rig, collision)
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

/// The shipped bounds. Every other test shortens the deadline through `MAP_LOAD_DEADLINE_FOR_TEST`,
/// so this is what pins the 60 s and the limit of 4.
#[test]
fn the_map_load_bounds_are_sixty_seconds_and_four_loads() {
    assert_eq!(MAP_LOAD_DEADLINE, Duration::from_secs(60));
    assert_eq!(MAP_LOAD_OUTSTANDING_LIMIT, 4);
    assert_eq!(map_load_deadline(), MAP_LOAD_DEADLINE, "without the test knob the constant applies");
    assert_eq!(Frame::new(Instant::now()).load_deadline, MAP_LOAD_DEADLINE);
}

/// While a first load or a zone change's load runs there is no collision, so the host is not
/// ready: admission refuses every body command `not_ready`, a command admitted just before the
/// zone change is fenced, and a running move ends. The loop keeps publishing meanwhile.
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
}

/// A reload within the epoch (the zone name changes without a new epoch) keeps the previous
/// collision installed until the swap, so the body is never without one (coordination ruling 6),
/// but the host is not ready on it: that collision is another zone's. As before F10, the reload's
/// start fences a queued command and ends a running move `not_ready`. A reload that fails stays
/// not ready, as a zone change's failed load does.
#[tokio::test]
async fn a_same_epoch_reload_keeps_the_previous_collision_until_the_swap() {
    let (mut rig, alpha) = Rig::ready_in("alpha").await;
    assert_eq!(rig.put("move-1", move_for()).await, StatusCode::ACCEPTED);
    rig.tick().await;
    assert_eq!(rig.put("goto-1", json!({"kind":"goto","x":-50.0,"y":0.0,"timeout_ms":5000})).await, StatusCode::ACCEPTED);
    rig.gs.world.zone_name = "gamma".into();
    rig.tick().await;
    assert_eq!(rig.loads.len(), 2);
    let goto = rig.receipt("goto-1");
    assert_eq!((&goto["status"], &goto["reason"]), (&json!("refused"), &json!("not_ready")));
    assert_eq!(rig.completion("move-1"), (json!("interrupted"), json!("not_ready")));
    assert!(Arc::ptr_eq(&rig.installed().expect("kept during the reload"), &alpha));

    // Not ready on alpha's collision while the zone is gamma: nothing is admitted, nothing steps.
    let (pos, seq) = (rig.host.body.as_ref().unwrap().pos, rig.step_seq());
    rig.ticks(10).await;
    assert!(!rig.ready);
    assert_eq!(rig.host.control.state()["phase"], "not_ready");
    for (id, operation) in body_commands() {
        assert_eq!(rig.put(&format!("gamma-{id}"), operation).await, StatusCode::CONFLICT, "{id}");
    }
    assert_eq!((rig.host.body.as_ref().unwrap().pos, rig.step_seq()), (pos, seq));

    let gamma = Arc::new(floor());
    rig.release(1, loaded(&gamma, "gamma")).unwrap();
    rig.tick().await;
    assert!(Arc::ptr_eq(&rig.installed().unwrap(), &gamma));
    rig.ticks(5).await;
    assert!(rig.ready);
    assert_eq!(rig.host.control.state()["geometry"]["zone"], "gamma");

    // A reload whose load fails keeps the previous collision and stays not ready.
    rig.gs.world.zone_name = "delta".into();
    rig.tick().await;
    rig.release(2, Err("fixture: no map".into())).unwrap();
    rig.ticks(10).await;
    assert!(!rig.ready);
    assert!(Arc::ptr_eq(&rig.installed().unwrap(), &gamma));
    assert_eq!(rig.host.control.state()["geometry"], json!({"status":"unavailable","reason":"fixture: no map"}));
}

/// Each check of the latest snapshot alone refuses an install: the frame started from the load's
/// zone, but by the time its result arrives the network owner's snapshot has a new epoch (a real
/// `begin_zone_in`, which keeps the name), a new name in the same epoch, or a failed entry that
/// kept the name (review round 2, item 5).
#[tokio::test]
async fn each_latest_snapshot_check_alone_refuses_the_install() {
    for case in ["epoch", "name", "entry_failed"] {
        let mut rig = Rig::new("alpha");
        rig.tick().await;
        rig.release(0, loaded(&Arc::new(floor()), "alpha")).unwrap();
        let mut network = rig.gs.clone();
        match case {
            "epoch" => rig.host.controller_slots.begin_zone_in(&mut network),
            "name" => network.world.zone_name = "beta".into(),
            _ => network.world.zone_in_failed = true,
        }
        assert_eq!(network.world.zone_name == "alpha", case != "name", "{case}");
        let current = ZoneNow::of(&network);
        rig.tick_with(&|| current.clone()).await.unwrap();
        assert!(rig.installed().is_none(), "{case}: installed against a snapshot that has left the zone");
        assert!(!rig.ready, "{case}");
    }
}

/// The window coordination accepts as Class 2: the network owner changes zone just after an
/// install has checked the snapshot. Its real `begin_zone_in` (a new epoch, the name kept), a zone
/// entry that fails as gameplay.rs fails it (the flag raised, the name cleared), or the flag alone.
/// In that frame the host is not ready, no body command is admitted and the body does not step; the
/// next frame's fence or failed-entry check takes the collision out of use (review round 2, item 2).
#[tokio::test]
async fn a_zone_change_begun_just_after_an_install_holds_the_host_not_ready() {
    for case in ["begin_zone_in", "entry_failed", "entry_failed_name_kept"] {
        let mut rig = Rig::new("alpha");
        rig.tick().await;
        rig.release(0, loaded(&Arc::new(floor()), "alpha")).unwrap();
        let network = Mutex::new(rig.gs.clone());
        let controller = rig.host.controller_slots.clone();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let latest = || {
            let mut network = network.lock().unwrap();
            let current = ZoneNow::of(&network);
            // The install reads first, under the collision write lock; the change follows it.
            if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                match case {
                    "begin_zone_in" => controller.begin_zone_in(&mut network),
                    "entry_failed" => {
                        network.world.zone_in_failed = true;
                        network.world.zone_name.clear();
                    }
                    _ => network.world.zone_in_failed = true,
                }
            }
            current
        };
        let seq = rig.step_seq();
        let ready = rig.tick_with(&latest).await.unwrap();
        assert!(rig.installed().is_some(), "{case}: the install itself saw the zone");
        assert!(!ready && !rig.ready, "{case}: ready on a collision whose zone has ended");
        assert_eq!(rig.step_seq(), seq, "{case}: the body stepped against the departed zone's collision");
        assert_eq!(rig.put("move-1", move_for()).await, StatusCode::CONFLICT, "{case}");
        assert_eq!(rig.receipt("move-1")["reason"], "not_ready", "{case}");
        // The next frames see the change: never ready again on that collision.
        rig.gs = network.lock().unwrap().clone();
        rig.ticks(10).await;
        assert!(!rig.ready, "{case}");
        if case == "begin_zone_in" {
            assert!(rig.installed().is_none() && rig.host.body.is_none(), "the fence removes it");
        }
    }
}

/// A zone change while a load runs never installs the departed zone's collision, even when its
/// result is already waiting and the new zone has the same name (a zone-in to the same zone): the
/// zone epoch guards the install.
#[tokio::test]
async fn a_zone_change_during_a_load_installs_only_the_new_zones_geometry() {
    let mut rig = Rig::new("alpha");
    rig.tick().await;
    let first = Arc::new(floor());
    rig.release(0, loaded(&first, "alpha")).unwrap();
    // The zone-in to alpha again begins before the host sees the result: epoch 2, no OP_NewZone yet.
    rig.gs.zone_epoch = 2;
    rig.gs.world.new_zone_applied = false;
    rig.ticks(3).await;
    assert!(rig.installed().is_none(), "the departed epoch's result was installed");
    assert!(rig.host.body.is_none() && !rig.ready);
    assert_eq!(rig.loads.len(), 1);
    assert!(rig.frame.loading.is_none(), "the zone fence abandons the departed zone's load");

    rig.gs.world.new_zone_applied = true;
    rig.tick().await;
    assert_eq!(rig.loads.len(), 2);
    assert_eq!(rig.loads[1].0, "alpha");
    let second = Arc::new(floor());
    rig.release(1, loaded(&second, "alpha")).unwrap();
    rig.ticks(10).await;
    assert!(Arc::ptr_eq(&rig.installed().unwrap(), &second));
    assert!(rig.ready);

    // A second load replaces one still running within the epoch: only the last zone installs,
    // even when the replaced one finishes first.
    rig.gs.world.zone_name = "gamma".into();
    rig.tick().await;
    rig.gs.world.zone_name = "delta".into();
    rig.tick().await;
    assert_eq!((rig.loads[2].0.as_str(), rig.loads[3].0.as_str()), ("gamma", "delta"));
    let gamma = Arc::new(floor());
    rig.release(2, loaded(&gamma, "gamma")).unwrap();
    rig.ticks(3).await;
    assert!(Arc::ptr_eq(&rig.installed().unwrap(), &second), "the replaced gamma load was installed");
    let delta = Arc::new(floor());
    rig.release(3, loaded(&delta, "delta")).unwrap();
    rig.ticks(3).await;
    assert!(Arc::ptr_eq(&rig.installed().unwrap(), &delta));
    assert_eq!(rig.host.control.state()["geometry"]["zone"], "delta");
}

/// A zone-entry handshake that times out after `OP_NewZone` clears the zone name and raises
/// `zone_in_failed` without a new epoch (`eqoxide-net` gameplay.rs, `!done_client_ready`). The
/// load started for that zone is abandoned, never installed (review round 1, item 3).
#[tokio::test]
async fn a_failed_zone_entry_abandons_its_load() {
    let (mut rig, _) = Rig::ready_in("alpha").await;
    in_zone(&mut rig.gs, 2, "beta");
    rig.tick().await;
    assert_eq!(rig.loads.len(), 2);
    rig.gs.world.zone_in_failed = true;
    rig.gs.world.zone_name.clear();
    rig.tick().await;
    let beta = Arc::new(floor());
    rig.release(1, loaded(&beta, "beta")).unwrap();
    rig.ticks(10).await;
    assert!(rig.installed().is_none(), "the failed zone's collision was installed");
    assert!(!rig.ready);
    let state = rig.host.control.state();
    assert_eq!(state["geometry"], json!({"status":"unavailable","reason":"zone_entry_failed"}));
    assert_eq!(state["zone"]["name"], "");
    assert_eq!(rig.loads.len(), 2, "no load starts for a failed zone entry");
}

/// Past its deadline a load is not polled: a success that arrives late does not make the host
/// Ready, and the frame reports the timeout (review round 1, item 5).
#[tokio::test]
async fn a_success_after_the_deadline_is_not_installed() {
    let mut rig = Rig::new("alpha");
    rig.frame.load_deadline = Duration::from_millis(100);
    rig.tick().await;
    rig.ticks(4).await;
    assert!(!rig.frame.load_timed_out(rig.clock), "80 ms into a 100 ms deadline");
    rig.tick().await;
    rig.release(0, loaded(&Arc::new(floor()), "alpha")).unwrap();
    rig.ticks(3).await;
    assert!(rig.installed().is_none(), "a success after the deadline was installed");
    assert!(!rig.ready);
    assert!(rig.frame.load_timed_out(rig.clock));
}

/// Abandoned loads that are still blocked count toward `MAP_LOAD_OUTSTANDING_LIMIT`; one that has
/// delivered no longer does (coordination ruling 7).
#[tokio::test]
async fn abandoned_loads_still_blocked_count_toward_the_limit() {
    let mut rig = Rig::new("zone1");
    rig.tick().await;
    for epoch in 2..=MAP_LOAD_OUTSTANDING_LIMIT as u64 {
        in_zone(&mut rig.gs, epoch, &format!("zone{epoch}"));
        rig.tick().await;
        assert!(!rig.frame.load_timed_out(rig.clock), "{} abandoned", epoch - 1);
    }
    // One that delivers stops counting; the next blocked one reaches the limit.
    rig.release(0, loaded(&Arc::new(floor()), "zone1")).unwrap();
    let next = MAP_LOAD_OUTSTANDING_LIMIT as u64 + 1;
    in_zone(&mut rig.gs, next, &format!("zone{next}"));
    rig.tick().await;
    assert!(!rig.frame.load_timed_out(rig.clock), "a delivered load still counted");
    in_zone(&mut rig.gs, next + 1, &format!("zone{}", next + 1));
    rig.tick().await;
    assert!(rig.frame.load_timed_out(rig.clock), "{MAP_LOAD_OUTSTANDING_LIMIT} abandoned loads still blocked");
    assert!(rig.installed().is_none());
}

/// An in-process `run_host` with a simulated network owner that keeps the link fresh.
struct HostRun {
    wiring: Wiring,
    host: Host,
    process: Process,
    lifecycle: Arc<HeadlessLifecycle>,
    failures: Option<tokio::sync::mpsc::UnboundedReceiver<u64>>,
}

impl HostRun {
    fn new(zone: &str, ready_once: bool) -> Self {
        let wiring = Wiring::new("/unused".into());
        let mut host = host_with_wiring(&wiring);
        host.body = None;
        host.epoch = 0;
        let mut gs = GameState::new();
        in_zone(&mut gs, 1, zone);
        wiring.snapshot.store(Arc::new(gs));
        let process = Process::default();
        let (events, failures) = tokio::sync::mpsc::unbounded_channel();
        let lifecycle = Arc::new(HeadlessLifecycle::new(events));
        process.bound(Instant::now(), Duration::from_secs(60), 1, lifecycle.clone());
        lifecycle.ready_once.store(ready_once, Ordering::Release);
        Self { wiring, host, process, lifecycle, failures: Some(failures) }
    }

    /// Fresh link health every 10 ms, and `each` on every pass, until aborted.
    fn network(&self, mut each: impl FnMut() + Send + 'static) -> tokio::task::JoinHandle<()> {
        let health = self.wiring.health.clone();
        tokio::spawn(async move {
            loop {
                {
                    let mut health = health.lock().unwrap();
                    let now = Instant::now();
                    (health.last_tick, health.last_datagram, health.last_packet) = (now, now, now);
                }
                each();
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
    }

    /// Move to `zone` in epoch 2 once the host has first been Ready.
    fn change_zone_after_ready(&self, zone: &'static str) -> impl FnMut() + Send + 'static {
        let (snapshot, lifecycle) = (self.wiring.snapshot.clone(), self.lifecycle.clone());
        let mut changed = false;
        move || {
            if !changed && lifecycle.ready_once.load(Ordering::Acquire) {
                let mut gs = (*snapshot.load_full()).clone();
                in_zone(&mut gs, 2, zone);
                snapshot.store(Arc::new(gs));
                changed = true;
            }
        }
    }

    async fn run(
        &mut self,
        limit: Duration,
        api_ended: impl Fn() -> bool + Send,
        load: impl FnMut(&str) -> Receiver<Loaded> + Send,
    ) -> Exit {
        let Self { wiring, host, process, lifecycle, failures } = self;
        tokio::time::timeout(limit, run_host(
            host, &wiring.snapshot, &wiring.health, &wiring.collision, lifecycle,
            failures.take().unwrap(), process, "test-session", api_ended, load,
        )).await.expect("the session must end")
    }

    fn zone_failed(&self) -> Vec<Value> {
        self.host.control.events_after_for_test(0).into_iter()
            .filter(|event| event["kind"] == "zone_failed").collect()
    }
}

/// A loader that answers `fixture` at once and holds every other zone's load. It records when it
/// started the last held load, and how many it has started.
struct Holder {
    fixture: Arc<Collision>,
    held: Mutex<Vec<SyncSender<Loaded>>>,
    blocked_at: Arc<Mutex<Option<Instant>>>,
}

impl Holder {
    fn new() -> Self {
        Self { fixture: Arc::new(floor()), held: Mutex::new(Vec::new()), blocked_at: Default::default() }
    }

    fn start(&self, zone: &str) -> Receiver<Loaded> {
        let (result, receiver) = sync_channel(1);
        if zone == "fixture" {
            let _ = result.send(Loaded::Done(loaded(&self.fixture, zone)));
        } else {
            *self.blocked_at.lock().unwrap() = Some(Instant::now());
            self.held.lock().unwrap().push(result);
        }
        receiver
    }

    fn blocked_for(&self) -> Duration {
        self.blocked_at.lock().unwrap().expect("a held load started").elapsed()
    }
}

fn exit_record(exit: &Exit) -> Value {
    serde_json::to_value(exit).unwrap()
}

/// A load that never returns fails the zone at the deadline: `login_failed` before the first
/// Ready, `zone_failed` and `session_lost` after it, both `map_load_timeout`, within three ticks of
/// the deadline. A logout that begins during the load stops the deadline: the logout's own outcome
/// ends the session. The deadline is shortened to 300 ms through `MAP_LOAD_DEADLINE_FOR_TEST`.
#[tokio::test]
async fn a_map_load_past_its_deadline_fails_the_zone() {
    const DEADLINE: Duration = Duration::from_millis(300);
    /// Three 20 ms ticks.
    const SLACK: Duration = Duration::from_millis(60);
    /// When the simulated network owner completes a logout begun during the load.
    const LOGOUT_TAKES: Duration = Duration::from_millis(600);
    MAP_LOAD_DEADLINE_FOR_TEST.with(|knob| knob.set(Some(DEADLINE)));
    #[derive(Clone, Copy, PartialEq)]
    enum Case { BeforeReady, AfterReady, LogoutDuringLoad }
    for case in [Case::BeforeReady, Case::AfterReady, Case::LogoutDuringLoad] {
        let after_ready = case != Case::BeforeReady;
        let mut run = HostRun::new(if after_ready { "fixture" } else { "blocked" }, false);
        let holder = Holder::new();
        let mut change = run.change_zone_after_ready("blocked");
        let (lifecycle, process, blocked_at) = (run.lifecycle.clone(), run.process.clone(), holder.blocked_at.clone());
        let network = run.network(move || {
            if after_ready {
                change();
            }
            let blocked = *blocked_at.lock().unwrap();
            if let Some(at) = blocked.filter(|_| case == Case::LogoutDuringLoad) {
                if lifecycle.logout().is_none() {
                    lifecycle.signal_logout(Instant::now());
                } else if at.elapsed() >= LOGOUT_TAKES {
                    process.network_ended(Ok(LoginEnd::Gameplay(GameplayEnd::Logout { loss: None })));
                }
            }
        });
        let exit = run.run(Duration::from_secs(5), || false, |zone: &str| holder.start(zone)).await;
        let elapsed = holder.blocked_for();
        network.abort();
        let record = exit_record(&exit);
        let failed = run.zone_failed();
        if case == Case::LogoutDuringLoad {
            assert_eq!(exit.status, ExitStatus::SignalLogout, "{record}");
            assert_eq!(record["observed"], "logout_sent");
            assert!(elapsed >= LOGOUT_TAKES, "{elapsed:?}");
            assert!(failed.is_empty(), "{failed:?}");
            continue;
        }
        // `blocked_at` is stamped inside the loader, just after the tick's `now` the deadline
        // counts from, so the exit can come up to that gap early when measured from it.
        assert!(elapsed + Duration::from_millis(5) >= DEADLINE && elapsed < DEADLINE + SLACK, "{elapsed:?}");
        let expected = if after_ready { ExitStatus::SessionLost } else { ExitStatus::LoginFailed };
        assert_eq!(exit.status, expected);
        assert_eq!((&record["reason"], &record["observed"]), (&json!("map_load_timeout"), &Value::Null));
        if after_ready {
            assert_eq!(failed.len(), 1, "{failed:?}");
            assert_eq!((&failed[0]["zone_epoch"], &failed[0]["reason"]), (&json!(2), &json!("map_load_timeout")));
        } else {
            assert!(failed.is_empty(), "no zone_failed before the first Ready: {failed:?}");
        }
        assert!(run.host.control.is_closed());
    }
}

/// A load that panics, or whose thread cannot start, is an internal error at once, before and
/// after the first Ready, as a panic in the synchronous load was before F10. It drives the real
/// `off_loop_loader` (review round 1, item 1).
#[tokio::test]
async fn a_crashed_load_is_an_internal_error_at_once() {
    fn refuse(_: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
        Err(std::io::Error::other("fixture: no threads"))
    }
    let fixture = Arc::new(floor());
    for (case, after_ready) in [("panic", false), ("panic", true), ("spawn", false)] {
        let mut run = HostRun::new(if after_ready { "fixture" } else { "boom" }, false);
        let network = run.network(run.change_zone_after_ready("boom"));
        let started_at = Arc::new(Mutex::new(None::<Instant>));
        let load = {
            let (fixture, started_at) = (fixture.clone(), started_at.clone());
            move |zone: &str| -> LoadResult {
                if zone == "fixture" {
                    return loaded(&fixture, zone);
                }
                *started_at.lock().unwrap() = Some(Instant::now());
                panic!("fixture: map loader bug");
            }
        };
        let exit = if case == "spawn" {
            let marked = started_at.clone();
            let mut start = off_loop_loader_with(refuse, load);
            run.run(Duration::from_secs(3), || false, move |zone: &str| {
                *marked.lock().unwrap() = Some(Instant::now());
                start(zone)
            }).await
        } else {
            run.run(Duration::from_secs(3), || false, off_loop_loader(load)).await
        };
        network.abort();
        let elapsed = started_at.lock().unwrap().expect("the crashing load started").elapsed();
        assert_eq!(exit, Exit::new(ExitStatus::InternalError, None), "{case} after_ready={after_ready}");
        assert!(elapsed < Duration::from_millis(100), "{case} after_ready={after_ready}: {elapsed:?}");
        assert_eq!(run.lifecycle.ready_once.load(Ordering::Acquire), after_ready);
        assert!(run.host.control.is_closed());
    }
}

/// The timeout is decided after the frame. A logout (signal or camp) that begins, or a network
/// outcome recorded, after the frame read shutdown and before the timeout is decided wins: the
/// timeout never cuts off a logout or replaces a recorded exit (review round 1, items 2 and 4).
/// The loader triggers each inside the frame that starts a load whose 0 ms deadline is already
/// past.
#[tokio::test]
async fn a_logout_or_network_outcome_in_the_timeout_window_wins() {
    MAP_LOAD_DEADLINE_FOR_TEST.with(|knob| knob.set(Some(Duration::ZERO)));
    for case in ["signal", "camp", "gm_kick"] {
        let mut run = HostRun::new("blocked", true);
        let (lifecycle, process) = (run.lifecycle.clone(), run.process.clone());
        let network = run.network(move || {
            if lifecycle.logout().is_some() {
                process.network_ended(Ok(LoginEnd::Gameplay(GameplayEnd::Logout { loss: None })));
            }
        });
        let (lifecycle, process) = (run.lifecycle.clone(), run.process.clone());
        let held = Mutex::new(Vec::new());
        let exit = run.run(Duration::from_secs(3), || false, |_: &str| {
            match case {
                "signal" => assert!(lifecycle.signal_logout(Instant::now())),
                "camp" => assert!(lifecycle.camp_logout_for_test(Instant::now(), Some("camp-1".into()))),
                _ => process.network_ended(Ok(LoginEnd::Gameplay(GameplayEnd::SessionLost(SessionLoss::GmKick)))),
            }
            let (result, receiver) = sync_channel(1);
            held.lock().unwrap().push(result);
            receiver
        }).await;
        network.abort();
        let record = exit_record(&exit);
        let expected = match case {
            "signal" => json!({"status":"signal_logout","reason":null,"command_id":null,"observed":"logout_sent"}),
            "camp" => json!({"status":"camped","reason":null,"command_id":"camp-1","observed":"camp_timer_completed_logout_sent"}),
            _ => json!({"status":"session_lost","reason":"gm_kick","command_id":null,"observed":null}),
        };
        for field in ["status", "reason", "command_id", "observed"] {
            assert_eq!(record[field], expected[field], "{case}: {record}");
        }
        assert!(run.zone_failed().is_empty(), "{case}");
    }
}

/// `MAP_LOAD_OUTSTANDING_LIMIT` abandoned loads still blocked fail the zone at once, long before
/// any load's own deadline (coordination ruling 7). Each zone change abandons a blocked load.
#[tokio::test]
async fn too_many_blocked_loads_fail_the_zone_at_once() {
    let mut run = HostRun::new("zone1", false);
    let holder = Arc::new(Holder::new());
    let changes = {
        let (snapshot, holder) = (run.wiring.snapshot.clone(), holder.clone());
        move || {
            let started = holder.held.lock().unwrap().len() as u64;
            if started > 0 && snapshot.load().zone_epoch == started {
                let mut gs = (*snapshot.load_full()).clone();
                in_zone(&mut gs, started + 1, &format!("zone{}", started + 1));
                snapshot.store(Arc::new(gs));
            }
        }
    };
    let network = run.network(changes);
    let began = Instant::now();
    let exit = run.run(Duration::from_secs(5), || false, |zone: &str| holder.start(zone)).await;
    network.abort();
    assert_eq!(exit, Exit::new(ExitStatus::LoginFailed, Some("map_load_timeout")));
    assert_eq!(holder.held.lock().unwrap().len(), MAP_LOAD_OUTSTANDING_LIMIT + 1, "four abandoned and the current one");
    assert!(began.elapsed() < Duration::from_secs(2), "{:?}", began.elapsed());
}

/// The network owner begins a zone change while a result is in flight, as a real zone change
/// does: `begin_zone_in` raises the epoch and keeps the zone name, and `OP_NewZone` for the next
/// zone comes later. The frame started from epoch 1, but the install is decided against the latest
/// snapshot, so the departed zone's collision is never installed, not even for one tick (review
/// round 1, item 3; round 2, item 5).
#[tokio::test]
async fn a_result_for_a_zone_the_snapshot_has_left_is_not_installed() {
    MAP_LOAD_DEADLINE_FOR_TEST.with(|knob| knob.set(Some(Duration::from_millis(200))));
    let mut run = HostRun::new("fixture", false);
    let (later, mut passes) = (run.wiring.snapshot.clone(), 0);
    // 100 ms after the zone change began, OP_NewZone for "next" arrives; its load is held, so the
    // deadline ends the run.
    let network = run.network(move || {
        let gs = later.load_full();
        if gs.zone_epoch == 2 && !gs.world.new_zone_applied {
            passes += 1;
            if passes == 10 {
                let mut next = (*gs).clone();
                in_zone(&mut next, 2, "next");
                later.store(Arc::new(next));
            }
        }
    });
    let installed = AtomicBool::new(false);
    let holder = Holder::new();
    let (snapshot, collision, controller) =
        (run.wiring.snapshot.clone(), run.wiring.collision.clone(), run.wiring.controller.clone());
    let exit = run.run(Duration::from_secs(3), || {
        installed.fetch_or(collision.read().unwrap().is_some(), Ordering::Relaxed);
        false
    }, |zone: &str| {
        if zone == "fixture" {
            let mut next = (*snapshot.load_full()).clone();
            controller.begin_zone_in(&mut next);
            assert_eq!((next.zone_epoch, next.world.zone_name.as_str()), (2, "fixture"));
            snapshot.store(Arc::new(next));
        }
        holder.start(zone)
    }).await;
    network.abort();
    assert!(!installed.load(Ordering::Relaxed), "the departed zone's collision was installed");
    assert_eq!(exit, Exit::new(ExitStatus::LoginFailed, Some("map_load_timeout")));
}

/// A result that arrives after the deadline, inside a frame that began before it, is not installed
/// and the timeout still fires: the deadline is checked again at the receive, and the expired load
/// stays pending (review round 2, item 3).
#[tokio::test]
async fn a_result_received_after_the_deadline_is_not_installed() {
    const DEADLINE: Duration = Duration::from_millis(180);
    MAP_LOAD_DEADLINE_FOR_TEST.with(|knob| knob.set(Some(DEADLINE)));
    let mut run = HostRun::new("blocked", false);
    let network = run.network(|| {});
    let slot = Mutex::new(None::<(Instant, SyncSender<Loaded>)>);
    let delivered = AtomicBool::new(false);
    let fixture = Arc::new(floor());
    let collision = run.wiring.collision.clone();
    let installed = AtomicBool::new(false);
    let exit = run.run(Duration::from_secs(3), || {
        installed.fetch_or(collision.read().unwrap().is_some(), Ordering::Relaxed);
        // Called at the top of the iteration, before its frame: that frame began before the
        // deadline and receives a result sent after it.
        if let Some((at, result)) = slot.lock().unwrap().take() {
            assert!(at.elapsed() < DEADLINE);
            std::thread::sleep((at + DEADLINE + Duration::from_millis(25)).saturating_duration_since(Instant::now()));
            result.send(Loaded::Done(loaded(&fixture, "blocked"))).unwrap();
            delivered.store(true, Ordering::Relaxed);
        }
        false
    }, |_: &str| {
        let (result, receiver) = sync_channel(1);
        *slot.lock().unwrap() = Some((Instant::now(), result));
        receiver
    }).await;
    network.abort();
    assert!(delivered.load(Ordering::Relaxed));
    assert!(!installed.load(Ordering::Relaxed) && collision.read().unwrap().is_none(), "a late result was installed");
    assert_eq!(exit, Exit::new(ExitStatus::LoginFailed, Some("map_load_timeout")));
}

/// A load abandoned by a zone change that later crashes is an internal error, as every load crash
/// was before F10 (review round 2, item 4). Through the frame, and through `run_host` with the real
/// `off_loop_loader` and a panicking load.
#[tokio::test]
async fn a_crash_in_an_abandoned_load_is_an_internal_error() {
    let (mut rig, _) = Rig::ready_in("alpha").await;
    in_zone(&mut rig.gs, 2, "beta");
    rig.tick().await;
    in_zone(&mut rig.gs, 3, "gamma");
    rig.tick().await;
    rig.loads[1].1.try_send(Loaded::Crashed("map load panicked".into())).unwrap();
    let current = ZoneNow::of(&rig.gs);
    assert_eq!(rig.tick_with(&|| current.clone()).await, Err("map load panicked".into()));

    let mut run = HostRun::new("boom", true);
    let (release, wait) = sync_channel::<()>(1);
    let wait = Mutex::new(wait);
    let (started, observed) = sync_channel::<()>(1);
    let fixture = Arc::new(floor());
    let released_at = Arc::new(Mutex::new(None::<Instant>));
    let mut load = off_loop_loader(move |zone| {
        if zone == "boom" {
            started.send(()).unwrap();
            wait.lock().unwrap().recv().unwrap();
            panic!("fixture: abandoned map loader bug");
        }
        loaded(&fixture, zone)
    });
    let snapshot = run.wiring.snapshot.clone();
    let network = run.network(move || {
        if observed.try_recv().is_ok() {
            let mut next = (*snapshot.load_full()).clone();
            in_zone(&mut next, 2, "fixture");
            snapshot.store(Arc::new(next));
        }
    });
    let marked = released_at.clone();
    let exit = run.run(Duration::from_secs(3), || false, move |zone: &str| {
        if zone == "fixture" {
            *marked.lock().unwrap() = Some(Instant::now());
            release.send(()).unwrap();
        }
        load(zone)
    }).await;
    network.abort();
    let elapsed = released_at.lock().unwrap().expect("the zone change happened").elapsed();
    assert_eq!(exit, Exit::new(ExitStatus::InternalError, None));
    assert!(elapsed < Duration::from_millis(100), "{elapsed:?}");
}

/// The timeout never overwrites an exit already decided in the same iteration, and otherwise
/// records as the session's exit (review round 2, item 5).
#[test]
fn a_timeout_never_overwrites_an_exit_already_decided() {
    let control = super::tests::host().control;
    for decided in [Some(Exit::new(ExitStatus::InternalError, None)), None] {
        let process = Process::default();
        let (events, _) = tokio::sync::mpsc::unbounded_channel();
        let lifecycle = HeadlessLifecycle::new(events);
        let now = Instant::now();
        let mut frame = Frame::new(now);
        let (_result, receiver) = sync_channel(1);
        frame.loading = Some(MapLoad {
            zone: "blocked".into(), epoch: 1, started: now - MAP_LOAD_DEADLINE, result: receiver, expired: false,
        });
        let mut exit = decided.clone();
        decide_map_timeout(&mut exit, &mut frame, now, false, 1, &process, &lifecycle, &control);
        match decided {
            Some(decided) => {
                assert_eq!(exit, Some(decided));
                assert!(frame.loading.is_some());
                assert!(lifecycle.signal_logout(now), "an undecided timeout refuses no logout");
            }
            None => {
                assert_eq!(exit, Some(Exit::new(ExitStatus::LoginFailed, Some("map_load_timeout"))));
                assert!(frame.loading.is_none());
            }
        }
    }
}

const SCENARIO: &str = "EQOXIDE_TEST_MAP_LOAD_SCENARIO";
const MAP_DIR: &str = "EQOXIDE_TEST_MAP_LOAD_DIR";
const CHILD: &str = "runtime::map_load_tests::blocked_map_loads_leave_the_host_loop_running";
/// The shortened deadline in the child processes that set one.
const TEST_DEADLINE_MS: u64 = 2000;
/// The shortened ready timeout in `before_ready_read_error`.
const TEST_READY_TIMEOUT_MS: u64 = 1500;

/// One child process: where its load goes, what the checker sees, and what ends it.
struct Scenario {
    name: &'static str,
    /// The zone the load reads: `blocked` (the FIFO), `missing` (no map file) or `boom` (panics).
    zone: &'static str,
    after_ready: bool,
    /// Shortened `MAP_LOAD_DEADLINE`, or the shipped 60 s.
    deadline: bool,
    end: End,
    exit: Value,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum End { Deadline, Signal, Camp, Crash, ReadyTimeout, Limit }

fn scenarios() -> Vec<Scenario> {
    let record = |status: &str, reason: Value, command_id: Value, observed: Value| {
        json!({"status":status,"reason":reason,"command_id":command_id,"observed":observed})
    };
    let timeout = json!("map_load_timeout");
    vec![
        Scenario { name: "before_ready_deadline", zone: "blocked", after_ready: false, deadline: true, end: End::Deadline,
            exit: record("login_failed", timeout.clone(), Value::Null, Value::Null) },
        Scenario { name: "after_ready_deadline", zone: "blocked", after_ready: true, deadline: true, end: End::Deadline,
            exit: record("session_lost", timeout, Value::Null, Value::Null) },
        Scenario { name: "after_ready_signal", zone: "blocked", after_ready: true, deadline: false, end: End::Signal,
            exit: record("signal_logout", Value::Null, Value::Null, json!("logout_sent")) },
        Scenario { name: "before_ready_signal", zone: "blocked", after_ready: false, deadline: false, end: End::Signal,
            exit: record("signal_logout", Value::Null, Value::Null, json!("before_ready")) },
        Scenario { name: "after_ready_camp", zone: "blocked", after_ready: true, deadline: true, end: End::Camp,
            exit: record("camped", Value::Null, json!("camp-1"), json!("camp_timer_completed_logout_sent")) },
        Scenario { name: "before_ready_panic", zone: "boom", after_ready: false, deadline: false, end: End::Crash,
            exit: record("internal_error", Value::Null, Value::Null, Value::Null) },
        Scenario { name: "after_ready_panic", zone: "boom", after_ready: true, deadline: false, end: End::Crash,
            exit: record("internal_error", Value::Null, Value::Null, Value::Null) },
        Scenario { name: "before_ready_read_error", zone: "missing", after_ready: false, deadline: false, end: End::ReadyTimeout,
            exit: record("never_ready", Value::Null, Value::Null, Value::Null) },
        Scenario { name: "after_ready_read_error", zone: "missing", after_ready: true, deadline: false, end: End::Signal,
            exit: record("signal_logout", Value::Null, Value::Null, json!("logout_sent")) },
        // Zone changes each abandon a blocked read (zone1.map … zone5.map are FIFOs) until the 4th.
        Scenario { name: "before_ready_outstanding_limit", zone: "zone1", after_ready: false, deadline: false, end: End::Limit,
            exit: record("login_failed", json!("map_load_timeout"), Value::Null, Value::Null) },
    ]
}

/// `run_host` in a child process with the watchdog and the production off-loop loader. Each
/// child's own checker asserts through the served HTTP API, while the load is blocked (a FIFO map
/// nobody writes) or has failed (no map file), that the loop keeps publishing, that a state GET
/// answers promptly, and that body commands are refused `not_ready`. Then the deadline, a SIGTERM,
/// a camp's logout, a crash or the ready timeout ends the child, and the parent reads its one
/// `EQOXIDE_EXIT` record and its time.
///
/// Before F10 the blocked read held the loop: no publication, no deadline (`never_ready` at the
/// ready timeout), and after Ready a signal's completed logout waited for the watchdog's 8 s
/// logout deadline. At 84f3036 a panicking load held the session not ready instead of exiting.
#[test]
fn blocked_map_loads_leave_the_host_loop_running() {
    if let (Some(scenario), Some(dir)) = (std::env::var_os(SCENARIO), std::env::var_os(MAP_DIR)) {
        let scenario = scenarios().into_iter().find(|s| s.name == scenario.to_str().unwrap()).unwrap();
        child(&scenario, dir.into());
    }
    use std::process::{Command, Stdio};
    let children: Vec<_> = scenarios().into_iter().map(|scenario| {
        let dir = tempfile::tempdir().unwrap();
        for map in ["blocked", "zone1", "zone2", "zone3", "zone4", "zone5"] {
            assert!(Command::new("mkfifo").arg(dir.path().join(format!("{map}.map"))).status().unwrap().success());
        }
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", CHILD, "--nocapture", "--quiet"])
            .env(SCENARIO, scenario.name).env(MAP_DIR, dir.path())
            .stdout(Stdio::piped()).stderr(Stdio::piped());
        (scenario, dir, Instant::now(), child.spawn().unwrap())
    }).collect();

    for (scenario, _dir, spawned, mut child) in children {
        let name = scenario.name;
        let limit = spawned + Duration::from_secs(15);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= limit {
                child.kill().unwrap();
                panic!("{name}: the child did not exit: {:?}", child.wait_with_output().unwrap());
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
        assert_eq!(exits.len(), 1, "{name}: exactly one EXIT record: {output:?}");
        let exit = &exits[0];
        let code = exit_code(&scenario.exit["status"]);
        assert_eq!(output.status.code(), Some(code), "{name}: {output:?}");
        for field in ["status", "reason", "command_id", "observed"] {
            assert_eq!(exit[field], scenario.exit[field], "{name}: {exit}");
        }
        assert!(stdout.lines().last().unwrap().starts_with("EQOXIDE_EXIT "), "{name}: EXIT is last");
        assert_eq!(scenario.after_ready, stdout.contains("EQOXIDE_READY "), "{name}");
        let at = exit["clock_ms"].as_u64().unwrap();
        if scenario.end == End::Crash {
            // It ends at once, so its checker may not print; the in-process test pins the time.
            assert!(at < 2000, "{name}: exit at {at} ms");
            continue;
        }
        assert_eq!(checks.len(), 1, "{name}: {output:?}");
        let check = &checks[0];
        assert_eq!(check["failures"], json!([]), "{name}: {check}");
        let load_started = check["load_started_ms"].as_u64().unwrap();
        match scenario.end {
            // `load_started_ms` is when the checker saw the read begin: up to its 5 ms poll late.
            End::Deadline => assert!(at + 50 >= load_started + TEST_DEADLINE_MS && at < load_started + TEST_DEADLINE_MS + 1000,
                "{name}: exit at {at} ms for a load started at {load_started} ms"),
            End::Signal => {
                let signalled = check["signal_at_ms"].as_u64().unwrap();
                assert!(at >= signalled && at < signalled + 2000, "{name}: exit at {at} ms, signal at {signalled} ms");
            }
            End::Camp => assert!(at >= load_started + TEST_DEADLINE_MS, "{name}: exit at {at} ms, before the deadline"),
            End::ReadyTimeout => assert!(at >= TEST_READY_TIMEOUT_MS && at < TEST_READY_TIMEOUT_MS + 1000, "{name}: exit at {at} ms"),
            // From publishing the zone change whose fence abandons the 4th blocked load.
            End::Limit => {
                let limit_at = check["limit_at_ms"].as_u64().unwrap();
                assert_eq!(check["abandoned"], MAP_LOAD_OUTSTANDING_LIMIT, "{name}");
                assert!(at >= limit_at && at < limit_at + 500, "{name}: exit at {at} ms, 4th abandonment at {limit_at} ms");
            }
            End::Crash => unreachable!(),
        }
    }
}

fn exit_code(status: &Value) -> i32 {
    let status: ExitStatus = serde_json::from_value(status.clone()).unwrap();
    status.code()
}

/// The child: the run loop as `run_bound` drives it, with a simulated network owner.
fn child(scenario: &Scenario, dir: PathBuf) -> ! {
    if scenario.deadline {
        MAP_LOAD_DEADLINE_FOR_TEST.with(|knob| knob.set(Some(Duration::from_millis(TEST_DEADLINE_MS))));
    }
    let ready_timeout = if scenario.end == End::ReadyTimeout { TEST_READY_TIMEOUT_MS } else { 60_000 };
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
    process.bound(started, Duration::from_millis(ready_timeout), port, lifecycle.clone());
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
    if scenario.end == End::Signal && scenario.after_ready {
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
    in_zone(&mut gs, 1, if scenario.after_ready { "fixture" } else { scenario.zone });
    wiring.snapshot.store(Arc::new(gs));
    {
        let (snapshot, lifecycle, process, dir) = (wiring.snapshot.clone(), lifecycle.clone(), process.clone(), dir.clone());
        let (name, zone, after_ready, end) = (scenario.name, scenario.zone, scenario.after_ready, scenario.end);
        std::thread::spawn(move || {
            check(name, zone, after_ready, end, port, started, &snapshot, &lifecycle, &process, &dir)
        });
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
            std::fs::write(load_dir.join(format!("loading-{zone}")), b"").unwrap();
            if zone == "boom" {
                panic!("fixture: map loader bug");
            }
            load_collision(&load_dir, zone)
        }),
    ));
    process.finish(exit)
}

/// The child's checks during the load, reported as one `MAP_LOAD_CHECK` line, then its ending.
#[allow(clippy::too_many_arguments)]
fn check(
    name: &str,
    zone: &str,
    after_ready: bool,
    end: End,
    port: u16,
    started: Instant,
    snapshot: &eqoxide_ipc::GameStateSnapshot,
    lifecycle: &HeadlessLifecycle,
    process: &Process,
    dir: &Path,
) {
    let mut failures = Vec::<String>::new();
    let wait = |what: &str, done: &dyn Fn() -> bool| {
        let limit = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < limit, "{name}: timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let mut epoch = 1;
    if after_ready {
        wait("ready", &|| lifecycle.ready_once.load(Ordering::Acquire));
        let (code, _, _) = http(port, "PUT", "/v2/player/commands/move-before", Some(command(1, move_for())));
        if code != 202 {
            failures.push(format!("move before the zone change: HTTP {code}"));
        }
        std::thread::sleep(Duration::from_millis(100));
        let mut gs = (*snapshot.load_full()).clone();
        in_zone(&mut gs, 2, zone);
        snapshot.store(Arc::new(gs));
        epoch = 2;
    }
    wait("the map read", &|| dir.join("loading").exists());
    let load_started_ms = started.elapsed().as_millis() as u64;
    if end == End::Crash {
        return;
    }
    if end == End::Limit {
        // Each zone change abandons the blocked read before it. Publishing epoch 5 abandons the
        // 4th, and the session must end at once, not at any read's own 60 s deadline.
        for epoch in 2..=MAP_LOAD_OUTSTANDING_LIMIT as u64 + 1 {
            let zone = format!("zone{epoch}");
            let mut gs = (*snapshot.load_full()).clone();
            in_zone(&mut gs, epoch, &zone);
            if epoch == MAP_LOAD_OUTSTANDING_LIMIT as u64 + 1 {
                let report = json!({"failures": failures, "load_started_ms": load_started_ms,
                    "limit_at_ms": started.elapsed().as_millis() as u64, "abandoned": epoch - 1});
                let mut out = std::io::stdout().lock();
                writeln!(out, "MAP_LOAD_CHECK {report}").unwrap();
                out.flush().unwrap();
                drop(out);
                snapshot.store(Arc::new(gs));
                return;
            }
            snapshot.store(Arc::new(gs));
            wait(&format!("the {zone} read"), &|| dir.join(format!("loading-{zone}")).exists());
        }
    }
    // A blocked read shows `loading_geometry`; a failed one, its error.
    let geometry_ok = |geometry: &Value| match zone {
        "blocked" => *geometry == json!({"status":"unavailable","reason":"loading_geometry"}),
        _ => geometry["status"] == "unavailable"
            && geometry["reason"].as_str().is_some_and(|reason| reason != "loading_geometry"),
    };
    if zone != "blocked" {
        wait("the load error", &|| geometry_ok(&http(port, "GET", "/v2/player/state", None).1["geometry"]));
    }
    // Publication and the API while the load is blocked, or after it failed.
    std::thread::sleep(Duration::from_millis(100));
    let (code, first, first_took) = http(port, "GET", "/v2/player/state", None);
    std::thread::sleep(Duration::from_millis(300));
    let (_, second, second_took) = http(port, "GET", "/v2/player/state", None);
    let took = first_took.max(second_took);
    if code != 200 || took >= Duration::from_millis(500) {
        failures.push(format!("state GET: HTTP {code} in {took:?}"));
    }
    let revisions = (first["revision"].as_u64(), second["revision"].as_u64());
    if !matches!(revisions, (Some(a), Some(b)) if b > a) {
        failures.push(format!("state not republished during the load: {revisions:?}"));
    }
    if second["phase"] != "not_ready" || second["zone_epoch"] != epoch || !geometry_ok(&second["geometry"]) {
        failures.push(format!("state during the load: {second}"));
    }
    for (id, operation) in body_commands() {
        let (code, receipt, _) = http(port, "PUT", &format!("/v2/player/commands/during-{id}"), Some(command(epoch, operation)));
        if code != 409 || receipt["status"] != "refused" || receipt["reason"] != "not_ready" {
            failures.push(format!("{id} during the load: HTTP {code} {receipt}"));
        }
    }
    if after_ready {
        let (_, receipt, _) = http(port, "GET", "/v2/player/commands/move-before", None);
        let completion = &receipt["completion"];
        if (&completion["result"], &completion["reason"]) != (&json!("interrupted"), &json!("zone_entry")) {
            failures.push(format!("move running at the zone change: {receipt}"));
        }
    }
    let mut report = json!({"failures": failures, "load_started_ms": load_started_ms});
    if end == End::Signal {
        report["signal_at_ms"] = json!(started.elapsed().as_millis() as u64);
    }
    let mut out = std::io::stdout().lock();
    writeln!(out, "MAP_LOAD_CHECK {report}").unwrap();
    out.flush().unwrap();
    drop(out);
    match end {
        // SAFETY: kill(2) on this process with a signal the watchdog has registered.
        End::Signal => assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0),
        End::Camp => {
            // The camp's timer completes during the blocked load; its logout outlives the deadline.
            lifecycle.camp_logout_for_test(Instant::now(), Some("camp-1".into()));
            let done = started + Duration::from_millis(load_started_ms + TEST_DEADLINE_MS + 500);
            std::thread::sleep(done.saturating_duration_since(Instant::now()));
            process.network_ended(Ok(LoginEnd::Gameplay(GameplayEnd::Logout { loss: None })));
        }
        End::Deadline | End::ReadyTimeout | End::Crash | End::Limit => {}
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
