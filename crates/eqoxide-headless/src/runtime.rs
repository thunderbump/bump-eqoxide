//! CPU host for the normal login/world/zone session and the shared physical controller.
use crate::{
    control::{AdmittedCommand, CommandStatus as Status, Control, GotoGoal, Operation},
    process::{Exit, Process, Status as ExitStatus, LOGOUT_DEADLINE},
    profile::Profile,
};
use eqoxide_command::{ClaimSlot, ClaimState, CommandState};
use eqoxide_core::{game_state::GameState, region_map::RegionMap};
use eqoxide_ipc as ipc;
use eqoxide_net::{
    action_loop::ActionLoopSlots,
    gameplay::{GameplayEnd, GameplayLifecycle, HeadlessLifecycle},
    login::LoginEnd,
};
use eqoxide_physics::{
    movement::{manual_wish, CharacterController, MoveIntent},
    zone_in::ZoneIn,
};
use eqoxide_zone_geometry::{
    collision::{Collision, SharedCollision},
    native_map::{NativeMap, NativeMapLimits},
};
use futures_util::FutureExt;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    io::Read,
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

struct Wiring {
    command: CommandState,
    controller: ipc::ControllerSlots,
    snapshot: ipc::GameStateSnapshot,
    health: ipc::NetHealthShared,
    slots: ActionLoopSlots,
    lifecycle: GameplayLifecycle,
    collision: SharedCollision,
}
impl Wiring {
    fn new(maps_dir: std::path::PathBuf) -> Self {
        let merchant = ipc::MerchantSlots::default();
        let inventory = ipc::InventorySlots::default();
        let interact = ipc::InteractSlots::default();
        let quest = ipc::QuestSlots::default();
        let group = ipc::GroupSlots::default();
        let guild = ipc::GuildSlots::default();
        let trainer = ipc::TrainerSlots::default();
        let social = ipc::SocialSlots::default();
        let chat = ipc::ChatSlots::default();
        let life = ipc::LifecycleSlots::default();
        let controller = ipc::ControllerSlots::default();
        let command = CommandState::new(
            ipc::CombatSlots::default(),
            merchant.clone(),
            inventory.clone(),
            interact.clone(),
            quest.clone(),
            group.clone(),
            guild.clone(),
            trainer,
            social.clone(),
            chat.clone(),
            life.clone(),
        );
        let snapshot = Arc::new(arc_swap::ArcSwap::from_pointee(GameState::new()));
        let health = Arc::new(Mutex::new(ipc::NetHealth::default()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let collision = Arc::new(std::sync::RwLock::new(None));
        let slots = ActionLoopSlots {
            world: Default::default(),
            quest,
            group_slots: group,
            command: command.clone(),
            social,
            merchant_slots: merchant,
            inventory_slots: inventory,
            interact,
            chat,
            controller: controller.clone(),
            guild_slots: guild,
            collision: collision.clone(),
            maps_dir,
        };
        let lifecycle = GameplayLifecycle {
            shutdown: shutdown.clone(),
            camp: life.camp,
            camp_until: life.camp_until,
            respawn: life.respawn,
            game_state_snapshot: snapshot.clone(),
            net_health: health.clone(),
        };
        Self {
            command,
            controller,
            snapshot,
            health,
            slots,
            lifecycle,
            collision,
        }
    }
}

/// Deadline lives in the physics owner. No HTTP retry, poll, or slow transaction renews it.
struct Motion {
    id: Arc<str>,
    wish: [f32; 2],
    until: Instant,
}

/// `blocked` looks back over this much physics time (central-6ly1.4). A constant, not a field.
const GOTO_BLOCKED_WINDOW_US: u64 = 1_000_000;
/// ... and ends the goto when the 2-D distance to the goal fell by less than this over it.
const GOTO_BLOCKED_MIN_PROGRESS: f32 = 0.5;
/// Each physics step counts at most this much toward a goto's time (design A7).
const GOTO_MAX_STEP_SECS: f32 = 0.05;
/// How long a finished goto waits for the network owner's rest update before completing without.
/// The clock restarts on every step the body is airborne, so it runs from the landing: no rest is
/// sent in mid-air. An ordinary jump (31 u/s up, gravity 120 u/s²) is airborne for 0.52 s.
const REST_UPDATE_WAIT: Duration = Duration::from_millis(1000);
/// The longest a rest wait follows an airborne body before completing without a rest update: a
/// fall this long (from about 1 200 units at the 128 u/s terminal speed) is treated as lost.
const REST_UPDATE_AIRBORNE_LIMIT: Duration = Duration::from_millis(10_000);
/// How long a `face` heading update waits, in total, while a correction is unadopted.
const FACE_CORRECTION_WAIT: Duration = Duration::from_millis(2000);
/// How long a `face` heading update waits for anything else that holds it: a motion's stop flush
/// still owed, or an airborne body (no zero-delta update is sent in mid-air).
const FACE_HELD_LIMIT: Duration = Duration::from_millis(10_000);
/// How long a heading update the network owner took may take to appear in the packet trace. It
/// is recorded in the same network tick, so this only bounds a failure.
const FACE_RECORD_LIMIT: Duration = Duration::from_millis(1000);

/// A running `goto` (central-6ly1.4): a straight line to the goal through the controller's own
/// movement and collision, timed in physics time.
struct Goto {
    id: Arc<str>,
    goal: GotoGoal,
    /// Physics time since the claim, each step clamped to `GOTO_MAX_STEP_SECS`.
    elapsed_us: u64,
    /// `(elapsed_us, 2-D distance)` samples for the `blocked` window. A server correction
    /// restarts it from the corrected position.
    history: VecDeque<(u64, f32)>,
    corrections: u32,
    fell: bool,
}

impl Goto {
    fn measure(goal: &GotoGoal, pos: [f32; 3]) -> (f32, Option<f32>) {
        let distance = (goal.x - pos[0]).hypot(goal.y - pos[1]);
        (distance, goal.z.map(|z| pos[2] - z))
    }

    /// The four per-step rules, in their order: `arrived`, `arrived_z_mismatch`, `blocked`,
    /// `timeout`. `None` while the goto runs on.
    fn evaluate(&mut self, distance: f32, dz: Option<f32>) -> Option<(&'static str, serde_json::Map<String, Value>)> {
        let mut extra = serde_json::Map::new();
        if distance <= self.goal.tolerance {
            let z_ok = dz.is_none_or(|dz| dz.abs() <= self.goal.z_tolerance);
            return Some((if z_ok { "arrived" } else { "arrived_z_mismatch" }, extra));
        }
        if self.elapsed_us >= GOTO_BLOCKED_WINDOW_US {
            let start = self.elapsed_us - GOTO_BLOCKED_WINDOW_US;
            while self.history.len() >= 2 && self.history[1].0 <= start {
                self.history.pop_front();
            }
            if let Some(&(_, then)) = self.history.front().filter(|(at, _)| *at <= start) {
                let progress = then - distance;
                if progress < GOTO_BLOCKED_MIN_PROGRESS {
                    extra.insert("progress".into(), json!(progress));
                    return Some(("blocked", extra));
                }
            }
        }
        if self.elapsed_us >= self.goal.timeout_ms.saturating_mul(1000) {
            return Some(("timeout", extra));
        }
        None
    }
}

/// A finished goto waiting for its rest update to reach the transport, so the completion can name
/// it (central-6ly1.4).
struct RestWait {
    id: Arc<str>,
    completion: serde_json::Map<String, Value>,
    /// The newest owned position update when the goto ended: the rest is the first after it.
    after_n: u64,
    deadline: Instant,
    /// The end of any wait for a landing: `REST_UPDATE_AIRBORNE_LIMIT` after the goto ended.
    airborne_limit: Instant,
}

/// A `face` whose heading update has not been seen on the wire yet (central-6ly1.4).
struct FaceWait {
    id: Arc<str>,
    heading: f32,
    /// Time spent queued while a correction was unadopted, and when that was last measured.
    correction_wait: Duration,
    measured_at: Instant,
    /// `FACE_HELD_LIMIT` after the claim.
    held_limit: Instant,
    /// When the host first saw the network owner's take: it will be sent, so only
    /// `FACE_RECORD_LIMIT` can end it now.
    taken_at: Option<Instant>,
}
struct Host {
    control: Control,
    command: CommandState,
    controller_slots: ipc::ControllerSlots,
    body: Option<CharacterController>,
    zone_in: ZoneIn,
    epoch: u64,
    heading: f32,
    motion: Option<Motion>,
    ending_motion: Option<Arc<str>>,
    attack_until: Option<Instant>,
    attack_start: Option<Arc<ClaimSlot>>,
    /// An explicit off replaces the lease only after the network owner claims it.
    attack_off_claim: Option<Arc<ClaimSlot>>,
    halt_on_claim: Option<(Arc<ClaimSlot>, &'static str)>,
    action_ids: HashMap<u64, String>,
    inventory_revision: u64,
    merchant_revision: u64,
    inventory_value: Value,
    merchant_value: Value,
    last_event: u64,
    last_echo: u64,
    completions: Completions,
    /// The last `CombatRecord::id` and death instant published as events (central-6ly1.8).
    last_combat: u64,
    last_death_count: u32,
    /// The self position in the last published state: every range check measures from this, so a
    /// script reading state sees the same distances the host decides with (central-6ly1.8).
    published_position: Option<[f32; 3]>,
    /// central-6ly1.4: the running goto, finished gotos waiting for their rest update, the face
    /// waiting for its heading update, and a jump for the next physics step.
    goto: Option<Goto>,
    rest_waits: Vec<RestWait>,
    /// Every face whose heading update has not been seen in the trace, oldest first. Only the last
    /// can still be queued; earlier ones were taken by the network owner before a newer face.
    faces: Vec<FaceWait>,
    jump: bool,
    /// A finished goto's rest request, published with the next step's view write.
    rest_request: Option<Arc<str>>,
    /// The session itself is ready (zone, link, geometry), whatever death says: a death while it
    /// is still sends the running goto's stop.
    link_ready: bool,
    /// What the last step saw, for completions written outside it (`halt`).
    dead_seen: bool,
    server_position: Value,
}
impl Host {
    /// The command whose position updates the controller is producing now: a move or a goto.
    fn active_motion(&self) -> Option<&Arc<str>> {
        self.motion.as_ref().map(|m| &m.id).or(self.goto.as_ref().map(|g| &g.id))
    }

    fn complete(&self, id: &str, completion: Value) {
        let _ = self.control.complete(id, completion);
    }

    /// The reason an interrupted move, goto or face reports for a halt cause.
    fn interruption(&self, cause: &str) -> &'static str {
        match cause {
            "zone_entry" => "zone_entry",
            "sit" => "sit",
            "camp" => "camp",
            _ if self.dead_seen => "dead",
            _ => "not_ready",
        }
    }

    fn observe(&mut self, gs: &GameState) {
        self.dead_seen = player_dead(gs);
        self.server_position = server_position_json(gs, self.control.started());
    }

    /// End a goto with `result`. `wait_rest` keeps the receipt owing until the network owner's
    /// rest update after this end is in the packet trace (or the wait lapses), sent by the
    /// existing stop flush, or, when that owes none, by a rest request; otherwise the completion
    /// is written now with `rest_update: null`.
    fn finish_goto(
        &mut self,
        goto: Goto,
        result: &str,
        extra: serde_json::Map<String, Value>,
        now: Instant,
        wait_rest: bool,
    ) {
        let pos = self.body.as_ref().map(|body| body.pos).unwrap_or([f32::NAN; 3]);
        let (distance, dz) = Goto::measure(&goto.goal, pos);
        let mut completion = serde_json::Map::new();
        completion.insert("result".into(), json!(result));
        completion.insert("final_position".into(), json!(pos));
        completion.insert("distance_2d".into(), json!(distance));
        completion.insert("dz".into(), json!(dz));
        completion.insert("elapsed_ms".into(), json!(goto.elapsed_us / 1000));
        completion.insert("corrections".into(), json!(goto.corrections));
        completion.insert("fell".into(), json!(goto.fell));
        completion.insert("server_position".into(), self.server_position.clone());
        completion.extend(extra);
        if !wait_rest {
            completion.insert("rest_update".into(), Value::Null);
            self.complete(&goto.id, Value::Object(completion));
            return;
        }
        self.ending_motion = Some(goto.id.clone());
        // Only a rest sent after this end names it: the first owned rest after the newest owned
        // update now, matched by owner and trace order, never by position.
        let after_n = self.control.owned_position_updates(&goto.id).last().map_or(0, |row| row.n);
        // Published with the next physics step's position and airborne state, in the same view
        // write, so the network owner never sees the request beside an older step's state.
        self.rest_request = Some(goto.id.clone());
        self.rest_waits.push(RestWait {
            after_n,
            id: goto.id,
            completion,
            deadline: now + REST_UPDATE_WAIT,
            airborne_limit: now + REST_UPDATE_AIRBORNE_LIMIT,
        });
    }

    /// Write every waiting goto completion whose rest update is now in the trace, or whose wait
    /// lapsed.
    fn poll_rest_waits(&mut self, now: Instant) {
        let airborne = self.body.as_ref().is_some_and(|body| body.airborne_start_z().is_some());
        for mut wait in std::mem::take(&mut self.rest_waits) {
            let rest = self.owned_rest_after(&wait);
            if airborne {
                // The rest is owed on landing: the 1 s runs from there, within the airborne limit.
                wait.deadline = wait.deadline.max((now + REST_UPDATE_WAIT).min(wait.airborne_limit));
            }
            if let Some(update) = rest {
                wait.completion.insert("rest_update".into(), update);
            } else if airborne && now >= wait.airborne_limit {
                wait.completion.insert("rest_update".into(), Value::Null);
                wait.completion.insert("rest_update_missing".into(), json!("airborne_beyond_10000_ms"));
            } else if now >= wait.deadline {
                wait.completion.insert("rest_update".into(), Value::Null);
                wait.completion.insert("rest_update_missing".into(), json!("no_rest_within_1000_ms"));
            } else {
                self.rest_waits.push(wait);
                continue;
            }
            // The completion is written: no forced rest may follow for it.
            self.withdraw_rest_request(&wait.id);
            self.complete(&wait.id, Value::Object(wait.completion));
        }
    }

    /// Withdraw a goto's rest request, queued or published, once its completion is written.
    fn withdraw_rest_request(&mut self, id: &Arc<str>) {
        if self.rest_request.as_ref() == Some(id) {
            self.rest_request = None;
        }
        let mut view = self.controller_slots.controller_view.lock().unwrap();
        if view.rest_request.as_ref().is_some_and(|request| &request.command == id) {
            view.rest_request = None;
        }
    }

    /// `{n, seq}` of the first rest owned by the waiting goto after its end, if sent.
    fn owned_rest_after(&self, wait: &RestWait) -> Option<Value> {
        self.control.owned_position_updates(&wait.id).into_iter()
            .find(|row| row.n > wait.after_n && matches!(row.reason.as_deref(), Some("rest" | "rest_requested")))
            .map(|row| json!({"n": row.n, "seq": row.seq}))
    }

    /// Cut every rest wait short with `missing` as the reason no rest is named, after a last look
    /// at the trace. `superseded_by` names a movement command that started before the rest went
    /// out, which keeps the body moving, so no stop reaches the wire.
    fn abandon_rest_waits(&mut self, missing: &'static str, superseded_by: Option<&str>) {
        // No wait is left to name a rest, so no requested rest may be sent, queued or published.
        self.rest_request = None;
        self.controller_slots.controller_view.lock().unwrap().rest_request = None;
        if self.rest_waits.is_empty() {
            return;
        }
        for mut wait in std::mem::take(&mut self.rest_waits) {
            match self.owned_rest_after(&wait) {
                Some(update) => {
                    wait.completion.insert("rest_update".into(), update);
                }
                None => {
                    wait.completion.insert("rest_update".into(), Value::Null);
                    wait.completion.insert("rest_update_missing".into(), json!(missing));
                    if let Some(by) = superseded_by {
                        wait.completion.insert("superseded_by".into(), json!(by));
                    }
                }
            }
            self.complete(&wait.id, Value::Object(wait.completion));
        }
    }

    /// Settle every face. `heading_sent` once its owned update is in the trace. While its request
    /// is still queued: `end` withdraws it; 2 s queued behind an unadopted correction ends it
    /// `correction_pending`; 10 s held for anything else (a stop flush owed, an airborne body) ends
    /// it `held_beyond_10000_ms`. A request gone from the slot that was never seen taken was cleared
    /// unsent by zone entry: `zone_entry`. A taken request is sent: it waits for its packet, at most
    /// 1 s, then `update_not_recorded`.
    fn settle_faces(&mut self, now: Instant, end: Option<&Value>) {
        for mut face in std::mem::take(&mut self.faces) {
            let sent = self.control.owned_position_updates(&face.id).into_iter()
                .find(|row| row.reason.as_deref() == Some("heading"));
            let mut view = self.controller_slots.controller_view.lock().unwrap();
            let ours = view.heading_request.as_ref().filter(|request| request.command == face.id).cloned();
            if let Some(row) = sent {
                if ours.is_some() {
                    view.heading_request = None;
                }
                drop(view);
                self.complete(&face.id, json!({"result":"heading_sent","heading":face.heading,
                    "update":{"n":row.n,"seq":row.seq}}));
                continue;
            }
            let interrupted = |reason: &str| Some(json!({"result":"interrupted","reason":reason}));
            let completion = match ours {
                Some(request) if request.taken || face.taken_at.is_some() => {
                    let taken_at = *face.taken_at.get_or_insert(now);
                    if now >= taken_at + FACE_RECORD_LIMIT { interrupted("update_not_recorded") } else { None }
                }
                Some(_) => {
                    if view.correction_adopted != view.correction_issued {
                        face.correction_wait += now.saturating_duration_since(face.measured_at);
                    }
                    face.measured_at = now;
                    let completion = end.cloned()
                        .or_else(|| (face.correction_wait >= FACE_CORRECTION_WAIT).then(|| interrupted("correction_pending")).flatten())
                        .or_else(|| (now >= face.held_limit).then(|| interrupted("held_beyond_10000_ms")).flatten());
                    if completion.is_some() {
                        view.heading_request = None;
                    }
                    completion
                }
                // Not in the slot and never seen taken: zone entry cleared it unsent.
                None if face.taken_at.is_none() => interrupted("zone_entry"),
                None => {
                    let taken_at = face.taken_at.expect("matched above");
                    if now >= taken_at + FACE_RECORD_LIMIT { interrupted("update_not_recorded") } else { None }
                }
            };
            drop(view);
            match completion {
                Some(completion) => self.complete(&face.id, completion),
                None => self.faces.push(face),
            }
        }
    }

    /// A new movement command supersedes the running move or goto, a goto still waiting for its
    /// stop's rest (the new motion keeps the body moving, so that rest never goes out), and a face
    /// still waiting for its heading update (central-6ly1.4).
    fn supersede_motion(&mut self, by: &str, now: Instant) {
        if let Some(motion) = self.motion.take() {
            self.complete(&motion.id, json!({"result":"superseded","by":by}));
        }
        if let Some(goto) = self.goto.take() {
            let mut extra = serde_json::Map::new();
            extra.insert("by".into(), json!(by));
            self.finish_goto(goto, "superseded", extra, now, false);
        }
        if !self.rest_waits.is_empty() {
            self.abandon_rest_waits("superseded", Some(by));
            self.ending_motion = None;
        }
        self.settle_faces(now, Some(&json!({"result":"superseded","by":by})));
    }

    /// Every receipt still owing a completion completes now: the session is ending, or the host
    /// lost the zone or readiness. Moves and gotos end `interrupted` with `reason`; rest waits name
    /// `reason` as the missing rest's cause; queued faces end `interrupted`.
    fn complete_owing(&mut self, reason: &'static str, now: Instant) {
        if let Some(motion) = self.motion.take() {
            self.complete(&motion.id, json!({"result":"interrupted","reason":reason}));
        }
        if let Some(goto) = self.goto.take() {
            let mut extra = serde_json::Map::new();
            extra.insert("reason".into(), json!(reason));
            self.finish_goto(goto, "interrupted", extra, now, false);
        }
        self.abandon_rest_waits(reason, None);
        self.settle_faces(now, Some(&json!({"result":"interrupted","reason":reason})));
        // A face its network owner took but never recorded is not coming now.
        for face in std::mem::take(&mut self.faces) {
            self.complete(&face.id, json!({"result":"interrupted","reason":reason}));
        }
    }

    fn apply_completion(&mut self, done: Completion) {
        if done.parcel_buy_ambiguous {
            let _ = self.control.publish_parcel_buy_ambiguous(&done.id);
        } else {
            let _ = self.control.publish_outcome_with_detail(&done.id, done.status, done.reason, done.detail, done.evidence);
        }
    }

    fn publish_state(&self, state: Value) -> Result<(), String> {
        self.control.publish_state(self.epoch, state)
    }

    fn drain_completions(&mut self) -> bool {
        let mut applied = false;
        while let Ok(done) = self.completions.1.try_recv() {
            self.apply_completion(done);
            applied = true;
        }
        applied
    }
    /// Publish how each explicit `attack_off` ended: `applied_local` once its packet reached the
    /// transport, or `refused` with `stale_zone_epoch_before_dispatch` when its zone ended first
    /// and nothing was sent. Runs before the zone fence, which would otherwise end a queued off as
    /// `unknown` even though no packet can follow.
    fn settle_attack_offs(&self, gs: &GameState) {
        let abandon = if gs.zone_epoch != self.epoch {
            eqoxide_command::Abandon::OtherZones(gs.zone_epoch)
        } else {
            eqoxide_command::Abandon::None
        };
        self.publish_attack_offs(abandon);
    }
    /// No network owner will drain again: publish what it already settled, end every explicit off
    /// still queued as not sent, fence the rest, and close admission. Repeated calls are harmless.
    fn finish_session(&mut self, gs: &GameState) {
        if std::panic::catch_unwind(AssertUnwindSafe(|| {
            self.settle_attack_offs(gs);
            self.abandon_attack_offs();
        })).is_err() {
            tracing::error!("could not recover attack-off evidence during session teardown");
        }
        // No step will run again: every owed completion is written before the session ends.
        if std::panic::catch_unwind(AssertUnwindSafe(|| self.complete_owing("not_ready", Instant::now()))).is_err() {
            tracing::error!("could not write owed completions during session teardown");
        }
        self.control.end_session("not_ready");
    }
    /// The session has ended: every explicit off still queued will never be sent.
    fn abandon_attack_offs(&self) {
        self.publish_attack_offs(eqoxide_command::Abandon::All);
    }
    fn publish_attack_offs(&self, abandon: eqoxide_command::Abandon) {
        use eqoxide_ipc::AttackOffOutcome;
        for settled in self.command.take_attack_off_settlements(abandon) {
            let not_sent = Some(crate::control::attack_off_not_sent());
            match settled.outcome {
                // Queued into the reliable window, which retransmits it until acknowledged (design
                // A2.1 `sent`); the trace row's ack fields show acknowledgement.
                AttackOffOutcome::Sent => self.outcome(&settled.command, Status::AppliedLocal, None,
                    Some(json!({"kind":"attack_off_sent","server_confirmed":false}))),
                AttackOffOutcome::ZoneEnded => self.outcome(&settled.command, Status::Refused,
                    Some("stale_zone_epoch_before_dispatch"), not_sent),
                AttackOffOutcome::SessionEnded => self.outcome(&settled.command, Status::Refused,
                    Some("not_ready"), not_sent),
            }
        }
    }
    fn outcome(&self, id: &str, status: Status, reason: Option<&str>, evidence: Option<Value>) {
        let _ = self
            .control
            .publish_outcome(id, status, reason.map(str::to_owned), evidence);
    }
    fn halt(&mut self, reason: &str, command: Option<&str>) {
        self.halt_inner(reason, command, false);
    }
    /// `keep_rest` leaves a death's goto stop flush running: its ending command, its window and
    /// its rest wait stay, so the rest still goes out while the link is ready.
    fn halt_inner(&mut self, reason: &str, command: Option<&str>, keep_rest: bool) {
        let motion = self.motion.take();
        let goto = self.goto.take();
        let ending = if keep_rest { None } else { self.ending_motion.take() };
        if motion.is_some() || goto.is_some() || ending.is_some() {
            let mut view = self.controller_slots.controller_view.lock().unwrap();
            view.active_motion_command = None;
            if !keep_rest {
                view.position_commands = ipc::PositionCommands::None;
            }
        }
        // A zone or readiness loss sends no rest: every completion is written now (A2.6).
        let interrupted = self.interruption(reason);
        if let Some(motion) = &motion {
            self.control
                .publish_event(json!({"kind":"motion_stopped","id":motion.id.as_ref(),"reason":reason}));
        }
        self.motion = motion;
        self.goto = goto;
        if keep_rest {
            if let Some(motion) = self.motion.take() {
                self.complete(&motion.id, json!({"result":"interrupted","reason":interrupted}));
            }
            self.settle_faces(Instant::now(), Some(&json!({"result":"interrupted","reason":interrupted})));
        } else {
            self.complete_owing(interrupted, Instant::now());
        }
        self.jump = false;
        self.attack_until = None;
        self.attack_start = None;
        self.halt_on_claim = None;
        self.attack_off_claim = None;
        // LAST-WINS: safety off must replace an attack still waiting in the net mailbox.
        self.command.overwrite_attack_off(command);
    }
    fn step(
        &mut self,
        gs: &GameState,
        col: Option<&Collision>,
        ready: bool,
        now: Instant,
        dt: f32,
    ) {
        self.observe(gs);
        if !ready {
            self.command.actions().fence_loot(if player_dead(gs) { "dead" } else { "not_ready" });
            // A death while the session is still ready sends the running goto's stop: it ends
            // `interrupted` / `dead` now, and the body keeps stepping, with no wish, until its
            // rest is in the trace (or the wait lapses). Any other readiness loss sends nothing.
            if self.dead_seen && self.link_ready {
                if let Some(goto) = self.goto.take() {
                    let mut extra = serde_json::Map::new();
                    extra.insert("reason".into(), json!("dead"));
                    self.finish_goto(goto, "interrupted", extra, now, true);
                }
                self.poll_rest_waits(now);
            }
            if self.dead_seen && self.link_ready && !self.rest_waits.is_empty() {
                self.halt_inner("not_ready", None, true);
            } else {
                self.halt("not_ready", None);
                return;
            }
        } else {
            // Completions whose evidence reached the trace since the last step.
            self.poll_rest_waits(now);
            self.settle_faces(now, None);
        }
        if let Some((claim, reason)) = self.halt_on_claim.take() {
            let (state, packets) = claim.progress();
            match state {
                ClaimState::Unclaimed | ClaimState::Claimed => self.halt_on_claim = Some((claim, reason)),
                ClaimState::Cancelled(_) => {}
                ClaimState::Done if packets.is_empty() => {}
                _ => {
                    let interrupted = self.interruption(reason);
                    if let Some(motion) = self.motion.take() {
                        self.control.publish_event(json!({"kind":"motion_stopped","id":motion.id.as_ref(),"reason":reason}));
                        self.complete(&motion.id, json!({"result":"interrupted","reason":interrupted}));
                        self.ending_motion = Some(motion.id);
                    }
                    if let Some(goto) = self.goto.take() {
                        let mut extra = serde_json::Map::new();
                        extra.insert("reason".into(), json!(interrupted));
                        self.finish_goto(goto, "interrupted", extra, now, true);
                    }
                    self.attack_until = None;
                    self.attack_start = None;
                }
            }
        }
        // A goto ends when the player sits by any path: a sit the server applied (its
        // OP_SpawnAppearance), a camp start (explicit or `say "/camp"`, which the network owner
        // seats), or a local sit. `move_for` is unchanged: as at 76e27a0, it walks on while seated
        // unless a tracked sit or camp claim halts it.
        if gs.sitting {
            if let Some(goto) = self.goto.take() {
                let reason = if self.control.lifecycle_live() { "camp" } else { "sit" };
                let mut extra = serde_json::Map::new();
                extra.insert("reason".into(), json!(reason));
                self.finish_goto(goto, "interrupted", extra, now, true);
            }
        }
        if self.motion.as_ref().is_some_and(|m| now >= m.until) {
            let motion = self.motion.take().unwrap();
            self.control
                .publish_event(json!({"kind":"motion_expired","id":motion.id.as_ref()}));
            self.complete(&motion.id, json!({"result":"expired"}));
            self.ending_motion = Some(motion.id);
        }
        if let Some(claim) = self.attack_off_claim.take() {
            match claim.progress().0 {
                ClaimState::Unclaimed => self.attack_off_claim = Some(claim),
                ClaimState::Cancelled(_) => {}
                _ => {
                    self.attack_until = None;
                    self.attack_start = None;
                }
            }
        }
        if self.attack_start.as_ref().is_some_and(|claim| matches!(claim.progress().0, ClaimState::Cancelled(_))) {
            self.attack_until = None;
            self.attack_start = None;
        }
        if self.attack_until.is_some_and(|until| now >= until) {
            self.attack_until = None;
            self.attack_start = None;
            self.command.overwrite_attack_off(None); // LAST-WINS: lease expiry
            self.control
                .publish_event(json!({"kind":"attack_lease_expired"}));
        }
        let Some(body) = self.body.as_mut() else {
            return;
        };
        // Take the correction under the view lock, the same order the net streamer writes it in,
        // so the issue count read here is the one that belongs to this correction.
        let taken = {
            let view = self.controller_slots.controller_view.lock().unwrap();
            let correction = self.controller_slots.pos_correction.lock().unwrap().take();
            correction.map(|pos| (pos, view.correction_issued))
        };
        if let Some((correction, _)) = taken {
            body.teleport(correction);
            // A goto steers on from the corrected position; the blocked window restarts there.
            if let Some(goto) = self.goto.as_mut() {
                goto.corrections += 1;
                goto.history.clear();
                goto.history.push_back((goto.elapsed_us, Goto::measure(&goto.goal, body.pos).0));
            }
        }
        self.zone_in.on_frame(
            body,
            &gs.world.zone_name,
            false,
            true,
            col,
            gs.world.zone_underworld,
        );
        let stepped = col.is_some();
        let mut goto_end = None;
        if let Some(col) = col {
            let wish = self.motion.as_ref().map(|m| m.wish).unwrap_or([0.0, 0.0]);
            let mut intent = MoveIntent {
                wish_dir: wish,
                speed: eqoxide_physics::movement::DEFAULT_MOVE_SPEED,
                jump: std::mem::take(&mut self.jump),
                ..Default::default()
            };
            if let Some(goto) = self.goto.as_ref() {
                // Straight at the goal in 2-D, heading with it, through the controller's own
                // collision: slide, step-up, auto-hop on its cooldown, and surface swim in water.
                let to = [goto.goal.x - body.pos[0], goto.goal.y - body.pos[1]];
                let distance = to[0].hypot(to[1]);
                if distance > 1e-4 {
                    intent.wish_dir = [to[0] / distance, to[1] / distance];
                    // The controller normalises the wish, so the last step is shortened through
                    // its speed: the body stops on the goal instead of overshooting it.
                    if dt > 0.0 && intent.speed * dt > distance {
                        intent.speed = distance / dt;
                    }
                    self.heading = eqoxide_core::coord::eq_heading(intent.wish_dir[0], intent.wish_dir[1]);
                }
                intent.hop = true;
                intent.want_swim = true;
            }
            body.set_underworld(gs.world.zone_underworld);
            body.set_levitating(gs.player_levitating());
            let airborne_from = body.airborne_start_z();
            body.step(intent, dt, col);
            if let Some(goto) = self.goto.as_mut() {
                goto.elapsed_us += (dt.clamp(0.0, GOTO_MAX_STEP_SECS) * 1e6).round() as u64;
                // Fell: the body dropped more than STEP_UP below where its airborne stretch began,
                // in the air or on the landing this step ended.
                let drop = |start: Option<f32>| start.is_some_and(|start| start - body.pos[2] > eqoxide_physics::movement::STEP_UP);
                if drop(body.airborne_start_z()) || (body.on_ground && drop(airborne_from)) {
                    goto.fell = true;
                }
                let (distance, dz) = Goto::measure(&goto.goal, body.pos);
                goto.history.push_back((goto.elapsed_us, distance));
                goto_end = goto.evaluate(distance, dz);
            }
        } else {
            body.clear_hold();
        }
        if let Some((result, extra)) = goto_end {
            let goto = self.goto.take().expect("evaluated above");
            self.finish_goto(goto, result, extra, now, true);
        }
        let Some(body) = self.body.as_mut() else { return };
        let mut view = self.controller_slots.controller_view.lock().unwrap();
        // Network zone entry invalidates this view under the same lock. Never republish an old epoch.
        if view.zone_epoch.is_some_and(|epoch| epoch != self.epoch) {
            return;
        }
        view.zone_epoch = Some(self.epoch);
        if let Some((_, issued)) = taken {
            // An old physics step can publish after the net owner's snapshot and before it
            // issues this correction. Replace that provenance before recording the adopted step.
            view.position_commands = ipc::PositionCommands::None;
            // Zone entry can settle a later correction while this step runs.
            view.correction_adopted = view.correction_adopted.max(issued);
        }
        let active_command = self.motion.as_ref().map(|motion| &motion.id)
            .or(self.goto.as_ref().map(|goto| &goto.id));
        view.active_motion_command = active_command.cloned();
        if stepped {
            view.step_seq = view.step_seq.wrapping_add(1);
            view.position_commands.include(active_command);
            view.position_commands.include(self.ending_motion.take().as_ref());
        }
        view.pos = body.pos;
        view.airborne = body.airborne_start_z().is_some();
        // In the same write as the position and airborne state it belongs with (PR #18 round 2).
        // Tagged with this step, after its count was raised above.
        if let Some(command) = self.rest_request.take() {
            view.rest_request = Some(ipc::RestRequest { command, step_seq: view.step_seq });
        }
        view.heading = self.heading;
        view.initialized = true;
        view.publish_disclosures(body.disclosures());
        if view.landed_fall_height.is_none() {
            view.landed_fall_height = body.take_landed_fall_height();
        }
        if view.relocated.is_none() {
            view.relocated = body.take_relocation();
        }
    }
    fn update_knowledge(&mut self, gs: &GameState) {
        self.control.poll_claims(Instant::now());
        let inventory = json!({"known":gs.inventory_received,"items":gs.inventory,"coin":gs.coin,"coin_confirmed":gs.coin_confirmed});
        if inventory != self.inventory_value {
            self.inventory_revision += 1;
            self.inventory_value = inventory;
        }
        let merchant = json!({"open":gs.merchant_open,"items":gs.merchant_items});
        if merchant != self.merchant_value {
            self.merchant_revision += 1;
            self.merchant_value = merchant;
        }
        // The source queues are bounded (200 events, 32 echoes): anything evicted before this tick
        // saw it is reported, never silently lost (design A4).
        if let Some(first) = gs.chat_events.front() {
            if first.id > self.last_event + 1 {
                self.control.publish_event(json!({"kind":"source_events_dropped","source":"game_event",
                    "count":first.id - self.last_event - 1}));
            }
        }
        if let Some(first) = gs.received_self_echoes.front() {
            if first.id > self.last_echo + 1 {
                self.control.publish_event(json!({"kind":"source_events_dropped","source":"self_echo",
                    "count":first.id - self.last_echo - 1}));
            }
        }
        for event in gs.chat_events.iter().filter(|e| e.id > self.last_event) {
            self.control.publish_event(json!({"kind":"received_game_event","source":if event.category=="chat" {"received_packet"} else {"client_game_event"},"event_id":event.id,
                "category":event.category,"event_kind":event.kind,"from":event.from,"directed":event.directed,"text":event.text}));
        }
        if let Some(event) = gs.chat_events.back() {
            self.last_event = event.id;
        }
        for echo in gs
            .received_self_echoes
            .iter()
            .filter(|echo| echo.id > self.last_echo)
        {
            self.control.publish_event(json!({"kind":"received_self_echo","source":"received_packet",
                "channel":echo.channel,"sender":echo.sender,"text":echo.text,"truncated":echo.truncated,
                "recipient_delivery_confirmed":false}));
        }
        if let Some(echo) = gs.received_self_echoes.back() {
            self.last_echo = echo.id;
        }
        // Records older than the bounded source queue were evicted unseen: say so, never silently.
        if let Some(first) = gs.combat_records.front() {
            if first.id > self.last_combat + 1 {
                self.control.publish_event(json!({"kind":"source_events_dropped","source":"combat",
                    "count":first.id - self.last_combat - 1}));
            }
        }
        for hit in gs.combat_records.iter().filter(|r| r.id > self.last_combat) {
            self.control.publish_event(json!({"kind":"combat","source":"received_packet","record_id":hit.id,
                "zone_epoch":hit.zone_epoch,"source_id":hit.source_id,"target_id":hit.target_id,
                "source_name":hit.source_name,"target_name":hit.target_name,"amount":hit.amount,
                "spell_id":hit.spell_id,"damage_type":hit.damage_type,"result":hit.result.as_str()}));
        }
        if let Some(hit) = gs.combat_records.back() {
            self.last_combat = hit.id;
        }
        if gs.death_count != self.last_death_count {
            // Two deaths between host reads leave only the latest killer: report the miss.
            let missed = gs.death_count.wrapping_sub(self.last_death_count).saturating_sub(1);
            if missed > 0 {
                self.control.publish_event(json!({"kind":"source_events_dropped","source":"death","count":missed}));
            }
            self.last_death_count = gs.death_count;
            self.control.publish_event(json!({"kind":"died","source":"received_packet","death_count":gs.death_count,
                "killer":{"id":gs.killer_id,"name":known_killer_name(gs)}}));
        }
        for event in self.command.actions().take_events() {
            if let Some(id) = self.action_ids.remove(&event.id) {
                let mut status = match event.result.as_str() {
                    "confirmed" => Status::Confirmed,
                    "refused" => Status::Refused,
                    "applied_local" => Status::AppliedLocal,
                    _ => Status::Unknown,
                };
                let evidence = match status {
                    Status::Confirmed if event.reason == "attributed_swing" => {
                        let swing = self.command.take_attack_confirmation(&id);
                        Some(json!({
                            "kind": "attributed_swing",
                            "target_entity": swing.as_ref().map(|swing| swing.target),
                            "target_command": swing.as_ref().and_then(|swing| swing.target_command.as_deref()),
                            "combat_id": swing.as_ref().map(|swing| swing.combat_id),
                            "ack_to_swing_ms": swing.as_ref().and_then(|swing| swing.timing.ack_to_swing_ms),
                            "loss_since_on": swing.as_ref().map(|swing| json!({
                                "inbound_gaps": swing.timing.inbound_gaps_since_on,
                                "resent": swing.timing.resent_since_on,
                            })),
                        }))
                    }
                    Status::Confirmed => Some(json!({"kind":"server_action_receipt","action":event.kind,"detail":event.reason})),
                    Status::AppliedLocal => Some(json!({"kind":event.reason,"cancels":event.related_command.as_deref()})),
                    _ => None,
                };
                // Translate at the v2 boundary so the network drain and v1 feed keep their codes.
                let (reason, detail) = match (status, event.reason.as_str()) {
                    (Status::Confirmed | Status::AppliedLocal, _) => (None, None),
                    (Status::Refused, "target_missing") => (Some("entity_not_received".into()), None),
                    (Status::Refused, "item_missing") => (Some("item_not_in_slot".into()), None),
                    (Status::Unknown, "camp_already_running") =>
                        (Some("tracking_lost".into()), Some("A camp was already running.".into())),
                    (Status::Unknown, "loot_open_timeout") => (Some("no_server_evidence_within_window".into()), None),
                    (Status::Refused, "stale_zone_epoch_before_dispatch" | "superseded_by_safety_command" | "dispatch_timeout" | "cancelled" | "dead" | "sell_vetoed" | "server_refused" | "busy_inventory" | "lifecycle_pending" | "network_mailbox_busy") => {
                        (Some(event.reason), None)
                    }
                    // The remaining refusal is the loot server's reply. Even its one-word
                    // fallback ("refused") is detail.
                    (Status::Refused, _) if event.kind == "loot" => (Some("server_refused".into()), Some(event.reason)),
                    (Status::Refused, _) => {
                        status = Status::Unknown;
                        (Some("tracking_lost".into()), Some(event.reason))
                    }
                    _ => (Some(event.reason), None),
                };
                let _ = self.control.publish_outcome_with_detail(
                    &id, status, reason, detail, evidence,
                );
            }
        }
        self.action_ids.retain(|_, id| self.control.settled_status(id)
            .is_some_and(|status| !status.terminal()));
    }
    async fn dispatch(
        &mut self,
        command: AdmittedCommand,
        gs: &GameState,
        ready: bool,
        now: Instant,
    ) {
        let AdmittedCommand { id, request: req, claim, mailbox_busy } = command;
        let me = self.published_position;
        if matches!(claim.progress().0, ClaimState::Cancelled(_)) {
            self.control.poll_claims(now);
            return;
        }
        let refusal = if req.zone_epoch != self.epoch {
            Some("stale_zone_epoch_before_dispatch")
        } else if now >= claim.deadline() {
            Some(if mailbox_busy { "network_mailbox_busy" } else { "dispatch_timeout" })
        } else if !ready && !req.operation.is_priority() {
            Some("not_ready")
        } else if player_dead(gs) && !req.operation.allowed_while_dead() {
            Some("dead")
        } else {
            None
        };
        if let Some(reason) = refusal {
            claim.try_cancel(reason);
            self.control.poll_claims(now);
            return;
        }
        let operation = req.operation;
        if matches!(
            operation,
            Operation::Buy { .. } | Operation::Sell { .. } | Operation::InventoryMove { .. }
        ) {
            if req.inventory_revision != Some(self.inventory_revision) || !gs.inventory_received {
                self.outcome(
                    &id,
                    Status::Refused,
                    Some("inventory_revision_required_or_stale"),
                    None,
                );
                return;
            }
            if !matches!(operation, Operation::InventoryMove { .. })
                && req.merchant_revision != Some(self.merchant_revision)
            {
                self.outcome(
                    &id,
                    Status::Refused,
                    Some("merchant_revision_required_or_stale"),
                    None,
                );
                return;
            }
        }
        if operation.is_camp_toggle() {
            match self.command.cancel_queued_camp(&claim, self.epoch, now) {
                Ok(Some(original)) => {
                    self.control.poll_claims(now);
                    self.outcome(&id, Status::AppliedLocal, None, Some(json!({
                        "kind":"camp_cancelled", "cancels":original.as_ref(), "packets":[]
                    })));
                    return;
                }
                Ok(None) => {}
                Err(reason) => {
                    self.outcome(&id, Status::Refused, Some(reason), None);
                    return;
                }
            }
        }
        match operation {
            Operation::MoveFor {
                east,
                north,
                duration_ms,
            } => {
                if gs.sitting || self.body.is_none() {
                    self.outcome(&id, Status::Refused, Some("stand_before_moving"), None);
                    return;
                }
                if claim.try_claim(self.epoch, now).is_err() {
                    self.control.poll_claims(now);
                    return;
                }
                self.supersede_motion(&id, now);
                let (wish, heading) = manual_wish([east, north]);
                if let Some(heading) = heading {
                    self.heading = heading;
                }
                self.motion = Some(Motion {
                    id: id.as_str().into(),
                    wish,
                    until: now + Duration::from_millis(duration_ms),
                });
                claim.finish();
                let _ = self.control.publish_outcome_owing(&id, Status::AppliedLocal, Some(json!({"kind":"controller_intent","duration_ms":duration_ms,"server_position_confirmed":false})));
            }
            Operation::Goto { .. } => {
                let goal = GotoGoal::from_operation(&operation).expect("a goto operation");
                if gs.sitting || self.body.is_none() {
                    self.outcome(&id, Status::Refused, Some("stand_before_moving"), None);
                    return;
                }
                if claim.try_claim(self.epoch, now).is_err() {
                    self.control.poll_claims(now);
                    return;
                }
                let superseding = self.active_motion().cloned();
                self.supersede_motion(&id, now);
                let pos = self.body.as_ref().expect("checked above").pos;
                let (distance, _) = Goto::measure(&goal, pos);
                let mut goto = Goto {
                    id: id.as_str().into(),
                    goal,
                    elapsed_us: 0,
                    history: VecDeque::from([(0, distance)]),
                    corrections: 0,
                    fell: false,
                };
                claim.finish();
                let _ = self.control.publish_outcome_owing(&id, Status::AppliedLocal, Some(json!({
                    "kind":"controller_goal","goal":[goal.x, goal.y, goal.z],"tolerance":goal.tolerance,
                    "z_tolerance":goal.z_tolerance,"timeout_ms":goal.timeout_ms,"server_position_confirmed":false,
                })));
                // Already there: it completes at once and owes no rest, since it moved nothing.
                // A motion it superseded keeps its own stop flush.
                let (distance, dz) = Goto::measure(&goal, pos);
                if distance <= goal.tolerance {
                    let (result, extra) = goto.evaluate(distance, dz).expect("within tolerance ends it");
                    self.finish_goto(goto, result, extra, now, false);
                    if superseding.is_some() {
                        self.ending_motion = superseding;
                    }
                } else {
                    self.goto = Some(goto);
                }
            }
            Operation::Face { heading, entity_id } => {
                if self.active_motion().is_some() {
                    self.outcome(&id, Status::Refused, Some("moving"), None);
                    return;
                }
                let Some(pos) = self.body.as_ref().map(|body| body.pos) else {
                    self.outcome(&id, Status::Refused, Some("not_ready"), None);
                    return;
                };
                // An entity is faced once, from where the body is now to where it is now.
                let heading = match (heading, entity_id) {
                    (Some(heading), _) => heading,
                    (None, Some(entity)) => match gs.world.entities.get(&(entity as u32)) {
                        Some(e) => eqoxide_core::coord::eq_heading(e.x - pos[0], e.y - pos[1]),
                        None => {
                            self.outcome(&id, Status::Refused, Some("entity_not_received"), None);
                            return;
                        }
                    },
                    (None, None) => unreachable!("validated at admission"),
                };
                if claim.try_claim(self.epoch, now).is_err() {
                    self.control.poll_claims(now);
                    return;
                }
                // A queued older face is superseded; one the network owner already took is sent
                // and still completes `heading_sent` when its packet appears.
                self.settle_faces(now, Some(&json!({"result":"superseded","by":id})));
                self.heading = heading;
                {
                    let mut view = self.controller_slots.controller_view.lock().unwrap();
                    view.heading = heading;
                    view.heading_request = Some(ipc::HeadingRequest { command: id.as_str().into(), heading, taken: false });
                }
                self.faces.push(FaceWait {
                    id: id.as_str().into(),
                    heading,
                    correction_wait: Duration::ZERO,
                    measured_at: now,
                    held_limit: now + FACE_HELD_LIMIT,
                    taken_at: None,
                });
                claim.finish();
                let _ = self.control.publish_outcome_owing(&id, Status::AppliedLocal,
                    Some(json!({"kind":"controller_heading","heading":heading})));
            }
            Operation::Jump => {
                let refusal = match self.body.as_ref() {
                    _ if gs.sitting => Some("stand_before_moving"),
                    None => Some("stand_before_moving"),
                    Some(body) if body.in_water => Some("in_water"),
                    Some(body) if !body.on_ground => Some("not_grounded"),
                    Some(_) => None,
                };
                if let Some(reason) = refusal {
                    self.outcome(&id, Status::Refused, Some(reason), None);
                    return;
                }
                if claim.try_claim(self.epoch, now).is_err() {
                    self.control.poll_claims(now);
                    return;
                }
                self.jump = true;
                claim.finish();
                self.outcome(&id, Status::AppliedLocal, None, Some(json!({"kind":"controller_jump"})));
            }
            Operation::Stop => {
                if claim.try_claim(self.epoch, now).is_err() {
                    self.control.poll_claims(now);
                    return;
                }
                if let Some(motion) = self.motion.take() {
                    self.complete(&motion.id, json!({"result":"stopped","by":id}));
                    self.ending_motion = Some(motion.id);
                }
                if let Some(goto) = self.goto.take() {
                    let mut extra = serde_json::Map::new();
                    extra.insert("by".into(), json!(id));
                    self.finish_goto(goto, "stopped", extra, now, true);
                }
                claim.finish();
                self.outcome(
                    &id,
                    Status::AppliedLocal,
                    None,
                    Some(json!({"kind":"controller_stopped"})),
                );
            }
            Operation::AttackOff => {
                self.attack_off_claim = Some(claim.clone());
                let tracker = self.command.actions();
                let context = tracker.begin_claim("attack_off", &id, claim.clone(), false);
                context.scope(async {
                    self.command.force_attack_off(Some(&id), Some(self.epoch));
                }).await;
            }
            Operation::MerchantOpen { entity_id } => {
                if let Err(reason) = require_live_entity(gs, me, entity_id as u32, 30.0) {
                    self.outcome(&id, Status::Refused, Some(reason), None);
                    return;
                }
                let (tx, rx) = tokio::sync::oneshot::channel();
                let tracker = self.command.actions();
                let context = tracker.begin_claim("merchant_open", &id, claim.clone(), false);
                if !context
                    .scope(async { self.command.request_open_await(entity_id as u32, tx) })
                    .await
                {
                    tracker.discard(context.id());
                    self.control.retry_mailbox(id);
                    return;
                }
                self.control.mailbox_enqueued(&id);
                let done = self.completions.0.clone();
                tokio::spawn(async move {
                    let outcome = await_outcome(id, rx, "server_merchant_open").await;
                    tracker.discard(context.id());
                    claim.finish();
                    let _ = done.send(outcome);
                });
            }
            Operation::Buy { slot, quantity: _ } => {
                let Some(merchant) = gs.merchant_open else {
                    self.outcome(&id, Status::Refused, Some("merchant_closed"), None);
                    return;
                };
                if !gs
                    .merchant_items
                    .iter()
                    .any(|item| item.merchant_slot == slot)
                {
                    self.outcome(
                        &id,
                        Status::Refused,
                        Some("catalog_slot_not_received"),
                        None,
                    );
                    return;
                }
                let (tx, rx) = tokio::sync::oneshot::channel();
                let tracker = self.command.actions();
                let context = tracker.begin_claim("buy", &id, claim.clone(), false);
                if !context
                    .scope(async { self.command.request_buy_await(merchant, slot, tx) })
                    .await
                {
                    tracker.discard(context.id());
                    self.control.retry_mailbox(id);
                    return;
                }
                self.control.mailbox_enqueued(&id);
                let done = self.completions.0.clone();
                tokio::spawn(async move {
                    let outcome = await_outcome(id, rx, "server_buy_receipt").await;
                    tracker.discard(context.id());
                    claim.finish();
                    let _ = done.send(outcome);
                });
            }
            operation => {
                let tracker = self.command.actions();
                let explicit_camp = matches!(operation, Operation::Camp);
                let camp = explicit_camp || operation.is_camp_toggle();
                let kind = if camp { "camp" } else if matches!(operation, Operation::Sell { .. }) {
                    "sell"
                } else if matches!(operation, Operation::Loot { .. }) {
                    "loot"
                } else if matches!(operation, Operation::Attack { .. }) {
                    "attack"
                } else {
                    "headless_command"
                };
                let context = tracker.begin_claim(kind, &id, claim.clone(), camp);
                let mut renewed: Option<(Option<Arc<str>>, u64)> = None;
                let dispatch = context
                    .scope(async {
                        let queued = match operation {
                            Operation::Loot { entity_id } => {
                                let corpse = gs.world.entities
                                    .get(&(entity_id as u32))
                                    .ok_or("entity_not_received")?;
                                if !corpse.dead || !corpse.is_npc {
                                    return Err("entity_not_lootable");
                                }
                                if !within(me, corpse, 20.0) {
                                    return Err("entity_out_of_range");
                                }
                                self.command.request_loot(entity_id as u32)
                            }
                            Operation::Target { entity_id } => {
                                require_live_entity(gs, me, entity_id as u32, 500.0)?;
                                self.command.request_target(entity_id as u32)
                            }
                            // Design A2.4 and coordination's lease rule (2026-11-27): a new
                            // `attack` while attack is on is a renewal. It extends the lease and
                            // nothing else: `OP_AutoAttack 1` goes out only on the off-to-on
                            // transition, and no target is needed. Starting needs a live NPC
                            // target in range. "On" is the network owner's own record, decided
                            // with the enqueue in one step under the slot lock.
                            Operation::Attack { lease_ms } => {
                                let can_start = gs
                                    .target_id
                                    .and_then(|id| gs.world.entities.get(&id))
                                    .is_some_and(|e| !e.dead && e.is_npc && within(me, e, 30.0));
                                match self.command.start_or_renew_attack(can_start) {
                                    eqoxide_command::AttackStart::Queued => {
                                        self.attack_until =
                                            Some(now + Duration::from_millis(lease_ms));
                                        self.attack_start = Some(claim.clone());
                                        self.attack_off_claim = None;
                                        true
                                    }
                                    eqoxide_command::AttackStart::Renewed(origin) => {
                                        renewed = Some((origin, lease_ms));
                                        return Ok(());
                                    }
                                    eqoxide_command::AttackStart::MailboxBusy => {
                                        return Err("network_mailbox_busy");
                                    }
                                    eqoxide_command::AttackStart::ClaimRefused(reason) => return Err(reason),
                                    eqoxide_command::AttackStart::NoTarget => {
                                        return Err("no_live_npc_target_in_range");
                                    }
                                }
                            }
                            Operation::Sit => {
                                let accepted = self.command.request_sit(true);
                                if accepted {
                                    self.halt_on_claim = Some((claim.clone(), "sit"));
                                }
                                accepted
                            }
                            Operation::Stand => self.command.request_sit(false),
                            Operation::Say { .. } if camp => {
                                self.command.request_camp_with_command(ipc::CampCmd::Toggle, Some(&id));
                                true
                            }
                            Operation::Say { text } => self.command.request_say(text),
                            Operation::Tell { recipient, text } => {
                                self.command.request_chat_send(ipc::ChatSend {
                                    chan: 7,
                                    to: recipient,
                                    text,
                                });
                                true
                            }
                            Operation::MerchantClose => {
                                self.command.request_merchant_trade(ipc::TradeCmd::Close)
                            }
                            Operation::Sell { slot, quantity } => {
                                let merchant = gs.merchant_open.ok_or("merchant_closed")?;
                                let mut items = gs.inventory.iter()
                                    .filter(|item| item.slot == slot as i32)
                                    .peekable();
                                if items.peek().is_none() {
                                    return Err("item_not_in_slot");
                                }
                                if !items.any(|item| quantity <= item.charges.max(1) as u32) {
                                    return Err("quantity_exceeds_stack");
                                }
                                self.command.request_merchant_sell(merchant, slot, quantity)
                            }
                            Operation::InventoryMove {
                                from_slot,
                                to_slot,
                                ..
                            } => {
                                if !gs.inventory.iter().any(|item| item.slot == from_slot as i32) {
                                    return Err("item_not_in_slot");
                                }
                                self.command.request_inventory_move(from_slot, to_slot)
                            }
                            Operation::Camp => {
                                self.command.request_camp_with_command(
                                    ipc::CampCmd::StartInZone(self.epoch), Some(&id),
                                );
                                true
                            }
                            Operation::MoveFor { .. } | Operation::Stop | Operation::AttackOff
                            | Operation::MerchantOpen { .. } | Operation::Buy { .. }
                            | Operation::Goto { .. } | Operation::Face { .. } | Operation::Jump => {
                                unreachable!("handled before generic dispatch")
                            }
                        };
                        queued.then_some(()).ok_or("network_mailbox_busy")
                    })
                    .await;
                if let Some((origin, lease_ms)) = renewed {
                    tracker.discard(context.id());
                    self.control.mailbox_enqueued(&id);
                    claim.finish();
                    self.attack_until = Some(now + Duration::from_millis(lease_ms));
                    self.attack_start = None;
                    self.attack_off_claim = None;
                    self.outcome(&id, Status::AppliedLocal, None, Some(json!({
                        "kind": "lease_extended",
                        "extends": origin.as_deref(),
                        "lease_ms": lease_ms,
                    })));
                    return;
                }
                match dispatch {
                    Ok(()) if context.accepted() => {
                        self.control.mailbox_enqueued(&id);
                        if camp {
                            self.control.start_lifecycle(&id);
                            // Only an explicit camp halts on its claim, as at 76e27a0: a `say "/camp"`
                            // leaves `move_for` and the attack lease alone. A goto is interrupted
                            // by the sit the camp start makes (`gs.sitting`, in `step`).
                            if explicit_camp {
                                self.halt_on_claim = Some((claim.clone(), "camp"));
                            }
                        }
                        self.action_ids.insert(context.id(), id);
                    }
                    Ok(()) => {
                        tracker.discard(context.id());
                        self.outcome(&id, Status::Unknown, Some("no_server_receipt_in_protocol"), None);
                    }
                    Err("network_mailbox_busy") => {
                        tracker.discard(context.id());
                        self.control.retry_mailbox(id);
                    }
                    Err(reason) => {
                        tracker.discard(context.id());
                        self.outcome(&id, Status::Refused, Some(reason), None);
                    }
                }
            }
        }
    }
}
/// Milliseconds on the host's monotonic clock, which starts when `run` starts. State carries the
/// current reading as `clock_ms` so a script can compare any `*_at_ms` field with it.
fn clock_ms(started: Instant, at: Instant) -> u64 {
    at.saturating_duration_since(started).as_millis() as u64
}
/// The last self-position update put on the wire. The datagram is unreliable: this proves the
/// attempt and its content, never that the server received it.
fn position_send_json(
    sent: Option<eqoxide_core::game_state::PositionSend>,
    started: Instant,
    now: Instant,
) -> Value {
    sent.map_or(Value::Null, |sent| {
        json!({"sequence":sent.seq,"position":sent.pos,"delta":sent.delta,"heading":sent.heading,
            "animation":sent.animation,"reason":sent.reason.as_str(),"sent_at_ms":clock_ms(started,sent.at),
            "age_ms":now.saturating_duration_since(sent.at).as_millis() as u64,"delivery_confirmed":false})
    })
}
/// Whether the session may run ordinary commands, apart from process shutdown and a terminal
/// network outcome, which the run loop checks itself.
/// Readiness holds only while the network owner's last gameplay tick is younger than this.
const READY_TICK_AGE_LIMIT_MS: u64 = 500;
/// Readiness holds only while the last inbound datagram is younger than this.
const READY_LINK_AGE_LIMIT_MS: u64 = 15_000;

fn host_ready(gs: &GameState, host: &Host, col_loaded: bool, tick_age: u64, link_age: u64, dropped: bool) -> bool {
    gs.player_id != 0
        && gs.player_pos_known
        && !gs.world.zone_in_failed
        && host.body.is_some()
        && col_loaded
        && tick_age < READY_TICK_AGE_LIMIT_MS
        && link_age < READY_LINK_AGE_LIMIT_MS
        && !dropped
        // Range checks measure from the last published position, so none can run before one.
        && host.published_position.is_some()
}

fn player_dead(gs: &GameState) -> bool {
    gs.player_dead_since.is_some() || gs.is_player_dead()
}
/// The received roster within 500 units of the published position, nearest first, ties by spawn
/// ID, capped at 256 (central-6ly1.8). Empty while there is no body to measure from.
fn roster(
    gs: &GameState,
    position: Option<[f32; 3]>,
) -> (Vec<(f32, &eqoxide_core::game_state::Entity)>, bool) {
    let mut nearby: Vec<_> = gs
        .world
        .entities
        .values()
        .filter_map(|entity| {
            distance_from(position, entity)
                .filter(|d| *d <= 500.0)
                .map(|d| (d, entity))
        })
        .collect();
    nearby.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.spawn_id.cmp(&b.1.spawn_id)));
    let truncated = nearby.len() > 256;
    nearby.truncate(256);
    (nearby, truncated)
}
/// `self.server_position` as state publishes it: null until OP_NewZone, since the self spawn
/// arrives first and would pair the destination's position with the departing zone's name.
fn server_position_json(gs: &GameState, started: Instant) -> Value {
    json!(gs.server_self_position.filter(|_| gs.world.new_zone_applied).map(|p| json!({"position":p.pos,"heading":p.heading,
        "source":p.source.as_str(),"at_ms":clock_ms(started,p.at)})))
}
/// Self fields received from the server (central-6ly1.8), beside the local prediction.
fn server_self_fields(gs: &GameState, started: Instant) -> serde_json::Map<String, Value> {
    let value = json!({
        "server_position": server_position_json(gs, started),
        "corrections": {"count":gs.server_corrections,"last":gs.last_server_correction.map(|c|
            json!({"from":c.from,"to":c.to,"at_ms":clock_ms(started,c.at)}))},
        "level": gs.player_level,
        "mana": {"value":gs.cur_mana,"max":gs.max_mana,"known":gs.max_mana>0},
        "endurance": {"value":gs.cur_endurance,"max":gs.max_endurance,"known":gs.max_endurance>0,
            "confirmed":gs.endurance_confirmed},
        "xp": {"pct":gs.xp_pct},
        "buffs": gs.buffs.iter().map(|(slot,b)| json!({"slot":slot,"spell_id":b.spell_id,
            "ticks_remaining":b.duration_ticks})).collect::<Vec<_>>(),
        "skills": gs.player_skills,
        "dead": gs.player_dead_since.is_some(),
        "killer": gs.died_at.map(|_| json!({"id":gs.killer_id,"name":known_killer_name(gs)})),
    });
    match value {
        Value::Object(map) => map,
        _ => unreachable!("built as an object"),
    }
}
/// The killer's name, or null when unknown. `GameState::killed_by` falls back to "something" when
/// the death packet named no known spawn; a self-inflicted death names the player, resolved here
/// so the graphical overlay's wording is unchanged.
fn known_killer_name(gs: &GameState) -> Option<String> {
    if gs.killer_is_self && !gs.player_name.is_empty() {
        return Some(gs.player_name.clone());
    }
    let name = gs.killed_by.as_str();
    (!name.is_empty() && name != "something").then(|| name.to_owned())
}
/// Distance from the published self position, the one value every range check and the roster
/// use (central-6ly1.8). `None` while there is no body to measure from.
fn distance_from(me: Option<[f32; 3]>, entity: &eqoxide_core::game_state::Entity) -> Option<f32> {
    me.map(|p| entity.dist_to(p[0], p[1], p[2]))
}
fn within(me: Option<[f32; 3]>, entity: &eqoxide_core::game_state::Entity, radius: f32) -> bool {
    distance_from(me, entity).is_some_and(|d| d <= radius)
}
fn require_live_entity(
    gs: &GameState,
    me: Option<[f32; 3]>,
    id: u32,
    radius: f32,
) -> Result<(), &'static str> {
    let entity = gs.world.entities.get(&id).ok_or("entity_not_received")?;
    if entity.dead {
        return Err("entity_dead");
    }
    if !within(me, entity, radius) {
        return Err("entity_out_of_range");
    }
    Ok(())
}
/// An awaited command outcome, queued for the host to finish through the journal.
struct Completion {
    id: String,
    status: Status,
    reason: Option<String>,
    detail: Option<String>,
    evidence: Option<Value>,
    parcel_buy_ambiguous: bool,
}
type Completions = (
    tokio::sync::mpsc::UnboundedSender<Completion>,
    tokio::sync::mpsc::UnboundedReceiver<Completion>,
);

async fn await_outcome<T: serde::Serialize>(
    id: String,
    rx: tokio::sync::oneshot::Receiver<ipc::CommandResult<T>>,
    kind: &str,
) -> Completion {
    let (status, reason, evidence) = match tokio::time::timeout(Duration::from_secs(8), rx).await {
        Ok(Ok(ipc::CommandResult::Resolved(receipt))) => (
            Status::Confirmed,
            None,
            Some(json!({"kind":kind,"receipt":receipt})),
        ),
        // The server's refusal is prose; the receipt's reason is a code (design A2.7).
        // A local claim refusal arrives as its code (`stale_zone_epoch_before_dispatch`); a
        // server's refusal is prose, which goes to `detail` under the code `server_refused`.
        Ok(Ok(ipc::CommandResult::Refused(text))) => {
            let is_code = !text.is_empty() && text.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
            let (reason, detail) = if is_code { (text, None) } else { ("server_refused".to_owned(), Some(text)) };
            return Completion {
                id, status: Status::Refused, reason: Some(reason), detail, evidence: None,
                parcel_buy_ambiguous: false,
            };
        }
        Ok(Ok(ipc::CommandResult::Unconfirmed) | Err(_)) => (
            Status::Unknown,
            Some("tracking_lost".into()),
            None,
        ),
        Ok(Ok(ipc::CommandResult::EvidenceTimedOut)) | Err(_) => (
            Status::Unknown,
            Some("no_server_evidence_within_window".into()),
            None,
        ),
        Ok(Ok(ipc::CommandResult::Ambiguous)) => (
            Status::Unknown,
            Some("attribution_ambiguous".into()),
            None,
        ),
        Ok(Ok(ipc::CommandResult::ParcelBuyAmbiguous)) => {
            return Completion {
                id, status: Status::Unknown, reason: Some("attribution_ambiguous".into()),
                detail: None, evidence: None, parcel_buy_ambiguous: true,
            };
        }
    };
    Completion { id, status, reason, detail: None, evidence, parcel_buy_ambiguous: false }
}

fn load_collision(dir: &std::path::Path, zone: &str) -> Result<(Arc<Collision>, Value), String> {
    if zone.is_empty() || !zone.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
        return Err("invalid received zone name".into());
    }
    let path = dir.join(format!("{zone}.map"));
    let limits = NativeMapLimits::default();
    let map = NativeMap::load(&path, &limits).map_err(|e| e.to_string())?;
    let stats = map.stats().clone();
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .map_err(|e| e.to_string())?
        .take((limits.max_file_bytes + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > limits.max_file_bytes {
        return Err("map changed beyond file limit".into());
    }
    let digest = format!("sha256:{:x}", Sha256::digest(&bytes));
    let mut col = map.into_collision(32.0).map_err(|e| e.to_string())?;
    let water = RegionMap::try_load(dir, zone).map(Arc::new);
    let region = match &water {
        Ok(map) => {
            json!({"status":"ready","nodes":map.node_count(),"zone_line_indices":map.zone_line_indices()})
        }
        Err(e) => json!({"status":"unavailable","reason":format!("{e:?}")}),
    };
    col.set_region_data(water);
    Ok((
        Arc::new(col),
        json!({"status":"ready","source":"eqemu-map-v2","digest":digest,"triangles":stats.triangles,
        "models":stats.models,"placements":stats.placements,"region":region,"dynamic_doors":"unsupported"}),
    ))
}

/// How long one zone's geometry load may run before the session fails with `map_load_timeout`
/// (central-6ly1.11 F10). It starts when the host starts the load; see "Timers" in
/// docs/headless-player.md.
pub(crate) const MAP_LOAD_DEADLINE: Duration = Duration::from_secs(60);

/// `MAP_LOAD_DEADLINE`, which a test may shorten for the `run_host` on its own thread. The knob
/// is compiled only into test builds, so the shipped binary always uses the constant.
fn map_load_deadline() -> Duration {
    #[cfg(test)]
    if let Some(deadline) = tests::MAP_LOAD_DEADLINE_FOR_TEST.with(std::cell::Cell::get) {
        return deadline;
    }
    MAP_LOAD_DEADLINE
}

/// The most abandoned loads that may still be running before the session fails with
/// `map_load_timeout` (central-6ly1.11 F10). Each one is a thread blocked in a map read that no
/// zone will use; see "Timers" in docs/headless-player.md.
pub(crate) const MAP_LOAD_OUTSTANDING_LIMIT: usize = 4;

type LoadResult = Result<(Arc<Collision>, Value), String>;

/// What a load's thread delivers: the load's own result, or a crash.
enum Loaded {
    /// The load returned. An error here is an ordinary load failure: `geometry` says why.
    Done(LoadResult),
    /// The load panicked, or its thread could not start. An internal error, as a panic in the
    /// synchronous load was before F10.
    Crashed(String),
}

/// Starts a zone's geometry load and returns where its one result will arrive.
type StartLoad<'a> = dyn FnMut(&str) -> std::sync::mpsc::Receiver<Loaded> + 'a;
/// Starts a named, detached thread.
type SpawnThread = fn(Box<dyn FnOnce() + Send>) -> std::io::Result<()>;

fn spawn_load_thread(job: Box<dyn FnOnce() + Send>) -> std::io::Result<()> {
    std::thread::Builder::new().name("headless-map-load".into()).spawn(job).map(drop)
}

/// Runs `load` on its own detached thread, so a slow or blocked map read never holds the host
/// loop (F10). Nothing joins the thread: the process exits through `ProcessState::finish` and
/// `std::process::exit` whether it is still blocked or not.
fn off_loop_loader(
    load: impl Fn(&str) -> LoadResult + Send + Sync + 'static,
) -> impl FnMut(&str) -> std::sync::mpsc::Receiver<Loaded> + Send {
    off_loop_loader_with(spawn_load_thread, load)
}

fn off_loop_loader_with(
    spawn: SpawnThread,
    load: impl Fn(&str) -> LoadResult + Send + Sync + 'static,
) -> impl FnMut(&str) -> std::sync::mpsc::Receiver<Loaded> + Send {
    let load = Arc::new(load);
    move |zone| {
        let (result, receiver) = std::sync::mpsc::sync_channel(1);
        let (load, zone) = (load.clone(), zone.to_owned());
        let send = result.clone();
        let spawned = spawn(Box::new(move || {
            let loaded = std::panic::catch_unwind(AssertUnwindSafe(|| load(&zone)))
                .map_or_else(|_| Loaded::Crashed("map load panicked".into()), Loaded::Done);
            let _ = send.send(loaded);
        }));
        if let Err(error) = spawned {
            let _ = result.send(Loaded::Crashed(format!("cannot start map load: {error}")));
        }
        receiver
    }
}

/// A zone geometry load running off the host loop.
struct MapLoad {
    /// The zone and epoch it was started for: only a result for the current ones is installed.
    zone: String,
    epoch: u64,
    started: Instant,
    result: std::sync::mpsc::Receiver<Loaded>,
    /// Its result arrived after the deadline: it stays pending so the timeout still fires.
    expired: bool,
}

/// The zone the network owner's latest snapshot is in, read when the host decides an install or
/// readiness (not the snapshot the frame started from).
#[derive(Clone, Debug, PartialEq)]
struct ZoneNow {
    epoch: u64,
    name: String,
    entry_failed: bool,
}
impl ZoneNow {
    fn of(gs: &GameState) -> Self {
        Self { epoch: gs.zone_epoch, name: gs.world.zone_name.clone(), entry_failed: gs.world.zone_in_failed }
    }
}

/// Run-loop state that outlives one tick.
struct Frame {
    col: Option<Arc<Collision>>,
    loaded_zone: String,
    geometry: Value,
    publish_at: Instant,
    published_ready_once: bool,
    loading: Option<MapLoad>,
    /// The zone name `col` was loaded for. Ready only while it is the current zone's.
    col_zone: String,
    /// Loads given up for a zone change, a rename or a failed zone entry. Each is kept until its
    /// thread delivers, to count the ones still blocked; none is ever installed.
    abandoned: Vec<std::sync::mpsc::Receiver<Loaded>>,
    load_deadline: Duration,
}
impl Frame {
    fn new(now: Instant) -> Self {
        Self {
            col: None,
            loaded_zone: String::new(),
            geometry: json!({"status":"unavailable","reason":"waiting_for_real_zone_entry"}),
            publish_at: now,
            published_ready_once: false,
            loading: None,
            col_zone: String::new(),
            abandoned: Vec::new(),
            load_deadline: MAP_LOAD_DEADLINE,
        }
    }

    /// The running load has passed its deadline, or too many abandoned loads are still blocked.
    /// Either fails the zone with `map_load_timeout`.
    fn load_timed_out(&self, now: Instant) -> bool {
        self.abandoned.len() >= MAP_LOAD_OUTSTANDING_LIMIT
            || self.loading.as_ref().is_some_and(|load| load.overdue(now, self.load_deadline))
    }

    /// Drop abandoned loads that have delivered. A crash among them is an internal error, as a
    /// crash in the load the host still waits for is (and as any load crash was before F10).
    fn prune_abandoned(&mut self) -> Result<(), String> {
        let mut crash = None;
        self.abandoned.retain(|load| match load.try_recv() {
            Err(std::sync::mpsc::TryRecvError::Empty) => true,
            Ok(Loaded::Done(_)) => false,
            Ok(Loaded::Crashed(reason)) => {
                crash.get_or_insert(reason);
                false
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                crash.get_or_insert("map load ended without a result".into());
                false
            }
        });
        crash.map_or(Ok(()), Err)
    }
}
impl MapLoad {
    fn overdue(&self, now: Instant, deadline: Duration) -> bool {
        self.expired || now.saturating_duration_since(self.started) >= deadline
    }
}
fn abandon(loading: &mut Option<MapLoad>, abandoned: &mut Vec<std::sync::mpsc::Receiver<Loaded>>) {
    if let Some(load) = loading.take() {
        abandoned.push(load.result);
    }
}
/// The network link's ages, read once per tick.
#[derive(Clone, Copy)]
struct Link {
    tick_age: u64,
    inbound_age: u64,
    link_age: u64,
    dropped: bool,
}
impl Host {
    /// One run-loop tick after the network-end check and before command dispatch: the zone and
    /// geometry fences, body creation, the physics step, events and state publication. It is a
    /// method so a scripted session can drive exactly this code (`runtime_census_tests`).
    #[allow(clippy::too_many_arguments)]
    fn frame(
        &mut self,
        gs: &GameState,
        frame: &mut Frame,
        terminal: &Option<String>,
        shutdown: &dyn Fn() -> bool,
        link: &dyn Fn() -> Link,
        now: Instant,
        dt: f32,
        started: Instant,
        shared_collision: &SharedCollision,
        load: &mut StartLoad<'_>,
        latest: &dyn Fn() -> ZoneNow,
    ) -> Result<bool, String> {
        frame.prune_abandoned()?;
        let Frame {
            col, loaded_zone, geometry, publish_at, published_ready_once, loading, col_zone, abandoned,
            load_deadline,
        } = frame;
        // Read once, so the admission decision and readiness agree within the frame.
        let shutdown = shutdown();
        if terminal.is_some() || shutdown {
            self.control.close_admission();
        }
        self.settle_attack_offs(gs);
        self.control.poll_claims(now);
        if gs.zone_epoch != self.epoch {
            self.drain_completions();
            self.command.actions().fence_loot("zone_epoch_changed");
            self.control.fence_zone(gs.zone_epoch)?;
            self.control.set_ready(false);
            self.halt("zone_entry", None);
            self.body = None;
            self.epoch = gs.zone_epoch;
            self.published_position = None;
            self.zone_in = ZoneIn::default();
            *col = None;
            col_zone.clear();
            loaded_zone.clear();
            // The departed zone's load, if still running, is abandoned: its result is never
            // installed (and the install checks the epoch against the latest snapshot as well).
            abandon(loading, abandoned);
            *shared_collision.write().unwrap() = None;
            let mut view = self.controller_slots.controller_view.lock().unwrap();
            view.initialized = false;
            view.zone_epoch = Some(gs.zone_epoch);
            view.landed_fall_height = None;
            view.relocated = None;
            drop(view);
            // Publish this tick: the publication fences the departed zone's commands with their
            // own reason, before anything later in the frame can end them otherwise.
            *publish_at = now;
        }
        if shutdown && terminal.is_none() {
            self.abandon_attack_offs();
            self.control.begin_shutdown();
        }
        // A session that is ending installs no geometry, and its load deadline no longer runs:
        // the logout deadline or the network outcome ends it instead.
        if terminal.is_some() || shutdown {
            *loading = None;
        }
        // A failed zone entry clears the zone name (and raises `zone_in_failed`) without a new
        // epoch. A load for the zone that was not entered is abandoned, not installed.
        if loading.is_some() && (gs.world.zone_name.is_empty() || gs.world.zone_in_failed) {
            abandon(loading, abandoned);
            loaded_zone.clear();
            *geometry = json!({"status":"unavailable","reason":"zone_entry_failed"});
        }
        // Native sends the destination's self spawn before OP_NewZone, so the position can be
        // known while `zone_name` still names the zone being left. Wait for the new zone itself.
        if terminal.is_none()
            && !shutdown
            && gs.player_id != 0
            && gs.player_pos_known
            && gs.world.new_zone_applied
            && !gs.world.zone_in_failed
            && !gs.world.zone_name.is_empty()
            && *loaded_zone != gs.world.zone_name
        {
            // The load runs off the loop (F10). A zone change has already cleared the collision,
            // so the session is not ready until the install: admission refuses body commands
            // `not_ready`. A reload within the epoch keeps the previous collision until the swap,
            // so the body is never without one; as before F10, its start fences queued commands
            // and ends a running motion.
            self.control.set_ready(false);
            self.halt("loading_geometry", None);
            *loaded_zone = gs.world.zone_name.clone();
            if col.is_none() {
                *geometry = json!({"status":"unavailable","reason":"loading_geometry"});
            }
            // A load still running for another zone name is replaced and abandoned.
            abandon(loading, abandoned);
            *loading = Some(MapLoad {
                zone: loaded_zone.clone(),
                epoch: self.epoch,
                started: now,
                result: load(loaded_zone),
                expired: false,
            });
        }
        // Poll in the same frame that started it, so a load that is already done installs at once.
        // Past its deadline a load is not polled: the timeout wins even over a late success.
        let finished = loading.as_ref().filter(|load| !load.overdue(now, *load_deadline))
            .and_then(|load| match load.result.try_recv() {
                Ok(result) => Some(result),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Some(Loaded::Crashed("map load ended without a result".into()))
                }
            });
        if let Some(outcome) = finished {
            let result = match outcome {
                Loaded::Done(result) => result,
                // A panic or a failed thread start is an internal error at once, as before F10.
                Loaded::Crashed(reason) => return Err(reason),
            };
            // The deadline again, at the time of the receive: a result that arrived after it is
            // dropped, and the load stays pending and expired, so the timeout still fires.
            let received = Instant::now();
            let pending = loading.as_mut().expect("polled above");
            if pending.overdue(received, *load_deadline) {
                pending.expired = true;
            } else {
                let load = loading.take().expect("polled above");
                // Decide under the collision write lock, against the snapshot as it is now, not the
                // one this frame started from: the network owner may have begun another zone,
                // renamed this one or failed its entry since.
                // While a load is pending its epoch is the host's and its zone is `loaded_zone`
                // (every fence, rename and failed entry abandons it), and a load starts only for a
                // named zone, so these three checks are the ones that can fail.
                let mut shared = shared_collision.write().unwrap();
                let current = latest();
                let current_zone = load.epoch == current.epoch
                    && load.zone == current.name
                    && !current.entry_failed;
                if current_zone {
                    match result {
                        Ok((collision, metadata)) => {
                            *shared = Some(collision.clone());
                            *col = Some(collision);
                            *col_zone = load.zone;
                            *geometry = metadata;
                        }
                        Err(reason) => {
                            *geometry = json!({"status":"unavailable","reason":reason});
                        }
                    }
                } else {
                    // Not the current zone's: discard it and let a later frame start the right load.
                    loaded_zone.clear();
                }
            }
        }
        if self.body.is_none()
            && gs.player_id != 0
            && gs.player_pos_known
            && gs.world.new_zone_applied
            && col.is_some()
        {
            let pos = [gs.player_x, gs.player_y, gs.player_z];
            if pos.iter().all(|v| v.is_finite()) {
                self.body = Some(CharacterController::new(pos));
                self.heading = gs.player_heading;
            }
        }
        // Read after the fences and the geometry install, so readiness and the published ages
        // describe the same moment.
        let Link { tick_age, inbound_age, link_age, dropped } = link();
        // The collision must be the current zone's by the latest snapshot (and so by this frame's,
        // which `host_ready` checks for a failed entry):
        // a reload in the epoch keeps the previous zone's collision until the swap, and the network
        // owner may begin a zone change just after an install. Either way the host is not ready, so
        // no command is admitted and the body does not step until the swap or the next fence.
        let col_current = col.is_some() && {
            let current = latest();
            current.epoch == self.epoch && current.name == *col_zone && !current.entry_failed
        };
        let ready = terminal.is_none()
            && !shutdown
            && host_ready(gs, self, col_current, tick_age, link_age, dropped);
        let dead = player_dead(gs);
        self.control.set_dead(dead);
        if !ready { self.control.set_ready(false); }
        self.link_ready = ready;
        self.step(&gs, col.as_deref(), ready && !dead, now, dt);
        self.update_knowledge(&gs);
        // A completion that arrived during this tick is applied before the publish, after the fences.
        if self.drain_completions() {
            *publish_at = now;
        }
        if now >= *publish_at || (ready && !*published_ready_once) {
            let position = self.body.as_ref().map(|body| body.pos);
            self.published_position = position;
            let last_send = self.controller_slots.controller_view.lock().unwrap().last_position_send;
            // Read the clock after the record, so `sent_at_ms` can never exceed `clock_ms`.
            let state_now = Instant::now();
            let (nearby, truncated) = roster(&gs, position);
            let entities:Vec<_>=nearby.iter().map(|(distance,entity)|json!({"id":entity.spawn_id,"class_id":entity.class_id,"name":entity.name,"npc":entity.is_npc,"dead":entity.dead,
                "position":[entity.x,entity.y,entity.z],"distance":distance,"heading":entity.heading,"equipment":entity.equipment,"hp_pct":entity.hp_pct,"level":entity.level,
                "los":position.zip(col.as_ref()).map(|(p,c)|c.line_clear([p[0],p[1],p[2]+5.0],[entity.x,entity.y,entity.z+5.0],0.0)),"los_source":"local_native_static_geometry"})).collect();
            let mut state = json!({"clock_ms":clock_ms(started,state_now),"phase":if terminal.is_some(){"failed"}else if ready{"ready"}else{"not_ready"},"failure":terminal,
                "freshness":{"network_tick_age_ms":tick_age,"inbound_age_ms":inbound_age,"link_age_ms":link_age},
                "zone":{"id":gs.world.zone_id,"name":gs.world.zone_name,"instance_id":Value::Null},"geometry":geometry,
                "self":{"id":gs.player_id,"name":gs.player_name,"position":position,"position_source":"local_prediction_from_received_self_spawn",
                    "heading":self.heading,"on_ground":self.body.as_ref().map(|b|b.on_ground),"in_water":self.body.as_ref().map(|b|b.in_water),
                    "hp":{"value":gs.cur_hp,"max":gs.max_hp,"known":gs.max_hp>0,"confirmed":gs.hp_confirmed},"sitting":gs.sitting,
                    "last_position_send":position_send_json(last_send,started,state_now),
                    "target_id":gs.target_id,"attack_on":gs.auto_attack,"motion_active":self.active_motion().is_some(),"hold":gs.player_hold.map(|hold|json!({"reason":hold.reason.as_str(),"seconds":hold.secs}))},
                "nearby":{"available":position.is_some(),"complete":false,"scope":"received_roster_within_radius","radius":500,"limit":256,"truncated":truncated,"entities":entities},
                "inventory":{"known":gs.inventory_received,"revision":self.inventory_revision,"items":gs.inventory,"source":"received_with_local_prediction","coin":gs.coin,"coin_confirmed":gs.coin_confirmed},
                "merchant":{"known":gs.merchant_open.is_some(),"catalog_complete":false,"revision":self.merchant_revision,"open":gs.merchant_open,"items":gs.merchant_items},
                "policy":{"loot":"explicit_only","automatic_zone_crossing":false}
            });
            if let Some(me) = state["self"].as_object_mut() {
                me.extend(server_self_fields(&gs, started));
            }
            self.publish_state(state)?;
            *publish_at = now + Duration::from_millis(100);
        }
        self.control.set_ready(ready);
        *published_ready_once |= ready;
        if terminal.is_some() {
            // A zone that ended first has already fenced its commands with its own reason.
            // Settle commands that were admitted before shutdown closed admission.
            self.finish_session(gs);
        }
        Ok(ready)
    }
}
fn internal_error(detail: impl std::fmt::Display) -> Exit {
    tracing::error!("{detail}");
    Exit::new(ExitStatus::InternalError, None)
}

pub async fn run(profile: Profile, process: &Process) -> Exit {
    // Bind before opening any gameplay connection: a busy control port fails without logging in.
    let listener = match tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, profile.api_port)).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!("control bind failed: {error}");
            return Exit::new(ExitStatus::BindFailed, None);
        }
    };
    let bound_at = Instant::now();
    let api_port = match listener.local_addr() {
        Ok(address) => address.port(),
        Err(error) => return internal_error(error),
    };
    let (zone_failure, zone_failures) = tokio::sync::mpsc::unbounded_channel();
    let lifecycle = Arc::new(HeadlessLifecycle::new(zone_failure));
    process.bound(bound_at, Duration::from_millis(profile.ready_timeout_ms), api_port, lifecycle.clone());
    run_bound(profile, listener, bound_at, lifecycle, zone_failures, process).await
}

async fn run_bound(
    profile: Profile,
    listener: tokio::net::TcpListener,
    bound_at: Instant,
    lifecycle: Arc<HeadlessLifecycle>,
    zone_failures: tokio::sync::mpsc::UnboundedReceiver<u64>,
    process: &Process,
) -> Exit {
    let session = format!(
        "{}-{}",
        std::process::id(),
        match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(elapsed) => elapsed.as_nanos(),
            Err(error) => return internal_error(error),
        }
    );
    let wiring = Wiring::new(profile.maps_dir.clone());
    let maps_dir = profile.maps_dir.clone();
    // 65 536 terminal receipts kept in full, 1 048 576 identities, a 32 768-event buffer (design
    // A3, A4). The control owns the host clock so every `at_ms`, `clock_ms` and packet `at_ms`
    // share one origin.
    let control = match Control::new_at(session.clone(), profile.control_token.clone(), 65_536, 32_768, bound_at) {
        Ok(control) => control,
        Err(error) => return internal_error(error),
    };
    let started = control.started();
    let trace = eqoxide_net::packet_telemetry::SessionTrace::new(started);
    let control = control.with_packet_trace(trace.clone());
    let router = control.router();
    let api = tokio::spawn(async move { axum::serve(listener, router).await });
    let mut host = Host {
        control: control.clone(),
        command: wiring.command,
        controller_slots: wiring.controller,
        body: None,
        zone_in: Default::default(),
        epoch: 0,
        heading: 0.0,
        motion: None,
        ending_motion: None,
        attack_until: None,
        attack_start: None,
        attack_off_claim: None,
        halt_on_claim: None,
        action_ids: HashMap::new(),
        inventory_revision: 0,
        merchant_revision: 0,
        inventory_value: Value::Null,
        merchant_value: Value::Null,
        last_event: 0,
        last_echo: 0,
        completions: tokio::sync::mpsc::unbounded_channel(),
        last_combat: 0,
        last_death_count: 0,
        published_position: None,
        goto: None,
        rest_waits: Vec::new(),
        faces: Vec::new(),
        link_ready: false,
        jump: false,
        rest_request: None,
        dead_seen: false,
        server_position: Value::Null,
    };
    let (cancel_network, cancelled) = tokio::sync::oneshot::channel::<()>();
    let network_lifecycle = lifecycle.clone();
    let network_process = process.clone();
    let config = profile.login_config();
    let expected = profile.expected();
    let spawn = std::thread::Builder::new().name("headless-net".into()).spawn(move || {
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()
                .map_err(|error| internal_error(error))?;
            runtime.block_on(async {
                let session = eqoxide_net::transport::with_packet_trace(
                    trace,
                    eqoxide_net::login::run_login_flow_selected(
                        config, 1, wiring.slots, wiring.lifecycle, expected, &network_lifecycle,
                    ),
                );
                tokio::select! {
                    result = session => Ok(Some(result)),
                    _ = cancelled => Ok(None),
                }
            })
        }))
        .unwrap_or_else(|_| Ok(Some(LoginEnd::Gameplay(GameplayEnd::Panicked { logout_sent: false }))));
        match result {
            Ok(Some(end)) => network_process.network_ended(Ok(end)),
            Err(error) => network_process.network_ended(Err(error)),
            Ok(None) => {}
        }
    });
    if let Err(error) = spawn {
        host.finish_session(&wiring.snapshot.load());
        api.abort();
        return internal_error(error);
    }

    let exit = run_host(
        &mut host,
        &wiring.snapshot,
        &wiring.health,
        &wiring.collision,
        &lifecycle,
        zone_failures,
        process,
        &session,
        || api.is_finished(),
        off_loop_loader(move |zone| load_collision(&maps_dir, zone)),
    ).await;
    drop(cancel_network);
    api.abort();
    exit
}

/// A geometry load past its deadline, or too many abandoned loads still blocked, fails the zone as
/// a failed zone entry does: `login_failed` before the first Ready, `zone_failed` and
/// `session_lost` after it. Only if nothing else is ending the session: an exit already decided
/// this iteration is never overwritten, and `Process::host_timeout` refuses under its locks when
/// a network outcome is recorded or a logout has begun. The load's thread may stay blocked;
/// nothing waits for it.
#[allow(clippy::too_many_arguments)]
fn decide_map_timeout(
    exit: &mut Option<Exit>,
    frame: &mut Frame,
    now: Instant,
    ready_once: bool,
    epoch: u64,
    process: &Process,
    lifecycle: &HeadlessLifecycle,
    control: &Control,
) {
    if exit.is_some() || !frame.load_timed_out(now) {
        return;
    }
    let status = if ready_once { ExitStatus::SessionLost } else { ExitStatus::LoginFailed };
    let timeout = Exit::new(status, Some("map_load_timeout"));
    if process.host_timeout(&timeout, lifecycle) {
        frame.loading = None;
        if ready_once {
            control.publish_event(json!({"kind":"zone_failed","zone_epoch":epoch,"reason":"map_load_timeout"}));
        }
        *exit = Some(timeout);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_host(
    host: &mut Host,
    snapshot: &ipc::GameStateSnapshot,
    health: &ipc::NetHealthShared,
    collision: &SharedCollision,
    lifecycle: &HeadlessLifecycle,
    mut zone_failures: tokio::sync::mpsc::UnboundedReceiver<u64>,
    process: &Process,
    session: &str,
    api_ended: impl Fn() -> bool + Send,
    mut load: impl FnMut(&str) -> std::sync::mpsc::Receiver<Loaded> + Send,
) -> Exit {
    let control = host.control.clone();
    let load_deadline = map_load_deadline();
    let started = control.started();
    let mut interval = tokio::time::interval(Duration::from_millis(20));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut previous = Instant::now();
    let mut frame = Frame::new(previous);
    frame.load_deadline = load_deadline;
    let mut host_error = None;
    loop {
        interval.tick().await;
        let now = Instant::now();
        let dt = (now - previous).as_secs_f32().min(0.05);
        previous = now;
        let ready_once = lifecycle.ready_once.load(Ordering::Acquire);
        let mut exit = host_error.take();
        let terminal = process.poll_exit(now, &mut exit);
        let gs = snapshot.load_full();
        if ready_once {
            while let Ok(epoch) = zone_failures.try_recv() {
                control.publish_event(json!({"kind":"zone_failed","zone_epoch":epoch}));
            }
        }
        if api_ended() {
            Exit::consider(&mut exit, internal_error("control HTTP server ended"));
        }
        // The stream owner keeps it through emergency logout before publishing network_panic.
        if terminal.is_none() {
            if let Some(panic_started) = lifecycle.panic_started() {
                control.close_admission();
                if panic_started.elapsed() < LOGOUT_DEADLINE {
                    continue;
                }
                Exit::consider(&mut exit, Exit::new(ExitStatus::NetworkPanic, None));
            }
        }
        let link = || {
            // Gameplay catches a panic and attempts logout before reporting its cause.
            let health = health.lock().unwrap_or_else(|poison| poison.into_inner());
            Link {
                tick_age: health.last_tick.elapsed().as_millis() as u64,
                inbound_age: health.last_packet.elapsed().as_millis() as u64,
                link_age: health.last_datagram.elapsed().as_millis() as u64,
                dropped: health.session_drop.is_some(),
            }
        };
        let in_shutdown = || exit.is_some() || lifecycle.logout().is_some();
        let frame_result = if terminal.is_none() && exit.is_some() {
            // This iteration exits. Leave outstanding claims for finish_session to settle
            // against the latest snapshot, without a shutdown fence using the captured one.
            control.close_admission();
            Ok(Ok(false))
        } else {
            std::panic::catch_unwind(AssertUnwindSafe(|| {
                if let Some(reason) = &terminal {
                    control.close_admission();
                    control.publish_event(json!({"kind":"session_ended","reason":reason}));
                    frame.publish_at = now;
                }
                // Apply completed outcomes before the frame can fence their receipts.
                host.control.poll_claims(now);
                if host.drain_completions() {
                    frame.publish_at = now;
                }
                if terminal.is_some() {
                    host.halt("network_ended", None);
                    control.set_ready(false);
                }
                host.frame(
                    &gs, &mut frame, &terminal, &in_shutdown, &link, now, dt, started,
                    collision, &mut load, &|| ZoneNow::of(&snapshot.load()),
                )
            }))
        };
        let ready = match frame_result {
            Ok(Ok(ready)) => ready,
            Ok(Err(error)) => {
                Exit::consider(&mut exit, internal_error(error));
                false
            }
            Err(_) => {
                Exit::consider(&mut exit, internal_error("host frame panicked"));
                false
            }
        };
        // A frame can still take long (a slow publish, a stalled lock). Re-read the network
        // outcome before a timeout wins, and finish against its latest snapshot if it arrived
        // during the frame.
        let latest_terminal = process.poll_exit(Instant::now(), &mut exit);
        if latest_terminal.is_none()
            && lifecycle.panic_started().is_some_and(|at| at.elapsed() < LOGOUT_DEADLINE)
        {
            control.close_admission();
            continue;
        }
        // The map-load timeout, now that the network outcome has been re-polled (`poll_exit`
        // also fills `exit` whenever it returns a terminal outcome).
        decide_map_timeout(&mut exit, &mut frame, Instant::now(), ready_once, host.epoch, process, lifecycle, &control);
        if let Some(exit) = exit {
            process.host_ending(&exit);
            if terminal.is_none() {
                if let Some(reason) = latest_terminal {
                    control.close_admission();
                    control.publish_event(json!({"kind":"session_ended","reason":reason}));
                }
            }
            host.finish_session(&snapshot.load());
            break exit;
        }
        let ready = ready && lifecycle.logout().is_none();
        if ready && !ready_once {
            process.announce_ready(session, host.epoch);
        }
        if lifecycle.logout().is_none()
            && AssertUnwindSafe(async {
                for command in control.drain_actions() {
                    host.dispatch(command, &gs, ready, now).await;
                }
            }).catch_unwind().await.is_err() {
            host_error = Some(internal_error("host command dispatch panicked"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eqoxide_zone_geometry::collision::ServerTriangle;
    #[tokio::test]
    async fn host_rechecks_network_outcome_before_returning_a_frame_error() {
        let wiring = Wiring::new("/unused".into());
        let mut host = host_with_wiring(&wiring);
        let mut gs = GameState::new();
        gs.player_id = 1;
        gs.player_pos_known = true;
        gs.world.new_zone_applied = true;
        gs.world.zone_name = "fixture".into();
        wiring.snapshot.store(Arc::new(gs));

        let process = Process::default();
        let (events, zone_failures) = tokio::sync::mpsc::unbounded_channel();
        let lifecycle = HeadlessLifecycle::new(events);
        let exit = run_host(
            &mut host,
            &wiring.snapshot,
            &wiring.health,
            &wiring.collision,
            &lifecycle,
            zone_failures,
            &process,
            "fixture",
            || false,
            inline_loader(|_| {
                process.network_ended(Ok(LoginEnd::Gameplay(GameplayEnd::Panicked { logout_sent: true })));
                panic!("test frame panic after the network reports its outcome");
            }),
        ).await;

        assert_eq!(exit.status, ExitStatus::NetworkPanic);
        assert!(host.control.is_closed());
    }

    async fn queued_off(wiring: &Wiring, epoch: u64) -> Host {
        let mut host = host_with_wiring(wiring);
        host.epoch = epoch;
        host.control.publish_state(epoch, json!({})).unwrap();
        host.control.set_ready(true);
        super::execution_claim_tests::put(&host.control, "off", json!({"kind":"attack_off"})).await;
        let command = host.control.drain_actions().pop().unwrap();
        let gs = GameState::new();
        host.dispatch(command, &gs, true, Instant::now()).await;
        assert_eq!(host.control.command("off").unwrap().status, Status::Accepted);
        host
    }

    #[tokio::test]
    async fn a_terminal_outcome_during_a_frame_uses_its_new_epoch() {
        let wiring = Wiring::new("/unused".into());
        let mut host = queued_off(&wiring, 1).await;
        let mut gs = GameState::new();
        gs.zone_epoch = 1;
        gs.player_id = 1;
        gs.player_pos_known = true;
        gs.world.new_zone_applied = true;
        gs.world.zone_name = "fixture".into();
        wiring.snapshot.store(Arc::new(gs));

        let process = Process::default();
        let (events, failures) = tokio::sync::mpsc::unbounded_channel();
        let lifecycle = HeadlessLifecycle::new(events);
        run_host(
            &mut host, &wiring.snapshot, &wiring.health, &wiring.collision, &lifecycle,
            failures, &process, "fixture", || false, inline_loader(|_| {
                let mut final_state = GameState::new();
                final_state.zone_epoch = 2;
                wiring.snapshot.store(Arc::new(final_state));
                process.network_ended(Ok(LoginEnd::Gameplay(GameplayEnd::Panicked { logout_sent: true })));
                Err("fixture geometry load".into())
            }),
        ).await;
        assert!(host.control.is_closed());
        let receipt = host.control.command("off").unwrap();
        assert_eq!((receipt.status, receipt.reason.as_deref()), (Status::Refused, Some("stale_zone_epoch_before_dispatch")));
    }

    #[tokio::test]
    async fn http_exit_reloads_epoch_before_settling_a_pending_off() {
        let wiring = Wiring::new("/unused".into());
        let mut host = queued_off(&wiring, 1).await;
        let mut old = GameState::new();
        old.zone_epoch = 1;
        wiring.snapshot.store(Arc::new(old));
        let (events, failures) = tokio::sync::mpsc::unbounded_channel();
        let exit = run_host(
            &mut host, &wiring.snapshot, &wiring.health, &wiring.collision,
            &HeadlessLifecycle::new(events), failures, &Process::default(), "fixture",
            || {
                let mut new = GameState::new();
                new.zone_epoch = 2;
                wiring.snapshot.store(Arc::new(new));
                true
            },
            inline_loader(|_| unreachable!("HTTP exit before loading geometry")),
        ).await;
        assert_eq!(exit.status, ExitStatus::InternalError);
        let receipt = host.control.command("off").unwrap();
        assert_eq!((receipt.status, receipt.reason.as_deref()), (Status::Refused, Some("stale_zone_epoch_before_dispatch")));
    }

    #[tokio::test]
    async fn a_publication_error_still_finishes_the_session() {
        let wiring = Wiring::new("/unused".into());
        let mut host = queued_off(&wiring, 2).await;
        host.epoch = 1;
        let mut gs = GameState::new();
        gs.zone_epoch = 1;
        wiring.snapshot.store(Arc::new(gs));
        let (events, failures) = tokio::sync::mpsc::unbounded_channel();
        let exit = run_host(
            &mut host, &wiring.snapshot, &wiring.health, &wiring.collision,
            &HeadlessLifecycle::new(events), failures, &Process::default(), "fixture",
            || false, inline_loader(|_| unreachable!("no geometry load")),
        ).await;
        assert_eq!(exit.status, ExitStatus::InternalError);
        assert!(host.control.is_closed());
        assert_eq!(host.control.command("off").unwrap().status, Status::Refused);
    }

    #[tokio::test]
    async fn logout_deadline_finishes_the_session_with_a_claimed_off() {
        let wiring = Wiring::new("/unused".into());
        let mut host = queued_off(&wiring, 1).await;
        let mut gs = GameState::new();
        gs.zone_epoch = 1;
        wiring.snapshot.store(Arc::new(gs));
        assert_eq!(host.command.take_attack_request(Some(1)).unwrap().explicit.len(), 1);
        let process = Process::default();
        let (events, failures) = tokio::sync::mpsc::unbounded_channel();
        let lifecycle = Arc::new(HeadlessLifecycle::new(events));
        let now = Instant::now();
        process.bound(now, Duration::from_secs(60), 1, lifecycle.clone());
        lifecycle.signal_logout(now - LOGOUT_DEADLINE);
        let exit = run_host(
            &mut host, &wiring.snapshot, &wiring.health, &wiring.collision,
            &lifecycle, failures, &process, "fixture", || false, inline_loader(|_| unreachable!("logout deadline")),
        ).await;
        assert_eq!(exit.status, ExitStatus::LogoutIncomplete);
        let receipt = host.control.command("off").unwrap();
        assert_eq!((receipt.status, receipt.reason.as_deref()), (Status::Unknown, Some("not_ready")));
        assert!(host.control.is_closed());
    }

    #[test]
    fn finish_session_closes_a_poisoned_journal() {
        let mut host = host();
        host.control.poison_journal();
        host.finish_session(&GameState::new());
        assert!(host.control.is_closed());
    }

    #[test]
    fn watchdog_exits_while_map_read_is_blocked() {
        use std::process::{Command, Stdio};
        const MAP_DIR: &str = "EQOXIDE_TEST_BLOCKED_MAP_DIR";
        const QUEUE_FAILURE: &str = "EQOXIDE_TEST_BLOCKED_MAP_FAILURE";
        if let Some(dir) = std::env::var_os(MAP_DIR) {
            let dir = std::path::PathBuf::from(dir);
            let mut host = host();
            let process = Process::default();
            process.start_watchdog().unwrap();
            let (events, _) = tokio::sync::mpsc::unbounded_channel();
            let lifecycle = Arc::new(HeadlessLifecycle::new(events));
            let mut gs = GameState::new();
            gs.player_id = 1;
            gs.player_pos_known = true;
            gs.world.new_zone_applied = true;
            gs.world.zone_name = "blocked".into();
            let started = Instant::now();
            let mut frame = Frame::new(started);
            process.bound(started, Duration::from_millis(250), 1, lifecycle);
            let mut exit = None;
            let terminal = process.poll_exit(started, &mut exit);
            assert!(terminal.is_none() && exit.is_none());

            let _ = host.frame(
                &gs, &mut frame, &terminal, &|| false,
                &|| Link { tick_age: 0, inbound_age: 0, link_age: 0, dropped: false },
                started, 0.02, started, &Arc::new(std::sync::RwLock::new(None)),
                // Load on the frame's own thread: this test pins the watchdog as the backstop for
                // any blocked host, which F10 no longer makes the map read.
                &mut inline_loader(|zone| {
                    if std::env::var_os(QUEUE_FAILURE).is_some() {
                        process.network_ended(Ok(LoginEnd::Failed {
                            zone_entry: true, detail: "fixture zone-entry failure".into(),
                        }));
                    }
                    std::fs::write(dir.join("loading"), b"").unwrap();
                    load_collision(&dir, zone)
                }),
                &|| ZoneNow::of(&gs),
            );
            panic!("the FIFO map read should stay blocked");
        }

        for (queued, code, status) in [(false, 7, "never_ready"), (true, 4, "login_failed")] {
            let dir = tempfile::tempdir().unwrap();
            assert!(Command::new("mkfifo").arg(dir.path().join("blocked.map"))
                .status().unwrap().success());
            let mut child = Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", "runtime::tests::watchdog_exits_while_map_read_is_blocked", "--nocapture", "--quiet"])
                .env(MAP_DIR, dir.path()).stdout(Stdio::piped()).stderr(Stdio::piped());
            if queued {
                child.env(QUEUE_FAILURE, "1");
            }
            let mut child = child.spawn().unwrap();
            let limit = Instant::now() + Duration::from_secs(4);
            loop {
                if child.try_wait().unwrap().is_some() {
                    break;
                }
                if Instant::now() >= limit {
                    child.kill().unwrap();
                    let output = child.wait_with_output().unwrap();
                    panic!("watchdog did not exit while the map read was blocked: {output:?}");
                }
                std::thread::sleep(Duration::from_millis(10));
            }

            let output = child.wait_with_output().unwrap();
            assert!(dir.path().join("loading").exists(), "host did not start reading the map: {output:?}");
            assert_eq!(output.status.code(), Some(code), "{output:?}");
            let stdout = std::str::from_utf8(&output.stdout).unwrap();
            let mut records = stdout.lines().filter_map(|line| line.strip_prefix("EQOXIDE_EXIT "));
            let record: Value = serde_json::from_str(records.next().expect("watchdog exit record")).unwrap();
            assert!(records.next().is_none());
            assert_eq!(record["status"], status);
            assert!(record["clock_ms"].as_u64().unwrap() >= 250);
            if queued {
                assert_eq!(record["reason"], "zone_entry");
            }
        }
    }

    pub(super) fn host() -> Host {
        host_with_wiring(&Wiring::new("/unused".into()))
    }

    thread_local! {
        /// Replaces `MAP_LOAD_DEADLINE` for a `run_host` started on this thread.
        pub(crate) static MAP_LOAD_DEADLINE_FOR_TEST: std::cell::Cell<Option<Duration>> =
            const { std::cell::Cell::new(None) };
    }

    /// A loader that runs `load` inside the frame that starts it, as every load ran before F10, so
    /// its result is installed in that same frame.
    pub(super) fn inline_loader(
        mut load: impl FnMut(&str) -> LoadResult,
    ) -> impl FnMut(&str) -> std::sync::mpsc::Receiver<Loaded> {
        move |zone| {
            let (result, receiver) = std::sync::mpsc::sync_channel(1);
            let _ = result.send(Loaded::Done(load(zone)));
            receiver
        }
    }

    pub(super) fn host_with_wiring(wiring: &Wiring) -> Host {
        Host {
            control: Control::new("test-session".into(), "test-credential".into(), 16, 32).unwrap(),
            command: wiring.command.clone(),
            controller_slots: wiring.controller.clone(),
            body: Some(CharacterController::new([0.0, 0.0, 0.0])),
            zone_in: Default::default(),
            epoch: 1,
            heading: 0.0,
            motion: None,
            ending_motion: None,
            attack_until: None,
            attack_start: None,
            attack_off_claim: None,
            halt_on_claim: None,
            action_ids: HashMap::new(),
                inventory_revision: 0,
            merchant_revision: 0,
            inventory_value: Value::Null,
            merchant_value: Value::Null,
            last_event: 0,
            last_echo: 0,
        completions: tokio::sync::mpsc::unbounded_channel(),
        last_combat: 0,
        last_death_count: 0,
        published_position: None,
        goto: None,
        rest_waits: Vec::new(),
        faces: Vec::new(),
        link_ready: false,
        jump: false,
        rest_request: None,
        dead_seen: false,
        server_position: Value::Null,
        }
    }
    pub(super) fn floor() -> Collision {
        Collision::from_server_triangles(
            vec![
                ServerTriangle([
                    [-100.0, -100.0, 0.0],
                    [100.0, -100.0, 0.0],
                    [100.0, 100.0, 0.0],
                ]),
                ServerTriangle([
                    [-100.0, -100.0, 0.0],
                    [100.0, 100.0, 0.0],
                    [-100.0, 100.0, 0.0],
                ]),
            ],
            32.0,
        )
        .unwrap()
    }
    #[test]
    fn movement_and_attack_expire_without_a_caller() {
        let mut host = host();
        let col = floor();
        let start = Instant::now();
        let mut gs = GameState::new();
        gs.zone_epoch = 1;
        gs.world.zone_name = "synthetic".into();
        host.motion = Some(Motion {
            id: "one".into(),
            wish: [1.0, 0.0],
            until: start + Duration::from_millis(200),
        });
        host.attack_until = Some(start + Duration::from_millis(200));
        host.step(
            &gs,
            Some(&col),
            true,
            start + Duration::from_millis(100),
            0.1,
        );
        let moving = host.body.as_ref().unwrap().pos;
        assert!(moving[0] > 0.0);
        for i in 2..20 {
            host.step(
                &gs,
                Some(&col),
                true,
                start + Duration::from_millis(i * 100),
                0.1,
            );
        }
        assert_eq!(host.body.as_ref().unwrap().pos, moving);
        assert!(host.motion.is_none());
        assert!(host.attack_until.is_none());
        assert_eq!(host.command.take_attack(), Some(false));
    }
    #[test]
    fn network_loss_clears_wish_and_does_not_initialize_a_body() {
        let mut host = host();
        host.body = None;
        let now = Instant::now();
        host.motion = Some(Motion {
            id: "move".into(),
            wish: [1.0, 0.0],
            until: now + Duration::from_secs(2),
        });
        host.attack_until = Some(now + Duration::from_secs(5));
        host.step(&GameState::new(), None, false, now, 0.02);
        assert!(host.body.is_none());
        assert!(host.motion.is_none());
        assert!(host.attack_until.is_none());
        assert!(
            !host
                .controller_slots
                .controller_view
                .lock()
                .unwrap()
                .initialized
        );
    }
    /// central-vgwu: the step count tells the net streamer a physics step happened; a tick with
    /// no collision does not step the body and must not count.
    #[test]
    fn controller_view_counts_only_real_physics_steps() {
        let mut host = host();
        let col = floor();
        let mut gs = GameState::new();
        gs.zone_epoch = 1;
        fn host_step_seq(host: &Host) -> u64 {
            host.controller_slots.controller_view.lock().unwrap().step_seq
        }
        host.step(&gs, Some(&col), true, Instant::now(), 0.02);
        host.step(&gs, Some(&col), true, Instant::now(), 0.02);
        assert_eq!(host_step_seq(&host), 2);
        host.step(&gs, None, true, Instant::now(), 0.02);
        assert_eq!(host_step_seq(&host), 2, "an unstepped republish is not a step");
    }
    /// central-vgwu: the host reports which correction it applied, with the first position after
    /// applying it, so the net streamer can tell an adopted correction from a stale view.
    #[test]
    fn host_publishes_the_correction_it_adopted() {
        let mut host = host();
        let col = floor();
        let mut gs = GameState::new();
        gs.zone_epoch = 1;
        {
            let mut view = host.controller_slots.controller_view.lock().unwrap();
            view.correction_issued = 3;
            *host.controller_slots.pos_correction.lock().unwrap() = Some([40.0, 0.0, 0.0]);
        }
        host.step(&gs, Some(&col), true, Instant::now(), 0.02);
        let view = host.controller_slots.controller_view.lock().unwrap().clone();
        assert_eq!(view.correction_adopted, 3);
        assert!((view.pos[0] - 40.0).abs() < 0.01, "published with the corrected position");
    }
    /// central-vgwu review round 4: a step that took an older correction must not roll back a
    /// later one that zone entry settled while the step ran.
    #[test]
    fn an_in_flight_step_cannot_roll_back_a_settled_correction() {
        let mut host = host();
        let col = floor();
        let mut gs = GameState::new();
        gs.zone_epoch = 1;
        {
            let mut view = host.controller_slots.controller_view.lock().unwrap();
            view.correction_issued = 1;
            *host.controller_slots.pos_correction.lock().unwrap() = Some([40.0, 0.0, 0.0]);
        }
        // The race's end state: zone entry has already settled correction 2 while this step
        // holds correction 1, stamped with the count it read when it took the slot.
        host.controller_slots.controller_view.lock().unwrap().correction_adopted = 2;
        host.step(&gs, Some(&col), true, Instant::now(), 0.02);
        let view = host.controller_slots.controller_view.lock().unwrap().clone();
        assert_eq!(view.correction_adopted, 2, "adoption never moves backwards");
    }
    fn rat(id: u32, x: f32) -> eqoxide_core::game_state::Entity {
        eqoxide_core::game_state::make_entity(id, "a_rat", x, 0.0, 0.0, true)
    }
    /// central-6ly1.8: range checks and the roster measure from the published position, not from
    /// the net mirror `gs.player_x`, which can hold a different value (a server echo, a correction
    /// not yet adopted).
    #[test]
    fn range_checks_and_roster_use_the_published_position() {
        let mut gs = GameState::new();
        gs.player_pos_known = true;
        gs.player_x = 1000.0; // the mirror disagrees with the body
        gs.world.entities.insert(7, rat(7, 25.0));
        for id in (8..40).rev() {
            gs.world.entities.insert(id, rat(id, 10.0));
        }
        let me = Some([0.0, 0.0, 0.0]);
        assert_eq!(require_live_entity(&gs, me, 7, 30.0), Ok(()), "25 units from the body is in range");
        assert_eq!(require_live_entity(&gs, None, 7, 30.0), Err("entity_out_of_range"));
        let (nearby, truncated) = roster(&gs, me);
        let order: Vec<_> = nearby.iter().map(|(_, e)| e.spawn_id).collect();
        let mut expected: Vec<u32> = (8..40).collect();
        expected.push(7);
        assert_eq!(order, expected, "nearest first, ties by spawn ID");
        assert_eq!(nearby.last().unwrap().0, 25.0, "and each entry carries its distance");
        assert!(!truncated);
        assert!(roster(&gs, None).0.is_empty());
    }
    /// central-6ly1.8: a dispatched command measures range from the position the last state
    /// publication showed, not from the body (which steps between publications) or the mirror.
    ///
    /// MUTATION CHECK: set `me` in `dispatch` from `self.body` or from `gs.player_x` → RED.
    #[tokio::test]
    async fn dispatch_measures_range_from_the_published_position() {
        use tower::ServiceExt;
        let mut host = host();
        host.control.publish_state(1, json!({})).unwrap();
        host.control.set_ready(true);
        host.body = Some(CharacterController::new([1000.0, 0.0, 0.0]));
        host.published_position = Some([0.0, 0.0, 0.0]);
        let mut gs = GameState::new();
        gs.zone_epoch = 1;
        gs.player_x = -1000.0;
        gs.world.entities.insert(7, rat(7, 25.0));
        let body = json!({"session":"test-session","zone_epoch":1,"operation":{"kind":"target","entity_id":7}});
        let request = axum::http::Request::builder().method("PUT").uri("/v2/player/commands/t1")
            .header("authorization", "Bearer test-credential").header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string())).unwrap();
        let response = host.control.router().oneshot(request).await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
        for command in host.control.drain_actions() {
            host.dispatch(command, &gs, true, Instant::now()).await;
        }
        let receipt = host.control.command("t1").unwrap();
        assert_ne!(receipt.status, Status::Refused,
            "25 units from the published position is in range: {receipt:?}");
    }
    /// central-6ly1.8: no ordinary command runs before a publication has shown the position its
    /// range checks measure from.
    ///
    /// MUTATION CHECK: drop `host.published_position.is_some()` from `host_ready` → RED.
    #[test]
    fn readiness_waits_for_a_published_position() {
        let mut host = host();
        let mut gs = GameState::new();
        gs.player_id = 1;
        gs.player_pos_known = true;
        assert!(!host_ready(&gs, &host, true, 0, 0, false));
        host.published_position = Some([0.0; 3]);
        assert!(host_ready(&gs, &host, true, 0, 0, false));
    }
    /// central-6ly1.8: the server's view of self beside the prediction, and the vitals.
    #[test]
    fn state_publishes_server_position_corrections_and_vitals() {
        use eqoxide_core::game_state::{ServerCorrection, ServerPositionSource, ServerSelfPosition};
        let started = Instant::now();
        let at = started + Duration::from_millis(250);
        let mut gs = GameState::new();
        gs.world.new_zone_applied = true;
        gs.server_self_position = Some(ServerSelfPosition {
            pos: [1.0, 2.0, 3.0], heading: 90.0, source: ServerPositionSource::Correction, at });
        gs.server_corrections = 2;
        gs.last_server_correction = Some(ServerCorrection { from: [0.0; 3], to: [1.0, 2.0, 3.0], at });
        gs.player_level = 4;
        gs.cur_mana = 10;
        gs.max_mana = 20;
        gs.died_at = Some(at);
        gs.player_dead_since = Some(at);
        gs.killed_by = "something".into();
        gs.killer_id = Some(55);
        let f = server_self_fields(&gs, started);
        assert_eq!(f["server_position"], json!({"position":[1.0,2.0,3.0],"heading":90.0,"source":"server_correction","at_ms":250}));
        assert_eq!(f["corrections"], json!({"count":2,"last":{"from":[0.0,0.0,0.0],"to":[1.0,2.0,3.0],"at_ms":250}}));
        assert_eq!(f["level"], 4);
        assert_eq!(f["mana"], json!({"value":10,"max":20,"known":true}));
        assert_eq!(f["dead"], true);
        assert_eq!(f["killer"], json!({"id":55,"name":null}), "the id survives an unknown name");
        gs.killer_is_self = true;
        gs.player_id = 56; // re-entered under a new spawn ID: still a self-inflicted death
        gs.player_name = "Me".into();
        assert_eq!(server_self_fields(&gs, started)["killer"], json!({"id":55,"name":"Me"}),
            "a self-inflicted death names the player without changing killed_by");
        assert_eq!(f["server_position"]["source"], "server_correction");
        gs.world.new_zone_applied = false;
        assert_eq!(server_self_fields(&gs, started)["server_position"], Value::Null,
            "a self spawn that arrived before OP_NewZone is not paired with the old zone");
    }
    /// central-6ly1.8: each received swing becomes one structured event, and a death one `died`.
    #[test]
    fn combat_and_death_are_published_once_each() {
        use eqoxide_core::game_state::{CombatRecord, CombatResult};
        let mut host = host();
        let mut gs = GameState::new();
        gs.player_id = 1;
        gs.player_name = "Me".into();
        gs.world.entities.insert(7, rat(7, 5.0));
        let swing = |id| CombatRecord { id, source_id: 1, target_id: 7, amount: 3, spell_id: (id == 2).then_some(13),
            damage_type: 1, result: CombatResult::Hit, source_name: Some("Me".into()),
            target_name: Some("a_rat".into()), trace_n: None, zone_epoch: 1, at: Instant::now() };
        gs.combat_records.push_back(swing(1));
        gs.combat_records.push_back(swing(2));
        host.update_knowledge(&gs);
        host.update_knowledge(&gs);
        gs.died_at = Some(Instant::now());
        gs.death_count = 1;
        gs.killer_id = Some(7);
        gs.killed_by = "a_rat".into();
        // The roster now names spawn 7 differently: the record keeps the name from its packet.
        gs.world.entities.get_mut(&7).unwrap().name = "a_guard".into();
        host.update_knowledge(&gs);
        host.update_knowledge(&gs);
        let batch = host.control.events_after_for_test(0);
        let kinds: Vec<_> = batch.iter().map(|e| e["kind"].as_str().unwrap().to_owned()).collect();
        assert_eq!(kinds, vec!["combat", "combat", "died"]);
        assert_eq!(batch[0], json!({"kind":"combat","source":"received_packet","record_id":1,"zone_epoch":1,
            "source_id":1,"target_id":7,"source_name":"Me","target_name":"a_rat","amount":3,"spell_id":null,
            "damage_type":1,"result":"hit"}));
        assert_eq!(batch[2]["killer"], json!({"id":7,"name":"a_rat"}));
        assert_eq!(batch[1]["spell_id"], 13, "the spell ID is published");
        assert_eq!(batch[2]["death_count"], 1);

        // Records evicted before the host saw them, and two deaths between reads, are reported.
        gs.combat_records.clear();
        gs.combat_records.push_back(swing(9));
        gs.death_count = 3;
        host.update_knowledge(&gs);
        let batch = host.control.events_after_for_test(0);
        let tail: Vec<_> = batch[3..].iter().map(|e| (e["kind"].as_str().unwrap().to_owned(),
            e.get("source").and_then(Value::as_str).unwrap_or_default().to_owned(),
            e.get("count").cloned().unwrap_or(Value::Null))).collect();
        assert_eq!(tail, vec![
            ("source_events_dropped".to_owned(), "combat".to_owned(), json!(6)),
            ("combat".to_owned(), "received_packet".to_owned(), Value::Null),
            ("source_events_dropped".to_owned(), "death".to_owned(), json!(1)),
            ("died".to_owned(), "received_packet".to_owned(), Value::Null),
        ]);
    }
    #[test]
    fn state_publishes_the_last_position_send() {
        use eqoxide_core::game_state::{PositionSend, PositionSendReason};
        let started = Instant::now();
        assert_eq!(position_send_json(None, started, started), Value::Null);
        let at = started + Duration::from_millis(1500);
        let sent = Some(PositionSend {
            seq: 41, pos: [1.0, 2.0, 3.0], delta: [0.0; 3], heading: 90.0, animation: 0,
            reason: PositionSendReason::Rest, at,
        });
        assert_eq!(
            position_send_json(sent, started, at + Duration::from_millis(20)),
            json!({"sequence":41,"position":[1.0,2.0,3.0],"delta":[0.0,0.0,0.0],"heading":90.0,
                "animation":0,"reason":"rest","sent_at_ms":1500,"age_ms":20,"delivery_confirmed":false})
        );
    }
    #[test]
    fn fenced_controller_cannot_stream_previous_zone() {
        let mut host = host();
        let col = floor();
        let mut gs = GameState::new();
        gs.zone_epoch = 1;
        host.controller_slots
            .controller_view
            .lock()
            .unwrap()
            .zone_epoch = Some(2);
        host.step(&gs, Some(&col), true, Instant::now(), 0.02);
        assert!(
            !host
                .controller_slots
                .controller_view
                .lock()
                .unwrap()
                .initialized
        );
    }
}

#[cfg(test)]
mod transaction_admission_tests {
    use super::*;
    #[tokio::test]
    async fn refused_transaction_does_not_poison_later_work() {
        let wiring = Wiring::new("/unused".into());
        let mut host = Host {
            control: Control::new("s".into(), "credential".into(), 8, 16).unwrap(),
            command: wiring.command,
            controller_slots: wiring.controller,
            body: None,
            zone_in: Default::default(),
            epoch: 1,
            heading: 0.0,
            motion: None,
            ending_motion: None,
            attack_until: None,
            attack_start: None,
            attack_off_claim: None,
            halt_on_claim: None,
            action_ids: HashMap::new(),
                inventory_revision: 0,
            merchant_revision: 0,
            inventory_value: Value::Null,
            merchant_value: Value::Null,
            last_event: 0,
            last_echo: 0,
        completions: tokio::sync::mpsc::unbounded_channel(),
        last_combat: 0,
        last_death_count: 0,
        published_position: None,
        goto: None,
        rest_waits: Vec::new(),
        faces: Vec::new(),
        link_ready: false,
        jump: false,
        rest_request: None,
        dead_seen: false,
        server_position: Value::Null,
        };
        let mut gs = GameState::new();
        gs.inventory_received = true;
        host.control
            .publish_state(1, json!({"phase":"ready"}))
            .unwrap();
        host.control.set_ready(true);
        for (index, operation) in [
            Operation::Sell {
                slot: 23,
                quantity: 1,
            },
            Operation::InventoryMove {
                from_slot: 23,
                to_slot: 24,
                quantity: 1,
            },
        ]
        .into_iter()
        .enumerate()
        {
            use tower::ServiceExt;
            let id = format!("rejected-{index}");
            let request = crate::control::CommandRequest {
                session: "s".into(),
                zone_epoch: 1,
                inventory_revision: Some(0),
                merchant_revision: Some(0),
                operation: operation.clone(),
            };
            host.control
                .router()
                .oneshot(
                    axum::http::Request::builder()
                        .method("PUT")
                        .uri(format!("/v2/player/commands/{id}"))
                        .header("authorization", "Bearer credential")
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(
                            serde_json::to_vec(&request).unwrap(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            let admitted = host
                .control
                .drain_actions()
                .pop()
                .expect("admitted test transaction");
            host.dispatch(admitted, &gs, true, Instant::now()).await;
            assert!(host.control.state()["transactions_blocked_until_relog"] == false);
        }
        // A command accepted into a mailbox can still be definitively rejected before send.
        let tracker = host.command.actions();
        let context = tracker.begin_for_zone("inventory", 1);
        assert!(
            context
                .scope(async { host.command.request_inventory_move(23, 24) })
                .await
        );
        host.action_ids
            .insert(context.id(), "queued-tx".into());
        tracker.set_zone_epoch(2);
        assert!(host.command.take_inventory_move().is_none());
        host.update_knowledge(&gs);
        assert!(host.control.state()["transactions_blocked_until_relog"] == false);
    }
}

#[cfg(test)]
mod execution_claim_tests {
    use super::*;
    use tower::ServiceExt;
    pub(super) async fn put(control: &Control, id: &str, operation: Value) {
        control
            .router()
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri(format!("/v2/player/commands/{id}"))
                    .header("authorization", "Bearer test-credential")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        json!({
                "session":"test-session","zone_epoch":control.state()["zone_epoch"],"operation":operation})
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn superseded_drained_attack_never_enters_network_mailbox() {
        let mut host = super::tests::host();
        host.control.publish_state(1, json!({})).unwrap();
        host.control.set_ready(true);
        put(
            &host.control,
            "attack",
            json!({"kind":"attack","lease_ms":1000}),
        )
        .await;
        let attack = host.control.drain_actions().pop().unwrap();
        put(&host.control, "off", json!({"kind":"attack_off"})).await;
        let mut gs = GameState::new();
        gs.target_id = Some(7);
        gs.upsert_entity(eqoxide_core::game_state::make_entity(
            7, "rat", 0.0, 0.0, 0.0, true,
        ));
        host.dispatch(attack, &gs, true, Instant::now()).await;
        assert!(host.command.take_attack().is_none());
        assert_eq!(
            host.control.command("attack").unwrap().status,
            Status::Refused
        );
    }
    #[tokio::test]
    async fn stale_awaited_buy_returns_definite_refusal_and_releases_transaction_latch() {
        let mut host = super::tests::host();
        host.control.publish_state(1, json!({})).unwrap();
        host.control.set_ready(true);
        put(
            &host.control,
            "buy",
            json!({"kind":"buy","slot":1,"quantity":1}),
        )
        .await;
        host.control.drain_actions();
        host.control.mark_dispatched("buy").unwrap();
        let tracker = host.command.actions();
        let context = tracker.begin_for_zone("buy", 1);
        let (tx, rx) = tokio::sync::oneshot::channel();
        assert!(
            context
                .scope(async { host.command.request_buy_await(7, 1, tx) })
                .await
        );
        tracker.set_zone_epoch(2);
        assert!(host.command.take_buy_await().is_none());
        host.apply_completion(await_outcome("buy".into(), rx, "server_buy_receipt").await);
        assert!(host.control.state()["transactions_blocked_until_relog"] == false);
        assert_eq!(host.control.command("buy").unwrap().status, Status::Refused);
    }

    /// central-6ly1.1 review: a buy fenced to `unknown` keeps transactions blocked even if its
    /// server receipt arrives later; the receipt is terminal, and so is the uncertainty.
    #[tokio::test]
    async fn a_late_receipt_for_a_fenced_buy_keeps_transactions_blocked() {
        let mut host = super::tests::host();
        host.control.publish_state(1, json!({})).unwrap();
        host.control.set_ready(true);
        put(&host.control, "buy", json!({"kind":"buy","slot":1,"quantity":1})).await;
        host.control.drain_actions();
        host.control.mark_dispatched("buy").unwrap();
        host.control.mark_inventory_sent_for_test("buy");
        host.control.set_ready(false); // fence: dispatched, so unknown
        assert_eq!(host.control.command("buy").unwrap().status, Status::Unknown);
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(ipc::CommandResult::Resolved(json!({"late":true}))).unwrap();
        host.apply_completion(await_outcome("buy".into(), rx, "server_buy_receipt").await);
        assert_eq!(host.control.command("buy").unwrap().status, Status::Unknown);
        assert!(host.control.state()["transactions_blocked_until_relog"] == true, "transactions stay blocked");
    }

    /// Review of PR #6: an awaited outcome becomes visible only when the host applies it, in the
    /// same step as the latch, so a script that sees `confirmed` can send its next transaction
    /// without it being judged against the old latch.
    #[tokio::test]
    async fn an_awaited_outcome_and_its_latch_settle_together() {
        let mut host = super::tests::host();
        host.control.publish_state(1, json!({})).unwrap();
        host.control.set_ready(true);
        put(&host.control, "buy", json!({"kind":"buy","slot":1,"quantity":1})).await;
        host.control.drain_actions();
        host.control.mark_dispatched("buy").unwrap();
        host.control.mark_inventory_sent_for_test("buy");
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(ipc::CommandResult::Resolved(json!({"ok":true}))).unwrap();
        let done = await_outcome("buy".into(), rx, "server_buy_receipt").await;
        host.completions.0.send(done).unwrap();
        assert_eq!(host.control.command("buy").unwrap().status, Status::Accepted,
            "not visible until the host loop applies it");
        host.drain_completions();
        assert_eq!(host.control.command("buy").unwrap().status, Status::Confirmed);
        assert!(host.control.state()["transactions_blocked_until_relog"] == false, "and the latch cleared with it");
    }

    /// Review of PR #6: a server refusal's prose goes to `detail`; `reason` is a code.
    #[tokio::test]
    async fn a_server_refusal_has_a_code_and_prose_detail() {
        let mut host = super::tests::host();
        host.control.publish_state(1, json!({})).unwrap();
        host.control.set_ready(true);
        put(&host.control, "buy", json!({"kind":"buy","slot":1,"quantity":1})).await;
        host.control.drain_actions();
        host.control.mark_dispatched("buy").unwrap();
        let (tx, rx) = tokio::sync::oneshot::channel::<ipc::CommandResult<Value>>();
        tx.send(ipc::CommandResult::Refused("merchant refused".into())).unwrap();
        host.apply_completion(await_outcome("buy".into(), rx, "server_buy_receipt").await);
        let receipt = host.control.command("buy").unwrap();
        assert_eq!((receipt.status, receipt.reason.as_deref(), receipt.detail.as_deref()),
            (Status::Refused, Some("server_refused"), Some("merchant refused")));
        let (tx, rx) = tokio::sync::oneshot::channel::<ipc::CommandResult<Value>>();
        tx.send(ipc::CommandResult::Refused("stale_zone_epoch_before_dispatch".into())).unwrap();
        let done = await_outcome("x".into(), rx, "server_buy_receipt").await;
        assert_eq!((done.reason.as_deref(), done.detail), (Some("stale_zone_epoch_before_dispatch"), None),
            "a local claim refusal keeps its own code");
    }

    /// Review of PR #6: the same holds once the fenced receipt has been evicted.
    #[tokio::test]
    async fn a_late_receipt_after_eviction_keeps_transactions_blocked() {
        let mut host = super::tests::host();
        host.control = Control::new("test-session".into(), "test-credential".into(), 1, 100).unwrap();
        host.control.publish_state(1, json!({})).unwrap();
        host.control.set_ready(true);
        put(&host.control, "buy", json!({"kind":"buy","slot":1,"quantity":1})).await;
        host.control.drain_actions();
        host.control.mark_dispatched("buy").unwrap();
        host.control.mark_inventory_sent_for_test("buy");
        host.control.set_ready(false);
        host.control.set_ready(true);
        put(&host.control, "walk", json!({"kind":"move_for","east":1,"north":0,"duration_ms":100})).await;
        host.control.set_ready(false); // a second terminal receipt evicts the buy
        assert!(host.control.command("buy").is_none(), "premise: the buy was evicted");
        let (tx, rx) = tokio::sync::oneshot::channel();
        tx.send(ipc::CommandResult::Resolved(json!({"late":true}))).unwrap();
        host.apply_completion(await_outcome("buy".into(), rx, "server_buy_receipt").await);
        assert!(host.control.state()["transactions_blocked_until_relog"] == true, "an evicted unknown still blocks");
        host.publish_state(json!({})).unwrap();
        assert_eq!(host.control.state()["transactions_blocked_by"], json!({"command":"buy","reason":"not_ready"}));
    }

    /// central-6ly1.1 review: game events and self echoes evicted from their bounded source queues
    /// before the host saw them are reported.
    #[test]
    fn evicted_source_events_are_reported() {
        let mut host = super::tests::host();
        host.control = Control::new("test-session".into(), "test-credential".into(), 16, 1000).unwrap();
        let mut gs = GameState::new();
        for _ in 0..205 {
            gs.push_event("chat", "say", "someone", false, "hello");
        }
        host.update_knowledge(&gs);
        let events = host.control.events_after_for_test(0);
        assert_eq!(events[0], json!({"kind":"source_events_dropped","source":"game_event","count":5}));
        let mut gs = GameState::new();
        for n in 0..40u64 {
            gs.received_self_echoes.push_back(eqoxide_core::game_state::ReceivedSelfEcho {
                id: n + 1, channel: 8, sender: "Me".into(), text: "hi".into(), truncated: false,
            });
        }
        while gs.received_self_echoes.len() > 32 {
            gs.received_self_echoes.pop_front();
        }
        host.update_knowledge(&gs);
        let events = host.control.events_after_for_test(0);
        assert!(events.contains(&json!({"kind":"source_events_dropped","source":"self_echo","count":8})));
    }

    /// Review of PR #6: the action-tracker path follows the receipt as it stands too.
    #[tokio::test]
    async fn a_late_tracker_confirmation_cannot_reopen_transactions() {
        let mut host = super::tests::host();
        host.control.publish_state(1, json!({})).unwrap();
        host.control.set_ready(true);
        put(&host.control, "sell", json!({"kind":"sell","slot":1,"quantity":1})).await;
        host.control.drain_actions();
        host.control.mark_dispatched("sell").unwrap();
        host.control.mark_inventory_sent_for_test("sell");
        host.control.set_ready(false); // fenced to unknown
        let tracker = host.command.actions();
        let context = tracker.begin_for_zone("sell", 1);
        assert!(context.scope(async { host.command.request_sit(true) }).await, "premise: accepted");
        host.action_ids.insert(context.id(), "sell".into());
        tracker.finish(context.id(), "confirmed", "late");
        host.update_knowledge(&GameState::new());
        assert_eq!(host.control.command("sell").unwrap().status, Status::Unknown);
        assert!(host.control.state()["transactions_blocked_until_relog"] == true);
    }
}

#[cfg(test)]
#[path = "runtime_packet_tests.rs"]
mod packet_tests;

#[cfg(test)]
#[path = "runtime_goto_tests.rs"]
mod goto_tests;

#[cfg(test)]
#[path = "runtime_census_tests.rs"]
mod census_tests;

#[cfg(test)]
#[path = "runtime_map_load_tests.rs"]
mod map_load_tests;
