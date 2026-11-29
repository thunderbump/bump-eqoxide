//! central-6ly1.4 and design A2.6: `goto`, `face`, `jump`, and the completions they and `move_for`
//! owe. Host-level: the real `Host::dispatch` and `Host::step` on synthetic geometry, with no
//! network owner, so a goto that waits for its rest update lapses after `REST_UPDATE_WAIT`. The
//! wire (rest and heading rows, `rest_update.seq`) is pinned by the census session in
//! `runtime_census_tests`.

use super::{execution_claim_tests::put, tests::host, *};
use eqoxide_zone_geometry::collision::ServerTriangle;

const TICK: Duration = Duration::from_millis(20);

fn quad(a: [f32; 3], b: [f32; 3], c: [f32; 3], d: [f32; 3]) -> [ServerTriangle; 2] {
    [ServerTriangle([a, b, c]), ServerTriangle([a, c, d])]
}

/// Floor at z = 0 over east [e0, e1] × north [-100, 100].
fn floor_between(z: f32, e0: f32, e1: f32) -> [ServerTriangle; 2] {
    quad([e0, -100.0, z], [e1, -100.0, z], [e1, 100.0, z], [e0, 100.0, z])
}

fn map(triangles: Vec<ServerTriangle>) -> Collision {
    Collision::from_server_triangles(triangles, 32.0).unwrap()
}

fn flat() -> Collision {
    map(floor_between(0.0, -100.0, 100.0).to_vec())
}

/// Floor ending at a wall across east 5. Nothing lies beyond it, so nothing is hopped onto.
fn walled() -> Collision {
    let mut t = floor_between(0.0, -100.0, 5.0).to_vec();
    t.extend(quad([5.0, -100.0, 0.0], [5.0, 100.0, 0.0], [5.0, 100.0, 30.0], [5.0, -100.0, 30.0]));
    map(t)
}

/// A ledge at east 5: the floor drops 20 units.
fn ledge() -> Collision {
    let mut t = floor_between(0.0, -100.0, 5.0).to_vec();
    t.extend(floor_between(-20.0, 5.0, 100.0));
    map(t)
}

struct Session {
    host: Host,
    gs: GameState,
    col: Collision,
    now: Instant,
}

impl Session {
    fn new(col: Collision) -> Self {
        let mut host = host();
        host.control.publish_state(1, json!({})).unwrap();
        host.control.set_ready(true);
        host.published_position = Some([0.0; 3]);
        let mut gs = GameState::new();
        gs.zone_epoch = 1;
        gs.world.zone_name = "synthetic".into();
        let mut s = Self { host, gs, col, now: Instant::now() };
        s.ticks(5); // settle on the floor
        s
    }

    fn tick_dt(&mut self, dt: f32) {
        self.now += Duration::from_secs_f32(dt);
        self.host.step(&self.gs, Some(&self.col), true, self.now, dt);
    }

    fn ticks(&mut self, n: usize) {
        for _ in 0..n {
            self.tick_dt(TICK.as_secs_f32());
        }
    }

    async fn command(&mut self, id: &str, operation: Value) -> CommandReceiptView {
        put(&self.host.control, id, operation).await;
        for command in self.host.control.drain_actions() {
            self.host.dispatch(command, &self.gs, true, self.now).await;
        }
        self.receipt(id)
    }

    fn receipt(&self, id: &str) -> CommandReceiptView {
        let receipt = self.host.control.command(id).unwrap_or_else(|| panic!("no receipt {id}"));
        CommandReceiptView(serde_json::to_value(receipt).unwrap())
    }

    fn completion(&self, id: &str) -> Option<Value> {
        self.host.control.command(id).and_then(|r| r.completion)
    }

    /// How a goto ended: its completion, or, while it waits for its rest update (which never comes
    /// without a network owner), the completion it will write.
    fn ended(&self, id: &str) -> Option<Value> {
        self.completion(id).or_else(|| self.host.rest_waits.iter()
            .find(|wait| wait.id.as_ref() == id)
            .map(|wait| Value::Object(wait.completion.clone())))
    }

    /// Tick until `id` completes; panics after `limit` ticks.
    fn until_completed(&mut self, id: &str, limit: usize) -> Value {
        for _ in 0..limit {
            if let Some(done) = self.completion(id) {
                return done;
            }
            self.ticks(1);
        }
        panic!("{id} did not complete: {:?}", self.host.control.command(id));
    }

    fn pos(&self) -> [f32; 3] {
        self.host.body.as_ref().unwrap().pos
    }
}

/// A receipt as a script reads it.
struct CommandReceiptView(Value);
impl std::ops::Index<&str> for CommandReceiptView {
    type Output = Value;
    fn index(&self, key: &str) -> &Value {
        &self.0[key]
    }
}

fn goto(x: f32, y: f32, timeout_ms: u64) -> Value {
    json!({"kind":"goto","x":x,"y":y,"timeout_ms":timeout_ms})
}

// ---------------------------------------------------------------------------------------------
// goto: admission, claim and the four step rules
// ---------------------------------------------------------------------------------------------

/// MUTATION CHECK: drop any range check in `Operation::validate`'s goto arm, or the unknown-field
/// strip in `admit` → RED.
#[tokio::test]
async fn goto_fields_out_of_range_or_unknown_are_invalid_operation() {
    let mut s = Session::new(flat());
    for (n, operation) in [
        json!({"kind":"goto","x":1,"y":1,"timeout_ms":0}),
        json!({"kind":"goto","x":1,"y":1,"timeout_ms":120_001}),
        json!({"kind":"goto","x":1,"y":1,"tolerance":0.5,"timeout_ms":10}),
        json!({"kind":"goto","x":1,"y":1,"tolerance":50.5,"timeout_ms":10}),
        json!({"kind":"goto","x":1,"y":1,"z":1,"z_tolerance":0.9,"timeout_ms":10}),
        json!({"kind":"goto","x":1,"y":1,"z_tolerance":51,"timeout_ms":10}),
        json!({"kind":"goto","x":1e39,"y":1,"timeout_ms":10}),
        json!({"kind":"goto","x":1,"y":1,"timeout_ms":10,"speed":3}),
    ].into_iter().enumerate() {
        let id = format!("bad-{n}");
        let r = s.command(&id, operation.clone()).await;
        assert_eq!((&r["status"], &r["reason"]), (&json!("refused"), &json!("invalid_operation")),
            "{operation}: {}", r.0);
        assert!(r.0.get("completion_pending").is_none(), "a refusal owes no completion");
    }
    // The edges are valid.
    let r = s.command("edges", json!({"kind":"goto","x":0,"y":0,"z":0,"tolerance":50,"z_tolerance":50,"timeout_ms":120000})).await;
    assert_eq!(r["status"], "applied_local", "{}", r.0);
    let r = s.command("edges-low", json!({"kind":"goto","x":0,"y":0,"tolerance":1,"z_tolerance":1,"timeout_ms":1})).await;
    assert_eq!(r["status"], "applied_local", "{}", r.0);
}

/// MUTATION CHECK: drop the `gs.sitting || self.body.is_none()` check in the goto dispatch → RED.
#[tokio::test]
async fn goto_refuses_stand_before_moving_when_sitting_or_bodiless() {
    let mut s = Session::new(flat());
    s.gs.sitting = true;
    let r = s.command("sitting", goto(10.0, 0.0, 1000)).await;
    assert_eq!((&r["status"], &r["reason"]), (&json!("refused"), &json!("stand_before_moving")));
    s.gs.sitting = false;
    s.host.body = None;
    let r = s.command("bodiless", goto(10.0, 0.0, 1000)).await;
    assert_eq!((&r["status"], &r["reason"]), (&json!("refused"), &json!("stand_before_moving")));
    assert!(r.0.get("completion_pending").is_none());
}

/// The claim: `applied_local` with the goal evidence and `completion_pending: true`; then the
/// goto arrives and the completion turns it false.
///
/// MUTATION CHECK: publish the goto with `publish_outcome` instead of `publish_outcome_owing` →
/// RED (no `completion_pending`).
#[tokio::test]
async fn goto_arrives_and_completion_pending_turns_false() {
    let mut s = Session::new(flat());
    let r = s.command("go", goto(10.0, 0.0, 5000)).await;
    assert_eq!(r["status"], "applied_local");
    assert!(r["reason"].is_null());
    assert_eq!(r["evidence"], json!({"kind":"controller_goal","goal":[10.0,0.0,null],"tolerance":2.0,
        "z_tolerance":8.0,"timeout_ms":5000,"server_position_confirmed":false}));
    assert_eq!(r["completion_pending"], true);
    assert!(r.0.get("completion").is_none(), "absent until written");
    let done = s.until_completed("go", 200);
    assert_eq!(done["result"], "arrived", "{done}");
    assert!(done["distance_2d"].as_f64().unwrap() <= 2.0);
    assert_eq!(done["dz"], Value::Null);
    assert_eq!(done["corrections"], 0);
    assert_eq!(done["fell"], false);
    assert_eq!(done["server_position"], Value::Null);
    // No network owner here: the rest update never shows, so the wait lapses after 1 s.
    assert_eq!(done["rest_update"], Value::Null);
    assert_eq!(done["rest_update_missing"], "no_rest_within_1000_ms");
    assert!(done["at_ms"].is_u64());
    let r = s.receipt("go");
    assert_eq!(r["completion_pending"], false);
    assert_eq!(r["completion"], done);
    assert_eq!(r["status"], "applied_local", "the terminal status never changes");
    assert_eq!(s.host.heading, 270.0, "the heading follows the wish: east");
}

/// MUTATION CHECK: drop the overshoot scaling of `intent.speed` → RED (the body passes the goal).
#[tokio::test]
async fn the_last_step_is_shortened_so_the_body_stops_on_the_goal() {
    let mut s = Session::new(flat());
    let start = s.pos();
    // 1.5 away with a 1.0 tolerance; one 50 ms step at 35 u/s covers 1.75.
    s.command("short", json!({"kind":"goto","x":start[0] + 1.5,"y":start[1],"tolerance":1.0,"timeout_ms":1000})).await;
    s.tick_dt(0.05);
    let done = s.ended("short").expect("one step arrives");
    assert_eq!(done["result"], "arrived");
    assert!(done["distance_2d"].as_f64().unwrap() < 1e-3, "stopped on the goal: {done}");
    assert_eq!(done["elapsed_ms"], 50);
    let stopped = s.pos();
    s.ticks(10);
    assert!((s.pos()[0] - stopped[0]).abs() < 1e-4, "and stays there: no oscillation");
}

/// Already within tolerance at the claim: `applied_local`, then `arrived` at once, with no rest
/// owed and no time spent.
///
/// MUTATION CHECK: remove the immediate evaluation at the claim → RED.
#[tokio::test]
async fn already_within_tolerance_completes_at_once() {
    let mut s = Session::new(flat());
    let here = s.pos();
    let r = s.command("here", json!({"kind":"goto","x":here[0] + 1.0,"y":here[1],"timeout_ms":1000})).await;
    assert_eq!(r["status"], "applied_local");
    assert_eq!(r["completion_pending"], false, "{}", r.0);
    let done = &r["completion"];
    assert_eq!((&done["result"], done["elapsed_ms"].as_u64(), &done["rest_update"]),
        (&json!("arrived"), Some(0), &Value::Null), "{done}");
    assert!(done.get("rest_update_missing").is_none(), "none was owed");
    assert!(s.host.goto.is_none() && s.host.ending_motion.is_none(), "nothing to flush");
}

/// MUTATION CHECK: swap the `arrived` / `arrived_z_mismatch` results, or drop the z test → RED.
#[tokio::test]
async fn arrival_in_2d_with_z_out_of_tolerance_ends_at_once() {
    let mut s = Session::new(flat());
    s.command("z", json!({"kind":"goto","x":6.0,"y":0.0,"z":30.0,"timeout_ms":5000})).await;
    let done = s.until_completed("z", 100);
    assert_eq!(done["result"], "arrived_z_mismatch", "{done}");
    assert!(done["elapsed_ms"].as_u64().unwrap() < 1000, "not held for the blocked window: {done}");
    assert!((done["dz"].as_f64().unwrap() + 30.0).abs() < 0.1, "dz is body z minus goal z: {done}");
    s.command("z-ok", json!({"kind":"goto","x":12.0,"y":0.0,"z":5.0,"timeout_ms":5000})).await;
    assert_eq!(s.until_completed("z-ok", 100)["result"], "arrived", "within z_tolerance 8");
}

/// Blocked against a wall: first evaluated at 1000 ms of physics time, ending when the 2-D
/// distance fell by less than 0.5 over the window.
///
/// MUTATION CHECKS: delete the blocked rule → RED (timeout instead); evaluate it before 1000 ms →
/// RED at the elapsed time; raise or drop the 0.5 threshold → RED on the progress or result.
#[tokio::test]
async fn a_wall_ends_the_goto_blocked_after_one_second_without_progress() {
    let mut s = Session::new(walled());
    // From the wall face: no progress at all.
    s.host.body.as_mut().unwrap().teleport([3.9, 0.0, 0.0]);
    s.ticks(10);
    s.command("wall", goto(20.0, 0.0, 10_000)).await;
    s.ticks(49);
    assert!(s.ended("wall").is_none(), "not evaluated before 1000 ms: {:?}", s.ended("wall"));
    s.ticks(1);
    let done = s.ended("wall").expect("evaluated at 1000 ms");
    assert_eq!(done["result"], "blocked", "{done}");
    assert_eq!(done["elapsed_ms"], 1000, "first evaluated at 1000 ms: {done}");
    assert!(done["progress"].as_f64().unwrap() < 0.5, "{done}");
    assert!(s.pos()[0] < 5.0, "it slid along nothing and stayed at the wall");
}

/// Progress is measured against 0.5 units over the window: 0.6 per second runs on, 0.4 is
/// blocked. The body is held back by setting its position after each step.
///
/// MUTATION CHECK: change the 0.5 threshold → RED at one of the two rates.
#[tokio::test]
async fn the_blocked_threshold_is_half_a_unit_per_second() {
    for (rate, blocked) in [(0.6f32, false), (0.4, true)] {
        let mut s = Session::new(flat());
        let start = s.pos();
        s.command("slow", goto(start[0] + 40.0, start[1], 3000)).await;
        for i in 0..90 {
            s.ticks(1);
            if s.ended("slow").is_some() {
                break;
            }
            s.host.body.as_mut().unwrap().pos[0] = start[0] + rate * (i as f32 + 1.0) * 0.02;
        }
        assert_eq!(s.ended("slow").map(|done| done["result"].clone()), blocked.then(|| json!("blocked")),
            "{rate} u/s");
    }
}

/// MUTATION CHECK: delete the timeout rule → RED.
#[tokio::test]
async fn timeout_ends_the_goto_at_its_physics_time() {
    let mut s = Session::new(flat());
    s.command("far", goto(90.0, 0.0, 300)).await;
    let done = s.until_completed("far", 100);
    assert_eq!(done["result"], "timeout", "{done}");
    assert_eq!(done["elapsed_ms"], 300);
    assert!(done["distance_2d"].as_f64().unwrap() > 2.0);
}

/// Design A7: each physics step counts at most 50 ms, so a host stall cannot shorten a goto.
///
/// MUTATION CHECK: drop the 50 ms clamp → RED (one 500 ms step would end it).
#[tokio::test]
async fn a_stalled_step_counts_at_most_fifty_milliseconds() {
    let mut s = Session::new(flat());
    s.command("stall", goto(90.0, 0.0, 100)).await;
    s.tick_dt(0.5);
    assert!(s.ended("stall").is_none(), "500 ms of wall time is 50 ms of goto time");
    s.tick_dt(0.5);
    let done = s.ended("stall").expect("two clamped steps reach 100 ms");
    assert_eq!((&done["result"], &done["elapsed_ms"]), (&json!("timeout"), &json!(100)));
}

/// The rules apply in order: `arrived` wins a step that also reaches the timeout, and `blocked`
/// wins one that also reaches it.
///
/// MUTATION CHECK: evaluate the timeout first → RED.
#[tokio::test]
async fn the_rules_apply_in_order() {
    let mut s = Session::new(flat());
    let here = s.pos();
    s.command("both", json!({"kind":"goto","x":here[0] + 2.5,"y":here[1],"timeout_ms":20})).await;
    s.ticks(1);
    assert_eq!(s.ended("both").unwrap()["result"], "arrived");

    let mut s = Session::new(walled());
    s.host.body.as_mut().unwrap().teleport([3.9, 0.0, 0.0]);
    s.ticks(10);
    s.command("wall", goto(20.0, 0.0, 1000)).await;
    assert_eq!(s.until_completed("wall", 200)["result"], "blocked", "blocked before timeout at 1000 ms");
}

/// A server correction during a goto does not end it: it is counted, steering resumes from the
/// corrected position, and the blocked window restarts there.
///
/// MUTATION CHECKS: drop the correction count → RED; drop the window restart → RED (the jump
/// back reads as no progress and ends it `blocked`).
#[tokio::test]
async fn a_correction_is_counted_and_does_not_end_the_goto() {
    let mut s = Session::new(flat());
    s.command("corrected", goto(40.0, 0.0, 10_000)).await;
    s.ticks(45); // 0.9 s: about 31 units east
    // Back behind the start: measured from the claim, the window would show negative progress.
    *s.host.controller_slots.pos_correction.lock().unwrap() = Some([-10.0, 0.0, 0.0]);
    s.ticks(1);
    assert!(s.ended("corrected").is_none(), "the correction did not end it");
    assert!(s.pos()[0] < -8.0, "it adopted the correction");
    s.ticks(10);
    assert!(s.ended("corrected").is_none(), "nor did the progress it erased: {:?}", s.ended("corrected"));
    let done = s.until_completed("corrected", 200);
    assert_eq!((&done["result"], &done["corrections"]), (&json!("arrived"), &json!(1)), "{done}");
}

/// MUTATION CHECK: drop the fell assignment → RED.
#[tokio::test]
async fn walking_off_a_ledge_reports_a_fall() {
    let mut s = Session::new(ledge());
    s.command("ledge", goto(15.0, 0.0, 10_000)).await;
    let done = s.until_completed("ledge", 300);
    assert_eq!((&done["result"], &done["fell"]), (&json!("arrived"), &json!(true)), "{done}");
    assert!(s.pos()[2] < -19.0, "it walked off and fell: no ledge avoidance");

    let mut s = Session::new(flat());
    s.command("flat", goto(15.0, 0.0, 10_000)).await;
    assert_eq!(s.until_completed("flat", 300)["fell"], false);
}

/// A goto ends `stopped` by a stop, and waits for its rest update like every other goto end
/// except a zone or readiness loss.
///
/// MUTATION CHECK: drop the goto branch from the stop dispatch → RED.
#[tokio::test]
async fn stop_ends_a_goto_and_names_the_stop() {
    let mut s = Session::new(flat());
    s.command("go", goto(80.0, 0.0, 10_000)).await;
    s.ticks(5);
    s.command("halt", json!({"kind":"stop"})).await;
    assert!(s.host.goto.is_none(), "the stop ended it in the same tick");
    assert_eq!(s.receipt("go")["completion_pending"], true, "still waiting for the rest");
    assert_eq!(s.host.ending_motion.as_deref(), Some("go"), "the stop flush is owed");
    let done = s.until_completed("go", 100);
    assert_eq!((&done["result"], &done["by"]), (&json!("stopped"), &json!("halt")), "{done}");
}

/// A later goto or move_for supersedes a running goto at once; no rest is owed, the body moves on.
///
/// MUTATION CHECK: drop `supersede_motion` from the goto or move_for dispatch → RED.
#[tokio::test]
async fn a_later_goto_or_move_supersedes_a_goto() {
    let mut s = Session::new(flat());
    s.command("first", goto(80.0, 0.0, 10_000)).await;
    s.ticks(2);
    s.command("second", goto(-80.0, 0.0, 10_000)).await;
    let done = s.completion("first").expect("written in the same tick");
    assert_eq!((&done["result"], &done["by"], &done["rest_update"]),
        (&json!("superseded"), &json!("second"), &Value::Null), "{done}");
    s.command("walk", json!({"kind":"move_for","east":1,"north":0,"duration_ms":100})).await;
    let done = s.completion("second").expect("written in the same tick");
    assert_eq!((&done["result"], &done["by"]), (&json!("superseded"), &json!("walk")));
}

/// Zone entry, readiness loss and death end a goto `interrupted` in the same tick with no rest.
///
/// MUTATION CHECK: wait for a rest in `halt` → RED (`completion_pending` stays true).
#[tokio::test]
async fn zone_readiness_and_death_interrupt_a_goto_at_once() {
    for (cause, want) in [("zone_entry", "zone_entry"), ("not_ready", "not_ready"), ("dead", "dead")] {
        let mut s = Session::new(flat());
        s.command("go", goto(80.0, 0.0, 10_000)).await;
        s.ticks(3);
        match cause {
            "zone_entry" => s.host.halt("zone_entry", None),
            "not_ready" => s.host.step(&s.gs, Some(&s.col), false, s.now, 0.02),
            _ => {
                s.gs.player_dead_since = Some(s.now);
                s.host.step(&s.gs, Some(&s.col), false, s.now, 0.02);
            }
        }
        let done = s.completion("go").unwrap_or_else(|| panic!("{cause}: written at once"));
        assert_eq!((&done["result"], &done["reason"], &done["rest_update"]),
            (&json!("interrupted"), &json!(want), &Value::Null), "{cause}: {done}");
        assert!(done.get("rest_update_missing").is_none(), "{cause}: no rest was owed: {done}");
    }
}

/// A sit or camp claim interrupts a goto, which then waits for its stop flush.
#[tokio::test]
async fn sit_interrupts_a_goto() {
    let mut s = Session::new(flat());
    s.command("go", goto(80.0, 0.0, 10_000)).await;
    s.ticks(3);
    let claim = Arc::new(ClaimSlot::new(1, s.now));
    claim.try_claim(1, s.now).unwrap();
    claim.packet(1);
    claim.finish();
    s.host.halt_on_claim = Some((claim, "sit"));
    s.ticks(1);
    let done = s.until_completed("go", 100);
    assert_eq!((&done["result"], &done["reason"]), (&json!("interrupted"), &json!("sit")), "{done}");
}

/// A goto that ends after the readiness or zone was lost while it waited for its rest says so.
#[tokio::test]
async fn a_rest_wait_cut_short_names_the_cause() {
    let mut s = Session::new(flat());
    s.command("go", goto(80.0, 0.0, 10_000)).await;
    s.ticks(3);
    s.command("halt", json!({"kind":"stop"})).await;
    s.host.halt("zone_entry", None);
    let done = s.completion("go").expect("written at the zone loss");
    assert_eq!((&done["result"], &done["rest_update"], &done["rest_update_missing"]),
        (&json!("stopped"), &Value::Null, &json!("zone_entry")), "{done}");
}

// ---------------------------------------------------------------------------------------------
// move_for completions
// ---------------------------------------------------------------------------------------------

/// MUTATION CHECKS: drop the `expired`, `stopped`, `superseded` or `interrupted` completion
/// write → RED at that case. The existing `motion_expired` and `motion_stopped` events stay.
#[tokio::test]
async fn move_for_completes_expired_stopped_superseded_or_interrupted() {
    let walk = |ms: u64| json!({"kind":"move_for","east":1,"north":0,"duration_ms":ms});
    let mut s = Session::new(flat());
    let r = s.command("expire", walk(100)).await;
    assert_eq!(r["completion_pending"], true);
    s.ticks(10);
    assert_eq!(s.completion("expire").unwrap()["result"], "expired");
    let events = s.host.control.events_after_for_test(0);
    assert!(events.iter().any(|e| e["kind"] == "motion_expired" && e["id"] == "expire"));

    s.command("stopped", walk(2000)).await;
    s.command("stopper", json!({"kind":"stop"})).await;
    let done = s.completion("stopped").unwrap();
    assert_eq!((&done["result"], &done["by"]), (&json!("stopped"), &json!("stopper")));

    s.command("old", walk(2000)).await;
    s.command("new", walk(2000)).await;
    let done = s.completion("old").unwrap();
    assert_eq!((&done["result"], &done["by"]), (&json!("superseded"), &json!("new")));

    s.host.halt("zone_entry", None);
    let done = s.completion("new").unwrap();
    assert_eq!((&done["result"], &done["reason"]), (&json!("interrupted"), &json!("zone_entry")));
    let events = s.host.control.events_after_for_test(0);
    assert!(events.iter().any(|e| e["kind"] == "motion_stopped" && e["id"] == "new" && e["reason"] == "zone_entry"));

    for (cause, want) in [("not_ready", "not_ready"), ("dead", "dead"), ("sit", "sit"), ("camp", "camp")] {
        let mut s = Session::new(flat());
        s.command("m", walk(2000)).await;
        s.ticks(1);
        match cause {
            "not_ready" => s.host.step(&s.gs, Some(&s.col), false, s.now, 0.02),
            "dead" => {
                s.gs.player_dead_since = Some(s.now);
                s.host.step(&s.gs, Some(&s.col), false, s.now, 0.02);
            }
            reason => {
                let claim = Arc::new(ClaimSlot::new(1, s.now));
                claim.try_claim(1, s.now).unwrap();
                claim.packet(1);
                claim.finish();
                s.host.halt_on_claim = Some((claim, if reason == "sit" { "sit" } else { "camp" }));
                s.ticks(1);
            }
        }
        let done = s.completion("m").unwrap_or_else(|| panic!("{cause}"));
        assert_eq!((&done["result"], &done["reason"]), (&json!("interrupted"), &json!(want)), "{cause}");
    }
}

/// A `command_completed` event carries the command ID and the completion object; the event
/// wrapper carries the cursor.
#[tokio::test]
async fn command_completed_carries_the_id_and_completion() {
    let mut s = Session::new(flat());
    s.command("walk", json!({"kind":"move_for","east":1,"north":0,"duration_ms":40})).await;
    s.ticks(5);
    let done = s.completion("walk").unwrap();
    let events = s.host.control.events_after_for_test(0);
    let completed: Vec<_> = events.iter().filter(|e| e["kind"] == "command_completed").collect();
    assert_eq!(completed, vec![&json!({"kind":"command_completed","command_id":"walk","completion":done})],
        "written once");
}

// ---------------------------------------------------------------------------------------------
// face
// ---------------------------------------------------------------------------------------------

/// MUTATION CHECK: drop any arm of the face validation → RED.
#[tokio::test]
async fn face_takes_exactly_one_target_in_range() {
    let mut s = Session::new(flat());
    for (n, operation) in [
        json!({"kind":"face"}),
        json!({"kind":"face","heading":10,"entity_id":7}),
        json!({"kind":"face","heading":360}),
        json!({"kind":"face","heading":-0.5}),
        json!({"kind":"face","entity_id":0}),
        json!({"kind":"face","heading":10,"turn":1}),
    ].into_iter().enumerate() {
        let r = s.command(&format!("bad-{n}"), operation.clone()).await;
        assert_eq!((&r["status"], &r["reason"]), (&json!("refused"), &json!("invalid_operation")), "{operation}");
    }
    let r = s.command("edge", json!({"kind":"face","heading":0})).await;
    assert_eq!(r["status"], "applied_local");
}

/// The claim: the heading is applied locally at once, the request waits for the network owner,
/// and `completion_pending` holds until the update is seen. Queued 2 s behind an unadopted
/// correction, it ends `interrupted` / `correction_pending` and the request is withdrawn.
///
/// MUTATION CHECK: drop the 2 s correction bound → RED.
#[tokio::test]
async fn face_applies_locally_and_gives_up_after_two_seconds_behind_a_correction() {
    let mut s = Session::new(flat());
    s.host.controller_slots.controller_view.lock().unwrap().correction_issued = 1; // unadopted
    let r = s.command("face", json!({"kind":"face","heading":90.0})).await;
    assert_eq!((&r["status"], &r["evidence"], &r["completion_pending"]),
        (&json!("applied_local"), &json!({"kind":"controller_heading","heading":90.0}), &json!(true)));
    assert_eq!(s.host.heading, 90.0);
    let request = s.host.controller_slots.controller_view.lock().unwrap().heading_request.clone();
    assert_eq!(request, Some(ipc::HeadingRequest { command: "face".into(), heading: 90.0, taken: false }));
    s.ticks(99);
    assert!(s.completion("face").is_none(), "still within 2 s");
    s.ticks(2);
    assert_eq!(s.completion("face").unwrap()["result"], "interrupted");
    assert_eq!(s.completion("face").unwrap()["reason"], "correction_pending");
    assert!(s.host.controller_slots.controller_view.lock().unwrap().heading_request.is_none(), "withdrawn");
}

/// Opus finding 2: a face held for any other reason (here the network owner never takes it, as
/// behind a long fall's stop flush) is not called `correction_pending`: no correction waited. It
/// ends `held_beyond_10000_ms` after 10 s.
///
/// MUTATION CHECKS: count all queued time as correction time → RED at 2 s; drop the 10 s bound
/// → RED.
#[tokio::test]
async fn a_face_held_without_a_correction_has_its_own_bound_and_reason() {
    let mut s = Session::new(flat());
    s.command("face", json!({"kind":"face","heading":90.0})).await;
    s.ticks(150);
    assert!(s.completion("face").is_none(), "3 s held with no correction: still waiting");
    s.ticks(355);
    let done = s.completion("face").expect("10 s bound");
    assert_eq!((&done["result"], &done["reason"]), (&json!("interrupted"), &json!("held_beyond_10000_ms")));
}

/// A request the network owner already took is sent: no deadline interrupts it, and a newer face
/// does not lose it. Its packet is recorded in the same network tick, so 1 s without it ends it
/// `update_not_recorded` (a failure bound, not a wait).
///
/// MUTATION CHECK: drop the 1 s record bound → RED.
#[tokio::test]
async fn a_taken_heading_request_is_bounded_but_not_interrupted() {
    // Still in the slot, taken.
    let mut s = Session::new(flat());
    s.command("face", json!({"kind":"face","heading":90.0})).await;
    s.host.controller_slots.controller_view.lock().unwrap().heading_request.as_mut().unwrap().taken = true;
    s.ticks(45);
    assert!(s.completion("face").is_none(), "within 1 s of the take");
    s.ticks(10);
    assert_eq!(s.completion("face").unwrap()["reason"], "update_not_recorded");

    // Taken, then replaced in the slot by a newer face.
    let mut s = Session::new(flat());
    s.command("face", json!({"kind":"face","heading":90.0})).await;
    s.host.controller_slots.controller_view.lock().unwrap().heading_request.as_mut().unwrap().taken = true;
    s.ticks(1);
    s.command("face2", json!({"kind":"face","heading":180.0})).await;
    assert!(s.completion("face").is_none(), "a taken face is not superseded");
    assert_eq!(s.host.faces.len(), 2);
    s.ticks(45);
    assert!(s.completion("face").is_none(), "within 1 s of the take");
    s.ticks(10);
    assert_eq!(s.completion("face").unwrap()["reason"], "update_not_recorded");
    s.host.halt("zone_entry", None);
    assert_eq!(s.completion("face2").unwrap()["reason"], "zone_entry");
}

/// PR #18 round 1, finding 1: zone entry clears a queued heading request before the network owner
/// takes it. The face completes `interrupted` / `zone_entry` instead of owing for ever.
///
/// MUTATION CHECK: treat an empty slot as "taken" in `settle_faces` → RED.
#[tokio::test]
async fn a_heading_request_cleared_by_zone_entry_completes_zone_entry() {
    let mut s = Session::new(flat());
    s.command("face", json!({"kind":"face","heading":90.0})).await;
    let mut gs = GameState::new();
    s.host.controller_slots.begin_zone_in(&mut gs); // the network owner's zone entry, first
    s.ticks(1);
    let done = s.completion("face").expect("completed, not owing");
    assert_eq!((&done["result"], &done["reason"]), (&json!("interrupted"), &json!("zone_entry")), "{done}");

    // The same with the host's zone fence straight after, as a real zone entry runs, and many
    // times over: no face is left owing, so the live limit stays free.
    for n in 0..70 {
        s.now = Instant::now();
        let id = format!("f{n}");
        s.command(&id, json!({"kind":"face","heading":90.0})).await;
        s.host.controller_slots.begin_zone_in(&mut gs);
        s.host.halt("zone_entry", None);
        assert_eq!(s.completion(&id).unwrap()["reason"], "zone_entry", "{id}");
    }
    assert!(s.host.faces.is_empty());
}

/// Opus finding 3: a fall that starts on one step and lands on the next, dropping more than
/// STEP_UP only at the landing, is a fall.
///
/// MUTATION CHECK: drop the landing clause `body.on_ground && drop(airborne_from)` → RED.
#[tokio::test]
async fn a_fall_measured_only_at_its_landing_counts() {
    let mut t = floor_between(0.0, -100.0, 5.0).to_vec();
    t.extend(floor_between(-2.5, 5.0, 100.0));
    let mut s = Session::new(map(t));
    s.host.body.as_mut().unwrap().teleport([4.5, 0.0, 0.0]);
    s.ticks(3);
    s.command("step-off", goto(15.0, 0.0, 10_000)).await;
    for _ in 0..3 {
        s.tick_dt(0.1);
    }
    let fell = s.host.goto.as_ref().map(|g| g.fell).or_else(|| s.ended("step-off").map(|d| d["fell"] == true));
    assert_eq!(fell, Some(true), "pos {:?}", s.pos());
}

/// MUTATION CHECK: compute the entity heading with the axes swapped, or track the entity → RED.
#[tokio::test]
async fn face_toward_an_entity_is_computed_once_at_the_claim() {
    let mut s = Session::new(flat());
    let me = s.pos();
    let missing = s.command("missing", json!({"kind":"face","entity_id":7})).await;
    assert_eq!((&missing["status"], &missing["reason"]), (&json!("refused"), &json!("entity_not_received")));
    s.gs.world.entities.insert(7, eqoxide_core::game_state::make_entity(7, "a_rat", me[0] + 10.0, me[1], 0.0, true));
    let r = s.command("rat", json!({"kind":"face","entity_id":7})).await;
    assert_eq!(r["evidence"]["heading"], 270.0, "east is 270 counter-clockwise from north");
    s.gs.world.entities.get_mut(&7).unwrap().y = me[1] + 10.0;
    s.ticks(5);
    assert_eq!(s.host.heading, 270.0, "no tracking");
}

/// MUTATION CHECK: drop the `moving` refusal → RED.
#[tokio::test]
async fn face_is_refused_while_moving() {
    let mut s = Session::new(flat());
    s.command("go", goto(80.0, 0.0, 10_000)).await;
    let r = s.command("face", json!({"kind":"face","heading":90.0})).await;
    assert_eq!((&r["status"], &r["reason"]), (&json!("refused"), &json!("moving")));
    s.command("stop", json!({"kind":"stop"})).await;
    s.command("walk", json!({"kind":"move_for","east":1,"north":0,"duration_ms":500})).await;
    let r = s.command("face2", json!({"kind":"face","heading":90.0})).await;
    assert_eq!(r["reason"], "moving");
}

/// A newer face, or movement starting while the update waits, supersedes it; a zone loss
/// interrupts it.
///
/// MUTATION CHECKS: drop `end_face` from the face dispatch or from `supersede_motion` → RED.
#[tokio::test]
async fn face_is_superseded_by_a_newer_face_or_movement() {
    let mut s = Session::new(flat());
    s.command("one", json!({"kind":"face","heading":90.0})).await;
    s.command("two", json!({"kind":"face","heading":180.0})).await;
    let done = s.completion("one").unwrap();
    assert_eq!((&done["result"], &done["by"]), (&json!("superseded"), &json!("two")));
    let request = s.host.controller_slots.controller_view.lock().unwrap().heading_request.clone();
    assert_eq!(request.unwrap().command.as_ref(), "two");
    s.command("walk", json!({"kind":"move_for","east":1,"north":0,"duration_ms":100})).await;
    let done = s.completion("two").unwrap();
    assert_eq!((&done["result"], &done["by"]), (&json!("superseded"), &json!("walk")));
    assert!(s.host.controller_slots.controller_view.lock().unwrap().heading_request.is_none());

    for (cause, want) in [("zone_entry", "zone_entry"), ("not_ready", "not_ready"), ("dead", "dead")] {
        let mut s = Session::new(flat());
        s.command("f", json!({"kind":"face","heading":90.0})).await;
        match cause {
            "zone_entry" => s.host.halt("zone_entry", None),
            "not_ready" => s.host.step(&s.gs, Some(&s.col), false, s.now, 0.02),
            _ => {
                s.gs.player_dead_since = Some(s.now);
                s.host.step(&s.gs, Some(&s.col), false, s.now, 0.02);
            }
        }
        let done = s.completion("f").unwrap_or_else(|| panic!("{cause}"));
        assert_eq!((&done["result"], &done["reason"]), (&json!("interrupted"), &json!(want)), "{cause}");
    }
}

// ---------------------------------------------------------------------------------------------
// jump
// ---------------------------------------------------------------------------------------------

/// MUTATION CHECKS: drop any jump refusal → RED; drop `jump` from the step's intent → RED (the
/// body never rises).
#[tokio::test]
async fn jump_needs_ground_no_water_and_standing_and_is_allowed_while_moving() {
    let mut s = Session::new(flat());
    s.gs.sitting = true;
    let r = s.command("sitting", json!({"kind":"jump"})).await;
    assert_eq!((&r["status"], &r["reason"]), (&json!("refused"), &json!("stand_before_moving")));
    s.gs.sitting = false;
    s.host.body.as_mut().unwrap().in_water = true;
    let r = s.command("wet", json!({"kind":"jump"})).await;
    assert_eq!((&r["status"], &r["reason"]), (&json!("refused"), &json!("in_water")));
    s.host.body.as_mut().unwrap().in_water = false;
    s.host.body.as_mut().unwrap().on_ground = false;
    let r = s.command("air", json!({"kind":"jump"})).await;
    assert_eq!((&r["status"], &r["reason"]), (&json!("refused"), &json!("not_grounded")));
    s.ticks(5);

    s.command("walk", json!({"kind":"move_for","east":1,"north":0,"duration_ms":2000})).await;
    let r = s.command("hop", json!({"kind":"jump"})).await;
    assert_eq!((&r["status"], &r["evidence"]), (&json!("applied_local"), &json!({"kind":"controller_jump"})));
    assert!(r.0.get("completion_pending").is_none() && r.0.get("completion").is_none(), "no completion");
    let ground = s.pos()[2];
    s.ticks(5);
    assert!(s.pos()[2] > ground + 1.0, "the controller jumped");
    assert!(s.host.motion.is_some(), "and the move ran on");
}

// ---------------------------------------------------------------------------------------------
// goto obstacle behaviour: the straight line through the controller's own collision
// ---------------------------------------------------------------------------------------------

/// A wall at an angle to the line is slid along: the body keeps gaining on the goal until the
/// wall's end of usefulness, then `blocked`.
#[tokio::test]
async fn goto_slides_along_a_wall() {
    let mut s = Session::new(walled());
    s.host.body.as_mut().unwrap().teleport([3.9, 0.0, 0.0]);
    s.ticks(10);
    s.command("slide", goto(20.0, 20.0, 10_000)).await;
    let done = s.until_completed("slide", 400);
    assert_eq!(done["result"], "blocked", "{done}");
    assert!(s.pos()[1] > 15.0, "it slid north along the wall: {:?}", s.pos());
    assert!(s.pos()[0] < 5.0, "and never through it");
}

/// A rise of up to STEP_UP is stepped onto.
#[tokio::test]
async fn goto_steps_up_a_low_step() {
    let mut t = floor_between(0.0, -100.0, 5.0).to_vec();
    t.extend(quad([5.0, -100.0, 0.0], [5.0, 100.0, 0.0], [5.0, 100.0, 1.5], [5.0, -100.0, 1.5]));
    t.extend(floor_between(1.5, 5.0, 100.0));
    let mut s = Session::new(map(t));
    s.command("step", goto(15.0, 0.0, 10_000)).await;
    let done = s.until_completed("step", 300);
    assert_eq!(done["result"], "arrived", "{done}");
    assert!((s.pos()[2] - 1.5).abs() < 0.1, "on the step: {:?}", s.pos());
}

/// A barrier taller than STEP_UP but low enough is auto-hopped, on the controller's cooldown.
///
/// MUTATION CHECK: drop `intent.hop = true` → RED (`blocked` at the fence).
#[tokio::test]
async fn goto_hops_a_low_fence() {
    let mut t = floor_between(0.0, -100.0, 100.0).to_vec();
    t.extend(quad([5.0, -100.0, 0.0], [5.0, 100.0, 0.0], [5.0, 100.0, 4.0], [5.0, -100.0, 4.0]));
    t.extend(quad([5.3, -100.0, 0.0], [5.3, 100.0, 0.0], [5.3, 100.0, 4.0], [5.3, -100.0, 4.0]));
    t.extend(quad([5.0, -100.0, 4.0], [5.3, -100.0, 4.0], [5.3, 100.0, 4.0], [5.0, 100.0, 4.0]));
    let mut s = Session::new(map(t));
    s.command("fence", goto(15.0, 0.0, 10_000)).await;
    let done = s.until_completed("fence", 400);
    assert_eq!(done["result"], "arrived", "{done}");
    assert!(s.pos()[0] > 13.0, "over the fence: {:?}", s.pos());
}

/// In water a goto moves with the controller's surface swim: it swims across at the swim plane
/// and hauls out onto a bank whose lip is within the swimming step-up, as a swimmer does.
///
/// MUTATION CHECK: drop `intent.want_swim = true` → RED (the floating body cannot mount the bank).
#[tokio::test]
async fn goto_swims_at_the_surface_and_hauls_out() {
    let mut t = floor_between(-40.0, -100.0, 4.0).to_vec();
    t.extend(floor_between(0.1, 4.0, 100.0));
    t.extend(quad([4.0, -100.0, -40.0], [4.0, 100.0, -40.0], [4.0, 100.0, 0.1], [4.0, -100.0, 0.1]));
    let mut col = map(t);
    col.set_water(Some(Arc::new(eqoxide_core::region_map::RegionMap::water_slab(-40.0, 0.0))));
    let mut s = Session::new(col);
    s.host.body.as_mut().unwrap().teleport([-20.0, 0.0, -2.0]);
    s.ticks(2);
    assert!(s.host.body.as_ref().unwrap().in_water, "fixture: afloat");
    s.command("swim", goto(15.0, 0.0, 20_000)).await;
    let done = s.until_completed("swim", 800);
    assert_eq!(done["result"], "arrived", "{done}");
    let body = s.host.body.as_ref().unwrap();
    assert!(body.on_ground && !body.in_water && (body.pos[2] - 0.1).abs() < 0.6,
        "out on the bank: {:?}", body.pos);
}

// ---------------------------------------------------------------------------------------------
// The airborne gate: no rest update in mid-air (coordination, PR #18 round 1)
// ---------------------------------------------------------------------------------------------

fn view_airborne(s: &Session) -> bool {
    s.host.controller_slots.controller_view.lock().unwrap().airborne
}

/// The host publishes the controller's airborne tracking, not "off the ground": a jump sets it
/// and the landing clears it, while a swimmer, off the ground, is not airborne.
///
/// MUTATION CHECK: publish `!body.on_ground` instead → RED at the swimmer.
#[tokio::test]
async fn the_view_carries_the_controllers_airborne_tracking() {
    let mut s = Session::new(flat());
    assert!(!view_airborne(&s), "grounded");
    s.command("hop", json!({"kind":"jump"})).await;
    s.ticks(3);
    assert!(view_airborne(&s), "jumping");
    s.ticks(40);
    assert!(!view_airborne(&s), "landed");

    let mut col = map(floor_between(-40.0, -100.0, 100.0).to_vec());
    col.set_water(Some(Arc::new(eqoxide_core::region_map::RegionMap::water_slab(-40.0, 0.0))));
    let mut s = Session::new(col);
    s.host.body.as_mut().unwrap().teleport([0.0, 0.0, -20.0]);
    s.ticks(20);
    let body = s.host.body.as_ref().unwrap();
    assert!(body.in_water && !body.on_ground, "fixture: swimming, off the ground");
    assert!(!view_airborne(&s), "a swimmer is not airborne, so its rest is still sent");
}

/// A goto that ends in mid-air waits for its rest from the landing: the 1 s runs from there.
/// Here no network owner sends it, so it completes 1 s after landing, not 1 s after the end.
///
/// MUTATION CHECK: drop the airborne extension in `poll_rest_waits` → RED.
#[tokio::test]
async fn a_goto_ending_in_the_air_waits_from_the_landing() {
    let mut s = Session::new(flat());
    s.command("hop", json!({"kind":"jump"})).await;
    s.ticks(2);
    s.command("air", goto(80.0, 0.0, 60)).await;
    s.ticks(3);
    assert!(s.ended("air").is_some_and(|d| d["result"] == "timeout"), "ended in the air");
    assert!(view_airborne(&s), "premise: still in the air");
    let mut landed_after = None;
    for tick in 1..200 {
        s.ticks(1);
        if landed_after.is_none() && !view_airborne(&s) {
            landed_after = Some(tick);
        }
        if s.completion("air").is_some() {
            let landed = landed_after.expect("landed first");
            assert!(tick - landed >= 49, "1 s after landing ({landed}), not after the end: {tick}");
            assert_eq!(s.completion("air").unwrap()["rest_update_missing"], "no_rest_within_1000_ms");
            return;
        }
    }
    panic!("never completed");
}

/// A stop in mid-air: the goto ends in that tick and its rest is owed on landing.
#[tokio::test]
async fn a_stop_in_the_air_defers_the_rest_to_the_landing() {
    let mut s = Session::new(flat());
    s.command("go", goto(80.0, 0.0, 10_000)).await;
    s.command("hop", json!({"kind":"jump"})).await;
    s.ticks(3);
    assert!(view_airborne(&s));
    s.command("halt", json!({"kind":"stop"})).await;
    assert!(s.host.goto.is_none(), "ended at once");
    s.ticks(60);
    assert!(s.completion("go").is_none(), "1 s from the end has passed, but not from the landing");
    let done = s.until_completed("go", 60);
    assert_eq!((&done["result"], &done["by"]), (&json!("stopped"), &json!("halt")));
}

/// A long fall: the wait follows the body down and completes 1 s after it lands (here with no
/// network owner, so without a rest). A 190-unit drop is about 2 s in the air.
#[tokio::test]
async fn a_long_fall_completes_one_second_after_landing() {
    let mut t = floor_between(0.0, -100.0, 5.0).to_vec();
    t.extend(floor_between(-190.0, 5.0, 100.0));
    let mut s = Session::new(map(t));
    s.command("drop", goto(12.0, 0.0, 10_000)).await;
    let (mut ended, mut landed) = (None, None);
    for tick in 0..400 {
        s.ticks(1);
        if ended.is_none() && s.ended("drop").is_some() {
            ended = Some(tick);
            assert!(view_airborne(&s), "it arrived in 2-D while falling: {:?}", s.pos());
        }
        if ended.is_some() && landed.is_none() && !view_airborne(&s) {
            landed = Some(tick);
        }
        if let Some(done) = s.completion("drop") {
            let (ended, landed) = (ended.unwrap(), landed.expect("landed before completing"));
            assert!(landed - ended > 60, "a long fall: {ended} → {landed}");
            assert!(tick - landed >= 49, "1 s after the landing: {landed} → {tick}");
            // `fell` covers the goto's own time: it arrived 1.7 units into the drop.
            assert_eq!((&done["result"], &done["fell"], &done["rest_update_missing"]),
                (&json!("arrived"), &json!(false), &json!("no_rest_within_1000_ms")), "{done}");
            return;
        }
    }
    panic!("never completed: {:?}", s.ended("drop"));
}

/// The wait follows an airborne body for at most 10 s from the end, then completes with
/// `rest_update_missing: "airborne_beyond_10000_ms"`. The body is held mid-jump by polling the
/// wait without stepping it.
///
/// MUTATION CHECK: drop the airborne limit → RED.
#[tokio::test]
async fn the_rest_wait_follows_an_airborne_body_for_at_most_ten_seconds() {
    let mut s = Session::new(flat());
    s.command("go", goto(80.0, 0.0, 30_000)).await;
    s.command("hop", json!({"kind":"jump"})).await;
    s.ticks(3);
    s.command("halt", json!({"kind":"stop"})).await;
    let stopped = s.now;
    for k in 1..=520u64 {
        s.host.poll_rest_waits(stopped + TICK * k as u32);
        if let Some(done) = s.completion("go") {
            assert!((499..=501).contains(&k), "at the 10 s limit: {k}");
            assert_eq!((&done["rest_update"], &done["rest_update_missing"]),
                (&Value::Null, &json!("airborne_beyond_10000_ms")), "{done}");
            return;
        }
    }
    panic!("never completed");
}

// ---------------------------------------------------------------------------------------------
// PR #18 round 1 (gpt-6.2-sol) findings
// ---------------------------------------------------------------------------------------------

/// Give the session a packet trace this test can write rows into, as the network owner would.
fn with_trace(s: &mut Session) -> eqoxide_net::packet_telemetry::SessionTrace {
    let trace = eqoxide_net::packet_telemetry::SessionTrace::new(s.host.control.started());
    s.host.control = s.host.control.clone().with_packet_trace(trace.clone());
    trace
}

/// Record one outbound `OP_ClientUpdate` row owned by `command`, as `send_position_update` does.
fn record_update(trace: &eqoxide_net::packet_telemetry::SessionTrace, command: &str, reason: &'static str, seq: u16) -> u64 {
    let buf = eqoxide_net::action_loop::encode_client_position_update(seq, 1, [0.0; 3], [0.0; 3], 0, 0);
    trace.capture_with_receive(eqoxide_net::packet_telemetry::Dir::Out, eqoxide_net::protocol::OP_CLIENT_UPDATE,
        &buf, None, Some(command.into()), Default::default(), Some(reason))
}

/// Every goto completion carries exactly these fields, plus its result's own.
fn assert_goto_fields(done: &Value, result: &str, own: &[&str]) {
    let mut want: Vec<&str> = vec!["at_ms", "corrections", "distance_2d", "dz", "elapsed_ms", "fell",
        "final_position", "rest_update", "result", "server_position"];
    want.extend_from_slice(own);
    want.sort_unstable();
    let mut got: Vec<&str> = done.as_object().unwrap().keys().map(String::as_str).collect();
    got.sort_unstable();
    assert_eq!(got, want, "{done}");
    assert_eq!(done["result"], result, "{done}");
    assert!(done["at_ms"].is_u64() && done["elapsed_ms"].is_u64() && done["corrections"].is_u64());
    assert!(done["distance_2d"].is_f64() && done["fell"].is_boolean());
    assert_eq!(done["final_position"].as_array().map(Vec::len), Some(3), "{done}");
}

/// Finding 8: every field of every goto result, with values checked against the body and state.
///
/// MUTATION CHECKS: drop any one field from `finish_goto` → RED.
#[tokio::test]
async fn every_goto_result_carries_every_field() {
    use eqoxide_core::game_state::{ServerPositionSource, ServerSelfPosition};
    let mut s = Session::new(flat());
    s.gs.world.new_zone_applied = true;
    s.gs.server_self_position = Some(ServerSelfPosition {
        pos: [1.0, 2.0, 3.0], heading: 90.0, source: ServerPositionSource::Correction, at: s.host.control.started() });
    s.command("a", goto(10.0, 0.0, 5000)).await;
    let done = s.until_completed("a", 200);
    assert_goto_fields(&done, "arrived", &["rest_update_missing"]);
    let pos = s.pos();
    assert_eq!(done["final_position"], json!(pos), "the body where it stopped");
    assert!((done["distance_2d"].as_f64().unwrap() - (10.0 - pos[0] as f64).hypot(pos[1] as f64)).abs() < 1e-3);
    assert_eq!(done["server_position"], json!({"position":[1.0,2.0,3.0],"heading":90.0,"source":"server_correction","at_ms":0}));
    assert!(done["elapsed_ms"].as_u64().unwrap() > 0);

    // Each part in a fresh session: the virtual clock must stay within the 2 s claim deadline.
    let mut s = Session::new(flat());
    let here = s.pos();
    s.command("z", json!({"kind":"goto","x":here[0] + 6.0,"y":here[1],"z":30.0,"timeout_ms":5000})).await;
    let done = s.until_completed("z", 200);
    assert_goto_fields(&done, "arrived_z_mismatch", &["rest_update_missing"]);
    assert!(done["dz"].is_f64());

    let mut s = Session::new(flat());
    s.command("t", goto(90.0, 0.0, 100)).await;
    assert_goto_fields(&s.until_completed("t", 100), "timeout", &["rest_update_missing"]);
    let mut s = Session::new(flat());
    s.command("s", goto(-90.0, 0.0, 10_000)).await;
    s.command("stop", json!({"kind":"stop"})).await;
    assert_goto_fields(&s.until_completed("s", 100), "stopped", &["by", "rest_update_missing"]);
    let mut s = Session::new(flat());
    s.command("p", goto(-90.0, 0.0, 10_000)).await;
    s.command("q", goto(-90.0, 0.0, 10_000)).await;
    assert_goto_fields(&s.completion("p").unwrap(), "superseded", &["by"]);
    s.host.halt("zone_entry", None);
    assert_goto_fields(&s.completion("q").unwrap(), "interrupted", &["reason"]);
    let here = s.pos();
    s.command("here", json!({"kind":"goto","x":here[0],"y":here[1],"timeout_ms":100})).await;
    assert_goto_fields(&s.completion("here").unwrap(), "arrived", &[]);

    let mut s = Session::new(walled());
    s.host.body.as_mut().unwrap().teleport([3.9, 0.0, 0.0]);
    s.ticks(10);
    s.command("b", goto(20.0, 0.0, 10_000)).await;
    assert_goto_fields(&s.until_completed("b", 200), "blocked", &["progress", "rest_update_missing"]);
}

/// Finding 5: a goto's completion names only a rest sent after its end, matched by owner and
/// trace order. A rest it owned from earlier (the stop flush at the wall) is not it.
///
/// MUTATION CHECK: accept an owned rest from before the end (`row.n > wait.after_n`) → RED.
#[tokio::test]
async fn only_a_rest_sent_after_the_end_is_named() {
    let mut s = Session::new(flat());
    let trace = with_trace(&mut s);
    s.command("go", goto(80.0, 0.0, 10_000)).await;
    s.ticks(3);
    let earlier = record_update(&trace, "go", "rest", 7);
    s.command("halt", json!({"kind":"stop"})).await;
    assert!(s.host.controller_slots.controller_view.lock().unwrap().rest_request.is_none(),
        "not published before the next step's view write");
    s.ticks(1);
    assert_eq!(s.host.controller_slots.controller_view.lock().unwrap().rest_request.as_ref().map(|r| r.command.as_ref()), Some("go"),
        "the end asks for a rest, published with that step");
    s.ticks(5);
    assert!(s.completion("go").is_none(), "the rest from before the end ({earlier}) is not named");
    let after = record_update(&trace, "go", "rest", 8);
    s.ticks(1);
    assert_eq!(s.completion("go").unwrap()["rest_update"], json!({"n": after, "seq": 8}));
}

/// Finding 2: a face the network owner took is not lost when a newer face replaces the slot; it
/// completes `heading_sent` when its packet appears.
///
/// MUTATION CHECK: forget earlier faces at a new face's dispatch → RED.
#[tokio::test]
async fn a_taken_face_survives_a_newer_face_and_completes_sent() {
    let mut s = Session::new(flat());
    let trace = with_trace(&mut s);
    s.command("one", json!({"kind":"face","heading":90.0})).await;
    s.host.controller_slots.controller_view.lock().unwrap().heading_request.as_mut().unwrap().taken = true;
    s.command("two", json!({"kind":"face","heading":180.0})).await;
    assert!(s.completion("one").is_none(), "taken, so not superseded");
    let n = record_update(&trace, "one", "heading", 3);
    s.ticks(1);
    assert_eq!(s.completion("one").unwrap(), json!({"result":"heading_sent","heading":90.0,
        "update":{"n":n,"seq":3},"at_ms":s.completion("one").unwrap()["at_ms"]}));
    assert!(s.completion("two").is_none(), "the newer face still waits for its own");
    let n2 = record_update(&trace, "two", "heading", 4);
    s.ticks(1);
    assert_eq!(s.completion("two").unwrap()["update"], json!({"n":n2,"seq":4}));
}

/// Finding 4: a death while the session stays ready sends the goto's stop. The goto ends
/// `interrupted` / `dead` at once; its completion waits for, and names, the rest. With the
/// session not ready, it completes at once with no rest.
///
/// MUTATION CHECK: drop the death branch in `step` (halt at once) → RED.
#[tokio::test]
async fn a_death_while_ready_names_the_gotos_stop() {
    let mut s = Session::new(flat());
    let trace = with_trace(&mut s);
    s.command("go", goto(80.0, 0.0, 10_000)).await;
    s.ticks(3);
    s.host.link_ready = true;
    s.gs.player_dead_since = Some(s.now);
    s.host.step(&s.gs, Some(&s.col), false, s.now, 0.02);
    assert!(s.host.goto.is_none(), "ended in the tick of the death");
    assert!(s.completion("go").is_none(), "waiting for its rest");
    let before = s.host.controller_slots.controller_view.lock().unwrap().step_seq;
    s.host.step(&s.gs, Some(&s.col), false, s.now, 0.02);
    assert!(s.host.controller_slots.controller_view.lock().unwrap().step_seq > before,
        "the body keeps stepping so the stop flush can see it rest");
    let n = record_update(&trace, "go", "rest", 9);
    s.host.step(&s.gs, Some(&s.col), false, s.now, 0.02);
    let done = s.completion("go").unwrap();
    assert_eq!((&done["result"], &done["reason"], &done["rest_update"]),
        (&json!("interrupted"), &json!("dead"), &json!({"n":n,"seq":9})), "{done}");
    let after = s.host.controller_slots.controller_view.lock().unwrap().step_seq;
    s.host.step(&s.gs, Some(&s.col), false, s.now, 0.02);
    assert_eq!(s.host.controller_slots.controller_view.lock().unwrap().step_seq, after,
        "and stops stepping once the rest is named");
}

/// Finding 6, as ruled in round 2: a `say "/camp"` that starts a camp interrupts a goto,
/// `interrupted` / `camp`, through the seat the network owner gives it (`gs.sitting`). It arms no
/// claim halt, so a `move_for` and the attack lease run on exactly as at 76e27a0.
///
/// MUTATION CHECKS: arm the claim halt for a toggle → RED (the move stops); read the seat as `sit`
/// regardless of the camp → RED.
#[tokio::test]
async fn a_camp_toggle_interrupts_a_goto_and_nothing_else() {
    let mut s = Session::new(flat());
    s.command("go", goto(80.0, 0.0, 10_000)).await;
    s.ticks(2);
    s.command("toggle", json!({"kind":"say","text":"/camp"})).await;
    assert!(s.host.halt_on_claim.is_none(), "a toggle arms no claim halt");
    s.gs.sitting = true; // the network owner seats the camping player
    s.ticks(1);
    let done = s.until_completed("go", 100);
    assert_eq!((&done["result"], &done["reason"]), (&json!("interrupted"), &json!("camp")), "{done}");

    let mut s = Session::new(flat());
    s.command("walk", json!({"kind":"move_for","east":1,"north":0,"duration_ms":1000})).await;
    s.host.attack_until = Some(s.now + Duration::from_millis(500));
    s.command("toggle", json!({"kind":"say","text":"/camp"})).await;
    s.gs.sitting = true;
    s.ticks(5);
    assert!(s.host.motion.is_some(), "the move runs on, as at 76e27a0");
    assert!(s.host.attack_until.is_some(), "and so does the attack lease");
}

/// PR #18 round 2: a sit the server applies (its OP_SpawnAppearance sets `gs.sitting`) interrupts
/// a goto with `sit`; a `move_for` walks on, as at 76e27a0.
///
/// MUTATION CHECK: drop the `gs.sitting` check → RED.
#[tokio::test]
async fn a_server_sit_interrupts_a_goto_but_not_a_move() {
    let mut s = Session::new(flat());
    s.command("go", goto(80.0, 0.0, 10_000)).await;
    s.ticks(2);
    s.gs.sitting = true;
    s.ticks(1);
    assert!(s.host.goto.is_none(), "ended in that tick");
    let done = s.until_completed("go", 100);
    assert_eq!((&done["result"], &done["reason"]), (&json!("interrupted"), &json!("sit")), "{done}");

    let mut s = Session::new(flat());
    s.command("walk", json!({"kind":"move_for","east":1,"north":0,"duration_ms":1000})).await;
    s.gs.sitting = true;
    s.ticks(5);
    assert!(s.host.motion.is_some(), "a move walks on while server-sat, as before");
}

/// Finding 7: host teardown completes every owing receipt: a goto, a move, a face, and a goto
/// still waiting for its rest.
///
/// MUTATION CHECK: drop `complete_owing` from `finish_session` → RED.
#[tokio::test]
async fn session_teardown_completes_every_owing_receipt() {
    let mut s = Session::new(flat());
    s.command("waiting", goto(80.0, 0.0, 10_000)).await;
    s.ticks(2);
    s.command("halt", json!({"kind":"stop"})).await;
    s.command("face", json!({"kind":"face","heading":90.0})).await;
    s.command("go", goto(-80.0, 0.0, 10_000)).await; // also supersedes the face and the wait
    s.ticks(2);
    s.host.finish_session(&s.gs.clone());
    for id in ["waiting", "face", "go"] {
        let receipt = s.host.control.command(id).unwrap();
        assert_eq!(receipt.completion_pending, Some(false), "{id}: {receipt:?}");
    }
    // Written by the host, with the goto's fields, not by the journal's bare backstop.
    assert_goto_fields(&s.completion("go").unwrap(), "interrupted", &["reason"]);
    assert_eq!(s.completion("go").unwrap()["reason"], "not_ready");

    let mut s = Session::new(flat());
    s.command("walk", json!({"kind":"move_for","east":1,"north":0,"duration_ms":2000})).await;
    s.host.finish_session(&s.gs.clone());
    assert_eq!(s.completion("walk").unwrap(), json!({"result":"interrupted","reason":"not_ready",
        "at_ms":s.completion("walk").unwrap()["at_ms"]}));
}

// ---------------------------------------------------------------------------------------------
// PR #18 round 2
// ---------------------------------------------------------------------------------------------

/// GPT High (race): a goto that ends on the step a jump starts asks for its rest in the same view
/// write that publishes the body airborne, never beside the previous step's grounded state.
///
/// MUTATION CHECK: write the request in `finish_goto` itself → RED (in
/// `only_a_rest_sent_after_the_end_is_named`, and here the request would precede the step).
#[tokio::test]
async fn a_rest_request_is_published_with_its_steps_airborne_state() {
    let mut s = Session::new(flat());
    s.command("hop", json!({"kind":"jump"})).await;
    s.command("short", goto(80.0, 0.0, 20)).await;
    assert!(s.host.controller_slots.controller_view.lock().unwrap().rest_request.is_none());
    s.ticks(1);
    assert!(s.ended("short").is_some(), "ended on its first step");
    let view = s.host.controller_slots.controller_view.lock().unwrap().clone();
    assert_eq!((view.rest_request.as_ref().map(|r| r.command.as_ref()), view.airborne), (Some("short"), true),
        "the request and the airborne state of the same step");
}

/// Opus F3: a correction against a wall after the goto is 1 s old restarts the window: it does
/// not end `blocked` sooner than 1 s after the correction.
///
/// MUTATION CHECK: drop `.filter(|(at, _)| *at <= start)` → RED.
#[tokio::test]
async fn a_correction_against_a_wall_waits_a_full_window() {
    let mut s = Session::new(walled());
    s.host.body.as_mut().unwrap().teleport([-40.0, 0.0, 0.0]);
    s.ticks(5);
    s.command("go", goto(20.0, 0.0, 10_000)).await;
    s.ticks(55); // 1.1 s, still gaining on the goal
    assert!(s.ended("go").is_none());
    *s.host.controller_slots.pos_correction.lock().unwrap() = Some([3.9, 0.0, 0.0]); // at the wall
    s.ticks(49);
    assert!(s.ended("go").is_none(), "less than 1 s after the correction: {:?}", s.ended("go"));
    s.ticks(3);
    let done = s.ended("go").expect("blocked a full window after the correction");
    assert_eq!(done["result"], "blocked");
    assert!(done["elapsed_ms"].as_u64().unwrap() >= 2100, "{done}");
}

/// Opus F4: a goto whose completion says no rest came withdraws its rest request, so no forced
/// rest follows it; a zone or readiness loss withdraws any request, waits or none.
///
/// MUTATION CHECKS: drop the withdrawal at the lapse → RED; drop the clear in
/// `abandon_rest_waits` → RED.
#[tokio::test]
async fn a_completed_goto_leaves_no_rest_request_behind() {
    let mut s = Session::new(flat());
    s.command("go", goto(80.0, 0.0, 10_000)).await;
    s.ticks(2);
    s.command("halt", json!({"kind":"stop"})).await;
    s.ticks(1);
    assert_eq!(s.host.controller_slots.controller_view.lock().unwrap().rest_request.as_ref().map(|r| r.command.as_ref()), Some("go"));
    let done = s.until_completed("go", 100);
    assert_eq!(done["rest_update_missing"], "no_rest_within_1000_ms");
    assert!(s.host.controller_slots.controller_view.lock().unwrap().rest_request.is_none(),
        "withdrawn with the completion");

    let mut s = Session::new(flat());
    s.host.controller_slots.controller_view.lock().unwrap().rest_request = Some(ipc::RestRequest { command: "stale".into(), step_seq: 0 });
    s.host.rest_request = Some("queued".into());
    s.host.halt("zone_entry", None);
    assert!(s.host.controller_slots.controller_view.lock().unwrap().rest_request.is_none());
    assert!(s.host.rest_request.is_none());
}
