//! Single-writer command admission. The CPU host owns execution and physical deadlines.
//! Bind the returned router to a loopback listener; do not mount legacy mutation routes.

use eqoxide_command::{ClaimSlot, ClaimState, InventorySend};
use axum::{
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use eqoxide_net::packet_telemetry::SessionTrace;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::watch;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CommandRequest {
    pub session: String,
    pub zone_epoch: u64,
    #[serde(default)]
    pub inventory_revision: Option<u64>,
    #[serde(default)]
    pub merchant_revision: Option<u64>,
    pub operation: Operation,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    MoveFor {
        east: f32,
        north: f32,
        duration_ms: u64,
    },
    Stop,
    Target {
        entity_id: u16,
    },
    Attack {
        lease_ms: u64,
    },
    AttackOff,
    Sit,
    Stand,
    Say {
        text: String,
    },
    Tell {
        recipient: String,
        text: String,
    },
    Loot {
        entity_id: u16,
    },
    MerchantOpen {
        entity_id: u16,
    },
    MerchantClose,
    Buy {
        slot: u32,
        quantity: u32,
    },
    Sell {
        slot: u32,
        quantity: u32,
    },
    InventoryMove {
        from_slot: u32,
        to_slot: u32,
        quantity: u32,
    },
    Camp,
    /// Walk a straight line to a goal (central-6ly1.4). `z`, `tolerance` and `z_tolerance` are
    /// optional; the defaults are applied by [`GotoGoal::from_operation`].
    Goto {
        x: f32,
        y: f32,
        #[serde(default)]
        z: Option<f32>,
        #[serde(default)]
        tolerance: Option<f32>,
        #[serde(default)]
        z_tolerance: Option<f32>,
        timeout_ms: u64,
    },
    /// Turn in place, to a heading or once toward an entity (central-6ly1.4).
    Face {
        #[serde(default)]
        heading: Option<f32>,
        #[serde(default)]
        entity_id: Option<u16>,
    },
    /// One controller jump (central-6ly1.4).
    Jump,
}

/// The fields a `goto` or `face` operation may carry. Any other field is refused with
/// `invalid_operation` rather than 422, so the receipt names it (central-6ly1.4).
fn known_operation_fields(kind: &str) -> Option<&'static [&'static str]> {
    match kind {
        "goto" => Some(&["kind", "x", "y", "z", "tolerance", "z_tolerance", "timeout_ms"]),
        "face" => Some(&["kind", "heading", "entity_id"]),
        _ => None,
    }
}

/// A validated `goto` with its defaults applied (central-6ly1.4).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GotoGoal {
    pub x: f32,
    pub y: f32,
    pub z: Option<f32>,
    pub tolerance: f32,
    pub z_tolerance: f32,
    pub timeout_ms: u64,
}

impl GotoGoal {
    pub const DEFAULT_TOLERANCE: f32 = 2.0;
    pub const DEFAULT_Z_TOLERANCE: f32 = 8.0;

    pub fn from_operation(operation: &Operation) -> Option<Self> {
        match *operation {
            Operation::Goto { x, y, z, tolerance, z_tolerance, timeout_ms } => Some(Self {
                x,
                y,
                z,
                tolerance: tolerance.unwrap_or(Self::DEFAULT_TOLERANCE),
                z_tolerance: z_tolerance.unwrap_or(Self::DEFAULT_Z_TOLERANCE),
                timeout_ms,
            }),
            _ => None,
        }
    }
}

impl Operation {
    pub fn is_priority(&self) -> bool {
        matches!(self, Self::Stop | Self::AttackOff)
    }

    pub(crate) fn is_camp_toggle(&self) -> bool {
        matches!(self, Self::Say { text } if text.trim().eq_ignore_ascii_case("/camp"))
    }

    fn spans_fences(&self) -> bool {
        matches!(self, Self::Camp) || self.is_camp_toggle()
    }

    fn uses_merchant(&self) -> bool {
        matches!(self, Self::MerchantOpen { .. } | Self::MerchantClose | Self::Buy { .. } | Self::Sell { .. })
    }

    fn changes_inventory(&self) -> bool {
        matches!(self, Self::Buy { .. } | Self::Sell { .. } | Self::InventoryMove { .. } | Self::Loot { .. })
    }

    fn reply_kind(&self) -> Option<&'static str> {
        match self {
            // The target drain also sends a consider. There is no separate v2 consider operation.
            Self::Target { .. } => Some("target"),
            Self::Say { .. } if !self.is_camp_toggle() => Some("say"),
            Self::Tell { .. } => Some("tell"),
            _ => None,
        }
    }

    pub(crate) fn allowed_while_dead(&self) -> bool {
        self.is_priority() || self.spans_fences()
    }

    fn validate(&self) -> Result<(), &'static str> {
        fn text_ok(text: &str, max: usize) -> bool {
            !text.trim().is_empty() && text.len() <= max && !text.chars().any(char::is_control)
        }
        match self {
            Self::MoveFor {
                east,
                north,
                duration_ms,
            } => {
                if !east.is_finite()
                    || !north.is_finite()
                    || east.abs() > 1.0
                    || north.abs() > 1.0
                    || !(1..=2000).contains(duration_ms)
                {
                    return Err(
                        "move_for requires finite axes in [-1,1] and duration_ms in [1,2000]",
                    );
                }
            }
            Self::Goto { x, y, z, tolerance, z_tolerance, timeout_ms } => {
                if !x.is_finite() || !y.is_finite() || z.is_some_and(|z| !z.is_finite()) {
                    return Err("goto requires finite x, y and z");
                }
                if tolerance.is_some_and(|t| !(1.0..=50.0).contains(&t)) {
                    return Err("goto tolerance must be in [1,50]");
                }
                if z_tolerance.is_some_and(|t| !(1.0..=50.0).contains(&t)) {
                    return Err("goto z_tolerance must be in [1,50]");
                }
                if !(1..=120_000).contains(timeout_ms) {
                    return Err("goto timeout_ms must be in [1,120000]");
                }
            }
            Self::Face { heading, entity_id } => match (heading, entity_id) {
                (Some(heading), None) if heading.is_finite() && (0.0..360.0).contains(heading) => {}
                (Some(_), None) => return Err("face heading must be in [0,360)"),
                (None, Some(id)) if *id != 0 => {}
                (None, Some(_)) => return Err("entity_id must be nonzero"),
                _ => return Err("face takes exactly one of heading or entity_id"),
            },
            Self::Attack { lease_ms } if !(1..=5000).contains(lease_ms) => {
                return Err("attack lease_ms must be in [1,5000]")
            }
            Self::Target { entity_id } | Self::MerchantOpen { entity_id } if *entity_id == 0 => {
                return Err("entity_id must be nonzero")
            }
            Self::Say { text } if !text_ok(text, 512) => return Err("invalid chat text"),
            Self::Tell { recipient, text }
                if !text_ok(recipient, 64)
                    || recipient.chars().any(char::is_whitespace)
                    || !text_ok(text, 512) =>
            {
                return Err("invalid tell recipient or text")
            }
            Self::Buy { quantity, .. } if *quantity != 1 => return Err("buy quantity must be one"),
            Self::Sell { quantity, .. } | Self::InventoryMove { quantity, .. }
                if *quantity == 0 =>
            {
                return Err("quantity must be positive")
            }
            Self::InventoryMove {
                from_slot, to_slot, ..
            } if from_slot == to_slot => return Err("inventory slots must differ"),
            Self::InventoryMove {
                from_slot,
                to_slot,
                quantity,
            } if *quantity != 1 || *from_slot > 32 || *to_slot > 32 => {
                return Err("inventory_move requires quantity 1 and slots in [0,32]");
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    Accepted,
    Sent,
    AppliedLocal,
    Confirmed,
    Refused,
    Unknown,
}

impl CommandStatus {
    /// A terminal receipt is never rewritten (central-6ly1.7, design A2.2).
    pub fn terminal(self) -> bool {
        !matches!(self, Self::Accepted | Self::Sent)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct CommandReceipt {
    pub id: String,
    pub status: CommandStatus,
    pub terminal: bool,
    /// Always a snake_case code for `refused` and `unknown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Prose for a human, beside the code. Never matched by scripts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Value>,
    pub accepted_at_ms: u64,
    pub updated_at_ms: u64,
    /// `false` on a refusal at admission: it took no live slot. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admitted: Option<bool>,
    /// Present only on a receipt that owes a completion (design A2.6): `true` from its terminal
    /// status until `completion` is written, then `false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_pending: Option<bool>,
    /// `{"result","at_ms",...}`, written once after the terminal status and never changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion: Option<Value>,
}

impl CommandReceipt {
    /// Every field but the evidence, for a rewrite that replaces the evidence: a receipt that a
    /// wait's reply still holds is rebuilt without copying the old evidence.
    fn without_evidence(&self) -> Self {
        Self {
            id: self.id.clone(),
            status: self.status,
            terminal: self.terminal,
            reason: self.reason.clone(),
            detail: self.detail.clone(),
            evidence: None,
            accepted_at_ms: self.accepted_at_ms,
            updated_at_ms: self.updated_at_ms,
            admitted: self.admitted,
            completion_pending: self.completion_pending,
            completion: self.completion.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct AdmittedCommand {
    pub id: String,
    pub request: CommandRequest,
    pub claim: Arc<ClaimSlot>,
    pub mailbox_busy: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlayerEvent {
    pub cursor: String,
    /// Host clock (`clock_ms` in state) when the event was published.
    pub at_ms: u64,
    pub event: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EventBatch {
    pub events: Vec<PlayerEvent>,
    pub cursor: String,
    pub gap: bool,
}

struct Entry {
    /// Kept while the command is live; dropped once terminal, so retained receipts hold no input.
    request: Option<CommandRequest>,
    /// Digest of the canonical JSON payload, taken before f32 conversion, so a changed retry is
    /// caught the same way whether the receipt is retained or already evicted.
    payload: [u8; 16],
    /// Shared so a wait copies a handle, not the receipt, under the journal lock. Changes go
    /// through `Arc::make_mut`: with no wait holding it (the usual case) that copies nothing.
    receipt: Arc<CommandReceipt>,
    claim: Option<Arc<ClaimSlot>>,
    mailbox_busy: bool,
    /// The newest event cursor right after this command's admission event, for replays.
    event_cursor: String,
    /// Control-clock nanoseconds of the last status change and of the completion, so a wait
    /// can tell exactly whether either happened before its deadline.
    status_ns: u64,
    completed_ns: u64,
    /// When it was admitted: a wait names an ID admitted after its deadline as unknown.
    admitted_ns: u64,
}

/// One owned position update in the packet trace (central-6ly1.4).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OwnedPositionUpdate {
    pub n: u64,
    pub seq: u64,
    pub reason: Option<String>,
    /// East and north, as sent.
    pub position: [f32; 2],
}

/// Evidence on every refused `attack_off`: no `OP_AutoAttack 0` was sent for it.
pub fn attack_off_not_sent() -> Value {
    json!({"kind":"attack_off_not_sent","packets":[]})
}

/// An evicted receipt keeps only enough to answer a replay: its identity never becomes reusable.
struct Tombstone {
    payload: [u8; 16],
    status: CommandStatus,
    reason: Option<String>,
    /// For a wait on an evicted ID: when it was admitted and when its final status was set, and
    /// the completion's result and time if it had one (boxed: most receipts have none).
    admitted_ns: u64,
    status_ns: u64,
    completion: Option<Box<(Box<str>, u64)>>,
}

struct InventoryUncertainty {
    command: String,
    reason: String,
    claim: Arc<ClaimSlot>,
}

struct Journal {
    zone_epoch: u64,
    ready: bool,
    dead: bool,
    /// The session is over: nothing is admitted, safety commands included.
    closed: bool,
    revision: u64,
    /// Shared so a reader can take the handle under the lock and copy outside it.
    state: Arc<Value>,
    /// Control clock when `state` was published, so a wait can ignore what came after its deadline.
    /// Control-clock nanoseconds of the last change to the state or its zone epoch.
    state_at_ns: u64,
    entries: HashMap<String, Entry>,
    /// Non-terminal entries. Bounded by `LIVE_LIMIT` for ordinary work, together with `owing`.
    live: HashSet<String>,
    /// Terminal entries that still owe a completion (design A2.6). They count toward
    /// `LIVE_LIMIT` and are never evicted; they join `retained` once the completion is written.
    owing: HashSet<String>,
    inventory_uncertainty: Option<InventoryUncertainty>,
    // Loot can still take items after its opening receipt is terminal.
    terminal_loot: Option<Arc<ClaimSlot>>,
    /// Terminal entries in the order they became terminal; the front is evicted first.
    retained: VecDeque<String>,
    tombstones: HashMap<[u8; 16], Tombstone>,
    /// Identities issued from the ordinary space, and from each safety verb's reserve.
    identities: usize,
    stop_reserve_used: usize,
    attack_off_reserve_used: usize,
    priority: VecDeque<String>,
    ordinary: VecDeque<String>,
    sequence: u64,
    /// `(sequence, control-clock nanoseconds, event)`, oldest first.
    events: VecDeque<(u64, u64, Arc<PlayerEvent>)>,
}

/// At most this many receipts may be non-terminal or owe a completion when an ordinary command is
/// admitted (design A3, A2.6).
const LIVE_LIMIT: usize = 64;

struct Shared {
    session: String,
    authorization: String,
    /// Full receipts kept after they become terminal. Identities: sixteen times this. Each
    /// safety verb's reserve past the identity limit: one sixty-fourth of it, at least one.
    retain_capacity: usize,
    identity_capacity: usize,
    safety_reserve: usize,
    event_capacity: usize,
    started: Instant,
    mutation: Mutex<()>,
    journal: Mutex<Journal>,
    /// Ticks on every event, including every receipt change (each one publishes an event).
    changed: watch::Sender<u64>,
    /// Ticks on every state publication and zone epoch change. Only the wait worker listens; an
    /// event long-poll is not woken by state (central-6ly1.1).
    state_changed: watch::Sender<u64>,
    wait: control_wait::WaitHub,
    /// Receipt rewrites that a held reply made take the slow path, for tests.
    #[cfg(test)]
    receipt_copies_outside_lock: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    receipts_rebuilt_without_evidence: std::sync::atomic::AtomicU64,
}

/// Clones share one journal and one action queue. A command ID is never reusable in a session:
/// terminal receipts are evicted beyond `retain_capacity`, but their identity is kept.
#[derive(Clone)]
pub struct Control {
    shared: Arc<Shared>,
    packet_trace: SessionTrace,
}

impl Control {
    /// `journal_capacity` is the number of terminal receipts kept in full (design A3).
    /// A new process must receive a new session identity, even for the same character.
    pub fn new(
        session: String,
        credential: String,
        journal_capacity: usize,
        event_capacity: usize,
    ) -> Result<Self, String> {
        Self::new_at(session, credential, journal_capacity, event_capacity, Instant::now())
    }

    pub(crate) fn new_at(
        session: String,
        credential: String,
        journal_capacity: usize,
        event_capacity: usize,
        started: Instant,
    ) -> Result<Self, String> {
        if session.is_empty()
            || session.contains(':')
            || session.len() > 128
            || session.chars().any(char::is_control)
        {
            return Err(
                "session must be nonempty, <=128 bytes, and contain no colon/control characters"
                    .into(),
            );
        }
        if credential.is_empty() || credential.chars().any(char::is_whitespace) {
            return Err("control credential must be nonempty and contain no whitespace".into());
        }
        if journal_capacity == 0 || event_capacity == 0 {
            return Err("journal and event capacities must be positive".into());
        }
        let (changed, _) = watch::channel(0);
        let (state_changed, _) = watch::channel(0);
        Ok(Self {
            packet_trace: SessionTrace::new(started),
            shared: Arc::new(Shared {
                session,
                authorization: format!("Bearer {credential}"),
                retain_capacity: journal_capacity,
                identity_capacity: journal_capacity.saturating_mul(16),
                safety_reserve: (journal_capacity / 64).max(1),
                event_capacity,
                started,
                changed,
                state_changed,
                wait: control_wait::WaitHub::new(),
                #[cfg(test)]
                receipt_copies_outside_lock: std::sync::atomic::AtomicU64::new(0),
                #[cfg(test)]
                receipts_rebuilt_without_evidence: std::sync::atomic::AtomicU64::new(0),
                mutation: Mutex::new(()),
                journal: Mutex::new(Journal {
                    zone_epoch: 0,
                    ready: false,
                    dead: false,
                    revision: 0,
                    state_at_ns: 0,
                    state: Arc::new(json!({"phase":"starting","transactions_blocked_until_relog":false,"transactions_blocked_by":null})),
                    entries: HashMap::new(),
                    live: HashSet::new(),
                    owing: HashSet::new(),
                    inventory_uncertainty: None,
                    terminal_loot: None,
                    retained: VecDeque::new(),
                    tombstones: HashMap::new(),
                    identities: 0,
                    stop_reserve_used: 0,
                    attack_off_reserve_used: 0,
                    closed: false,
                    priority: VecDeque::new(),
                    ordinary: VecDeque::new(),
                    sequence: 0,
                    events: VecDeque::new(),
                }),
            }),
        })
    }

    pub(crate) fn with_packet_trace(mut self, trace: SessionTrace) -> Self {
        self.packet_trace = trace;
        self
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/v2/player/state", get(get_state))
            .route("/v2/player/commands/:id", get(get_command).put(put_command))
            .route("/v2/player/events", get(get_events))
            .route("/v2/player/packets", get(get_packets))
            .route("/v2/player/wait", axum::routing::post(control_wait::post_wait))
            .layer(DefaultBodyLimit::max(16 * 1024))
            .layer(middleware::from_fn_with_state(self.clone(), authenticate))
            .with_state(self.clone())
    }

    /// The host clock origin. State's `clock_ms` and every `at_ms` are measured from this.
    pub fn started(&self) -> Instant {
        self.shared.started
    }

    fn now_ms(&self) -> u64 {
        self.shared.started.elapsed().as_millis() as u64
    }

    fn now_ns(&self) -> u64 {
        self.shared.started.elapsed().as_nanos() as u64
    }

    /// Publication replaces client knowledge atomically. The host supplies field provenance.
    /// Changing epoch fences queued/in-flight commands; the host must also stop physical actions.
    /// A publication is not an event: it never wakes an event long-poll (central-6ly1.1).
    pub fn publish_state(&self, zone_epoch: u64, state: Value) -> Result<(), String> {
        if !state.is_object() {
            return Err("state must be a JSON object".into());
        }
        let _mutation = self.mutation();
        let mut journal = self.journal();
        if zone_epoch < journal.zone_epoch {
            return Err("zone epoch cannot decrease".into());
        }
        if zone_epoch != journal.zone_epoch {
            journal = self.fence(journal, "zone_epoch_changed", |op| !op.spans_fences());
            journal.zone_epoch = zone_epoch;
        }
        // Swap under the lock; the previous state is freed after both locks are released, so the
        // host never pays for freeing a large state while holding the journal.
        let previous = std::mem::replace(&mut journal.state, Arc::new(state));
        journal.revision += 1;
        journal.state_at_ns = self.now_ns();
        let revision = journal.revision;
        drop(journal);
        drop(_mutation);
        drop(previous);
        self.shared.state_changed.send_replace(revision);
        Ok(())
    }

    pub fn fence_zone(&self, zone_epoch: u64) -> Result<(), String> {
        let _mutation = self.mutation();
        let mut journal = self.journal();
        if zone_epoch < journal.zone_epoch {
            return Err("zone epoch cannot decrease".into());
        }
        let changed = zone_epoch != journal.zone_epoch;
        if changed {
            journal = self.fence(journal, "zone_epoch_changed", |op| !op.spans_fences());
            journal.zone_epoch = zone_epoch;
            journal.state_at_ns = self.now_ns();
        }
        let revision = journal.revision;
        drop(journal);
        drop(_mutation);
        if changed {
            self.shared.state_changed.send_replace(revision);
        }
        Ok(())
    }

    /// The host gates ordinary admission on real session readiness. Safety verbs bypass this gate.
    /// A readiness drop (death, a stale link, geometry loading) does not fence `attack_off`: it is
    /// the safety stop for exactly that moment (design A2.5), and the network owner settles it.
    pub fn set_ready(&self, ready: bool) {
        let _mutation = self.mutation();
        let mut journal = self.journal();
        if journal.ready && !ready {
            journal = self.fence(journal, "not_ready", |op| !op.is_priority() && !op.spans_fences());
        }
        journal.ready = ready;
    }

    pub fn set_dead(&self, dead: bool) {
        let _mutation = self.mutation();
        let mut journal = self.journal();
        if dead && !journal.dead {
            journal = self.fence(journal, "dead", |op| !op.allowed_while_dead());
        }
        journal.dead = dead;
    }

    pub fn start_lifecycle(&self, id: &str) {
        let _mutation = self.mutation();
        let journal = self.journal();
        let entries = Self::live_claims(&journal, |op| !op.is_priority() && !op.spans_fences());
        drop(journal);
        self.cancel_claims(entries.into_iter().filter(|entry| entry.0 != id), "lifecycle_pending", true);
    }

    /// A camp (explicit or `say "/camp"`) is still live: it owns the seat the player is in.
    pub(crate) fn lifecycle_live(&self) -> bool {
        let journal = self.journal();
        journal.live.iter().any(|id| journal.entries.get(id)
            .and_then(|entry| entry.request.as_ref())
            .is_some_and(|request| request.operation.spans_fences()))
    }

    pub fn close_admission(&self) {
        let _mutation = self.mutation();
        self.journal().closed = true;
    }

    pub fn begin_shutdown(&self) {
        let _mutation = self.mutation();
        let mut journal = self.journal();
        journal.ready = false;
        journal.closed = true;
        drop(self.fence(journal, "not_ready", |op| !op.spans_fences()));
    }

    /// Close admission and settle live receipts after the network session ends.
    pub fn end_session(&self, reason: &'static str) {
        {
            let _mutation = self.mutation();
            let mut journal = self.journal();
            journal.ready = false;
            journal.closed = true;
            drop(self.fence(journal, reason, |_| true));
        }
        // The host writes its own completions first (`Host::complete_owing`); anything it lost
        // track of still completes, so no receipt owes past the session (design A2.6).
        let owing: Vec<String> = {
            let journal = self.journal();
            let mut ids: Vec<_> = journal.owing.iter().cloned().collect();
            ids.sort_unstable();
            ids
        };
        for id in owing {
            let _ = self.complete(&id, json!({"result":"interrupted","reason":reason}));
        }
    }

    #[cfg(test)]
    pub(crate) fn poison_journal(&self) {
        let journal = &self.shared.journal;
        let _ = std::panic::catch_unwind(|| {
            let _journal = journal.lock().unwrap();
            panic!("test journal poison");
        });
    }

    #[cfg(test)]
    pub(crate) fn is_closed(&self) -> bool {
        self.shared.journal.lock().unwrap_or_else(|poison| poison.into_inner()).closed
    }

    pub fn state(&self) -> Value {
        // Take the handle and the scalars under the lock; copy the state outside it.
        let (handle, zone_epoch, revision, sequence, blocked) = {
            let journal = self.shared.journal.lock().unwrap();
            let blocked = journal.inventory_uncertainty.as_ref()
                .filter(|block| block.claim.inventory_send() == InventorySend::Accepted)
                .map(|block| json!({"command":block.command,"reason":block.reason}));
            (journal.state.clone(), journal.zone_epoch, journal.revision, journal.sequence, blocked)
        };
        let mut state = (*handle).clone();
        drop(handle);
        let object = state.as_object_mut().unwrap();
        object.insert("session".into(), json!(self.shared.session));
        object.insert("zone_epoch".into(), json!(zone_epoch));
        object.insert("revision".into(), json!(revision));
        object.insert("event_cursor".into(), json!(self.cursor(sequence)));
        // The clock at read time, so no `*_at_ms` in a receipt or event can be newer than it.
        object.insert("clock_ms".into(), json!(self.now_ms()));
        object.insert("transactions_blocked_until_relog".into(), json!(blocked.is_some()));
        object.insert("transactions_blocked_by".into(), json!(blocked));
        state
    }

    /// Drain once per host tick, then recheck observed revisions before executing each command.
    /// Draining itself provides no evidence that a command reached a network queue or took effect.
    pub fn drain_actions(&self) -> Vec<AdmittedCommand> {
        let mut journal = self.shared.journal.lock().unwrap();
        let mut ids: Vec<_> = journal.priority.drain(..).collect();
        ids.extend(journal.ordinary.drain(..));
        ids.into_iter()
            .filter_map(|id| {
                let entry = journal.entries.get(&id)?;
                let request = entry.request.clone()?;
                let claim = entry.claim.clone()?;
                (entry.receipt.status == CommandStatus::Accepted).then(|| AdmittedCommand {
                    id, request, claim, mailbox_busy: entry.mailbox_busy,
                })
            })
            .collect()
    }

    #[cfg(test)]
    pub fn mark_dispatched(&self, id: &str) -> Result<(), String> {
        let (claim, epoch) = {
            let journal = self.journal();
            (journal.entries.get(id).and_then(|entry| entry.claim.clone()), journal.zone_epoch)
        };
        claim.ok_or("unknown command id")?.try_claim(epoch, Instant::now()).map_err(str::to_owned)
    }

    pub fn retry_mailbox(&self, id: String) {
        let mut journal = self.journal();
        if let Some(entry) = journal.entries.get_mut(&id).filter(|entry| !entry.receipt.terminal) {
            entry.mailbox_busy = true;
            journal.ordinary.push_back(id);
        }
    }

    pub fn mailbox_enqueued(&self, id: &str) {
        if let Some(entry) = self.journal().entries.get_mut(id) {
            entry.mailbox_busy = false;
        }
    }

    pub fn poll_claims(&self, now: Instant) {
        let _mutation = self.mutation();
        let journal = self.journal();
        let entries = Self::live_claims(&journal, |_| true);
        drop(journal);
        for (id, claim) in entries {
            let (state, packets) = claim.progress();
            if !packets.is_empty() {
                let mut journal = self.journal();
                self.publish_sent_locked(&mut journal, &id, &packets);
            }
            if let ClaimState::Cancelled(reason) = state {
                self.settle_cancel(&id, state, reason, &packets);
            } else if state == ClaimState::Unclaimed && now >= claim.deadline() {
                let busy = self.journal().entries.get(&id).is_some_and(|entry| entry.mailbox_busy);
                let reason = if busy { "network_mailbox_busy" } else { "dispatch_timeout" };
                if let Some(state) = claim.cancel_unclaimed(reason) {
                    self.settle_cancel(&id, state, reason, &[]);
                }
            }
        }
    }

    /// Outcomes come only from the host's actual local or server observations.
    /// `sent`, `applied_local`, and `confirmed` require an evidence object with a kind.
    pub fn publish_outcome(
        &self,
        id: &str,
        status: CommandStatus,
        reason: Option<String>,
        evidence: Option<Value>,
    ) -> Result<CommandReceipt, String> {
        self.publish_outcome_with_detail(id, status, reason, None, evidence)
    }

    /// As `publish_outcome`, with prose for `detail` beside the reason code.
    pub fn publish_outcome_with_detail(
        &self,
        id: &str,
        status: CommandStatus,
        reason: Option<String>,
        detail: Option<String>,
        evidence: Option<Value>,
    ) -> Result<CommandReceipt, String> {
        self.publish_outcome_inner(id, status, reason, detail, evidence, false, false)
    }

    pub(crate) fn publish_parcel_buy_ambiguous(&self, id: &str) -> Result<CommandReceipt, String> {
        self.publish_outcome_inner(
            id, CommandStatus::Unknown, Some("attribution_ambiguous".into()), None, None, true, false,
        )
    }

    /// A terminal outcome that owes a completion (design A2.6): the receipt shows
    /// `completion_pending: true`, stays out of eviction and counts toward the live limit until
    /// [`Self::complete`] writes it.
    pub fn publish_outcome_owing(
        &self,
        id: &str,
        status: CommandStatus,
        evidence: Option<Value>,
    ) -> Result<CommandReceipt, String> {
        if !status.terminal() || matches!(status, CommandStatus::Refused) {
            return Err("only a terminal, non-refused outcome can owe a completion".into());
        }
        self.publish_outcome_inner(id, status, None, None, evidence, false, true)
    }

    /// Write a receipt's completion once (design A2.6). `completion` is an object with `result`;
    /// `at_ms` is added here on the host clock. The receipt then shows `completion_pending:
    /// false`, joins the eviction queue, and a `command_completed` event carries the completion.
    pub fn complete(&self, id: &str, completion: Value) -> Result<Value, String> {
        let Value::Object(mut fields) = completion else {
            return Err("completion must be an object".into());
        };
        if !fields.get("result").and_then(Value::as_str).is_some_and(|r| !r.is_empty()) {
            return Err("completion requires a result".into());
        }
        let _mutation = self.mutation();
        let mut journal = self.journal();
        let now_ms = self.now_ms();
        let entry = journal.entries.get_mut(id).ok_or("unknown command id")?;
        if entry.receipt.completion_pending != Some(true) || entry.receipt.completion.is_some() {
            return Err("no completion is owed".into());
        }
        fields.insert("at_ms".into(), json!(now_ms));
        let completion = Value::Object(fields);
        if Arc::get_mut(&mut entry.receipt).is_some() {
            let receipt = Arc::make_mut(&mut entry.receipt);
            receipt.completion = Some(completion.clone());
            receipt.completion_pending = Some(false);
        } else {
            // A wait's reply still holds this receipt. Copy it with its evidence outside the
            // journal lock and swap the new one in: readers never wait for the copy. Every
            // receipt writer holds the mutation lock, so nothing changes it meanwhile.
            let held = entry.receipt.clone();
            drop(journal);
            let mut receipt = (*held).clone();
            drop(held);
            receipt.completion = Some(completion.clone());
            receipt.completion_pending = Some(false);
            #[cfg(test)]
            self.shared.receipt_copies_outside_lock.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            journal = self.journal();
            journal.entries.get_mut(id).ok_or("unknown command id")?.receipt = Arc::new(receipt);
        }
        let entry = journal.entries.get_mut(id).ok_or("unknown command id")?;
        entry.completed_ns = self.now_ns();
        if journal.owing.remove(id) {
            journal.retained.push_back(id.to_owned());
            self.evict_locked(&mut journal);
        }
        self.event_locked(&mut journal, json!({"kind":"command_completed","command_id":id,"completion":completion}));
        Ok(completion)
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_outcome_inner(
        &self,
        id: &str,
        status: CommandStatus,
        reason: Option<String>,
        detail: Option<String>,
        evidence: Option<Value>,
        parcel_buy_ambiguous: bool,
        owes_completion: bool,
    ) -> Result<CommandReceipt, String> {
        if matches!(
            status,
            CommandStatus::Sent | CommandStatus::AppliedLocal | CommandStatus::Confirmed
        ) && !evidence
            .as_ref()
            .and_then(|v| v.get("kind"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            return Err("outcome requires evidence with a nonempty kind".into());
        }
        if matches!(status, CommandStatus::Refused | CommandStatus::Unknown)
            && !reason.as_ref().is_some_and(|s| !s.trim().is_empty())
        {
            return Err("refused/unknown outcomes require a reason".into());
        }
        let _mutation = self.mutation();
        let (claim, inventory) = self.journal().entries.get(id).map_or((None, false), |entry| {
            (entry.claim.clone(), entry.request.as_ref().is_some_and(|req| req.operation.changes_inventory()))
        });
        let packets = claim.map(|claim| {
            if status == CommandStatus::Unknown && inventory {
                // A timeout can reach the journal while a claimed loot is still waiting to open.
                // Seal an unsent execution before releasing the class to its next member.
                return claim.try_cancel("cancelled").1;
            }
            if status == CommandStatus::Refused {
                claim.cancel_unclaimed("cancelled");
            }
            claim.progress().1
        }).unwrap_or_default();
        let mut journal = self.journal();
        if !packets.is_empty() {
            self.publish_sent_locked(&mut journal, id, &packets);
        }
        let evidence = Self::with_packets(evidence, &packets);
        let now_ms = self.now_ms();
        let entry = journal.entries.get_mut(id).ok_or("unknown command id")?;
        let previous = entry.receipt.status;
        if previous == status && entry.receipt.reason == reason && entry.receipt.evidence == evidence {
            return Ok((*entry.receipt).clone());
        }
        // A terminal receipt never changes (design A2.2): only `accepted` and `sent` move on.
        let allowed = match previous {
            CommandStatus::Accepted => status != CommandStatus::Accepted,
            CommandStatus::Sent => status != CommandStatus::Accepted,
            _ => false,
        };
        if !allowed {
            return Err("invalid command status transition".into());
        }
        if Arc::get_mut(&mut entry.receipt).is_none() {
            // A wait's reply still holds this receipt: rebuild it without copying the evidence,
            // which is replaced here anyway.
            entry.receipt = Arc::new(entry.receipt.without_evidence());
            #[cfg(test)]
            self.shared.receipts_rebuilt_without_evidence.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let receipt = Arc::make_mut(&mut entry.receipt);
        receipt.status = status;
        receipt.terminal = status.terminal();
        receipt.reason = reason;
        receipt.evidence = evidence;
        receipt.detail = detail;
        receipt.updated_at_ms = now_ms;
        // `sent` restated with new evidence is still `sent`: the status's time is when it began.
        if previous != status {
            entry.status_ns = self.now_ns();
        }
        if owes_completion {
            Arc::make_mut(&mut entry.receipt).completion_pending = Some(true);
        }
        let next = (*entry.receipt).clone();
        if next.terminal {
            self.retire_locked(&mut journal, id, parcel_buy_ambiguous);
        }
        self.event_locked(&mut journal, json!({"kind":"command","command":next}));
        Ok(next)
    }

    /// Outbound `OP_ClientUpdate` rows of the packet trace owned by `id`, oldest first, as the
    /// trace records them: `n`, the wire `sequence`, the sender's `reason` and the 2-D position.
    pub(crate) fn owned_position_updates(&self, id: &str) -> Vec<OwnedPositionUpdate> {
        let page = self.packet_trace.page(0, 2000, Some("OP_CLIENT_UPDATE"), Some(id));
        page.packets.into_iter().filter_map(|packet| {
            let row = serde_json::to_value(&packet).ok()?;
            let fields = &row["fields"];
            Some(OwnedPositionUpdate {
                n: row["n"].as_u64()?,
                seq: fields["sequence"].as_u64()?,
                reason: fields["reason"].as_str().map(str::to_owned),
                position: [fields["position"][0].as_f64()? as f32, fields["position"][1].as_f64()? as f32],
            })
        }).collect()
    }

    pub fn publish_event(&self, event: Value) -> String {
        let mut journal = self.shared.journal.lock().unwrap();
        self.event_locked(&mut journal, event)
    }

    pub fn command(&self, id: &str) -> Option<CommandReceipt> {
        self.shared
            .journal
            .lock()
            .unwrap()
            .entries
            .get(id)
            .map(|e| (*e.receipt).clone())
    }

    /// Identities consumed from the ordinary space, for tests.
    #[cfg(test)]
    pub(crate) fn identities_for_test(&self) -> usize {
        self.shared.journal.lock().unwrap().identities
    }

    /// The event payloads after `after`, for host tests.
    #[cfg(test)]
    pub(crate) fn events_after_for_test(&self, after: u64) -> Vec<Value> {
        self.event_batch(after).unwrap().events.into_iter().map(|e| e.event).collect()
    }

    /// The final status of a command, retained or evicted. A host decision that depends on how a
    /// command ended must use this: an evicted receipt is still terminal.
    pub fn settled_status(&self, id: &str) -> Option<CommandStatus> {
        let journal = self.shared.journal.lock().unwrap();
        journal
            .entries
            .get(id)
            .map(|e| e.receipt.status)
            .or_else(|| journal.tombstones.get(&digest(id.as_bytes())).map(|t| t.status))
    }

    #[cfg(test)]
    pub(crate) fn mark_inventory_sent_for_test(&self, id: &str) {
        let claim = self.journal().entries[id].claim.clone().unwrap();
        assert!(claim.begin_inventory_send());
        claim.accept_inventory_send();
    }

    #[cfg(test)]
    pub(crate) fn clear_inventory_block_for_test(&self) {
        self.journal().inventory_uncertainty = None;
    }

    fn lookup(&self, id: &str) -> Result<CommandReceipt, ApiError> {
        let journal = self.shared.journal.lock().unwrap();
        if let Some(entry) = journal.entries.get(id) {
            return Ok((*entry.receipt).clone());
        }
        match journal.tombstones.get(&digest(id.as_bytes())) {
            Some(tomb) => Err(expired(tomb)),
            None => Err(ApiError(StatusCode::NOT_FOUND, "unknown_command_id".into(), None)),
        }
    }

    /// A receipt just became terminal: it leaves the live set and joins the eviction queue.
    fn retire_locked(&self, journal: &mut Journal, id: &str, parcel_buy_ambiguous: bool) {
        if journal.live.remove(id) {
            // A receipt that owes a completion is neither evictable nor free (design A2.6).
            if journal.entries.get(id).is_some_and(|entry| entry.receipt.completion_pending == Some(true)) {
                journal.owing.insert(id.to_owned());
            } else {
                journal.retained.push_back(id.to_owned());
            }
            if let Some(entry) = journal.entries.get_mut(id) {
                if let (Some(request), Some(claim)) = (entry.request.take(), entry.claim.take()) {
                    if matches!(request.operation, Operation::Loot { .. }) && claim.loot_active() {
                        journal.terminal_loot = Some(claim.clone());
                    }
                    if request.operation.changes_inventory()
                        && !matches!(request.operation, Operation::InventoryMove { .. })
                        && !(parcel_buy_ambiguous && matches!(request.operation, Operation::Buy { .. }))
                        && entry.receipt.status == CommandStatus::Unknown
                        && claim.inventory_send() != InventorySend::None
                        && journal.inventory_uncertainty.is_none()
                    {
                        journal.inventory_uncertainty = Some(InventoryUncertainty {
                            command: id.to_owned(),
                            reason: entry.receipt.reason.clone().expect("unknown receipt has a reason"),
                            claim,
                        });
                    }
                }
            }
        }
        self.evict_locked(journal);
    }

    /// Evict the oldest retained receipts beyond the capacity, keeping their identity.
    fn evict_locked(&self, journal: &mut Journal) {
        while journal.retained.len() > self.shared.retain_capacity {
            let Some(old) = journal.retained.pop_front() else { break };
            if let Some(entry) = journal.entries.remove(&old) {
                let completion = entry.receipt.completion.as_ref().and_then(|completion| {
                    Some(Box::new((completion.get("result")?.as_str()?.into(), entry.completed_ns)))
                });
                journal.tombstones.insert(digest(old.as_bytes()), Tombstone {
                    payload: entry.payload,
                    status: entry.receipt.status,
                    reason: entry.receipt.reason.clone(),
                    admitted_ns: entry.admitted_ns,
                    status_ns: entry.status_ns,
                    completion,
                });
            }
        }
    }

    fn cursor(&self, sequence: u64) -> String {
        format!("{}:{sequence}", self.shared.session)
    }

    fn event_locked(&self, journal: &mut Journal, event: Value) -> String {
        journal.sequence += 1;
        let cursor = self.cursor(journal.sequence);
        let at_ms = self.now_ms();
        journal.events.push_back((
            journal.sequence,
            self.now_ns(),
            Arc::new(PlayerEvent {
                cursor: cursor.clone(),
                at_ms,
                event,
            }),
        ));
        while journal.events.len() > self.shared.event_capacity {
            journal.events.pop_front();
        }
        self.shared.changed.send_replace(journal.sequence);
        cursor
    }

    /// Fences touch only non-terminal receipts (design A2.2). Never-dispatched work is refused;
    /// dispatched work is unknown.
    fn mutation(&self) -> std::sync::MutexGuard<'_, ()> {
        self.shared.mutation.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn journal(&self) -> std::sync::MutexGuard<'_, Journal> {
        self.shared.journal.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    fn live_claims(journal: &Journal, select: impl Fn(&Operation) -> bool) -> Vec<(String, Arc<ClaimSlot>)> {
        let mut claims: Vec<_> = journal.live.iter().filter_map(|id| {
            let entry = journal.entries.get(id)?;
            select(&entry.request.as_ref()?.operation).then_some((id.clone(), entry.claim.clone()?))
        }).collect();
        claims.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        claims
    }

    // Writers serialize with the mutation guard. Drop the journal before taking any claim lock.
    fn fence<'a>(
        &'a self,
        journal: std::sync::MutexGuard<'a, Journal>,
        reason: &'static str,
        select: impl Fn(&Operation) -> bool,
    ) -> std::sync::MutexGuard<'a, Journal> {
        let claims = Self::live_claims(&journal, select);
        drop(journal);
        self.cancel_claims(claims, reason, false);
        self.journal()
    }

    fn cancel_claims(
        &self,
        claims: impl IntoIterator<Item = (String, Arc<ClaimSlot>)>,
        reason: &'static str,
        only_unclaimed: bool,
    ) {
        for (id, claim) in claims {
            if only_unclaimed {
                if let Some(state) = claim.cancel_unclaimed(reason) {
                    self.settle_cancel(&id, state, reason, &[]);
                }
            } else {
                let (state, packets) = claim.try_cancel(reason);
                self.settle_cancel(&id, state, reason, &packets);
            }
        }
    }

    fn settle_cancel(&self, id: &str, state: ClaimState, reason: &'static str, packets: &[u64]) {
        let mut journal = self.journal();
        self.publish_sent_locked(&mut journal, id, packets);
        let Some(entry) = journal.entries.get_mut(id).filter(|entry| !entry.receipt.terminal) else { return };
        let attack_off = entry.request.as_ref().is_some_and(|req| matches!(req.operation, Operation::AttackOff));
        let (status, reason) = match state {
            ClaimState::Cancelled("zone_epoch_changed") if attack_off =>
                (CommandStatus::Refused, "stale_zone_epoch_before_dispatch"),
            ClaimState::Cancelled(reason) => (CommandStatus::Refused, reason),
            _ => (CommandStatus::Unknown, reason),
        };
        let now_ms = self.now_ms();
        let receipt = Arc::make_mut(&mut entry.receipt);
        receipt.status = status;
        receipt.terminal = true;
        receipt.reason = Some(reason.into());
        receipt.evidence = if attack_off && status == CommandStatus::Refused {
            Some(attack_off_not_sent())
        } else {
            Self::with_packets(receipt.evidence.take(), packets)
        };
        receipt.updated_at_ms = now_ms;
        entry.status_ns = self.now_ns();
        let receipt = (*entry.receipt).clone();
        self.retire_locked(&mut journal, id, false);
        self.event_locked(&mut journal, json!({"kind":"command","command":receipt}));
    }

    fn with_packets(evidence: Option<Value>, packets: &[u64]) -> Option<Value> {
        if packets.is_empty() {
            return evidence;
        }
        let mut evidence = evidence.unwrap_or_else(|| json!({"kind":"transport_accepted"}));
        if let Some(fields) = evidence.as_object_mut() {
            fields.insert("packets".into(), json!(packets));
        }
        Some(evidence)
    }

    fn publish_sent_locked(&self, journal: &mut Journal, id: &str, packets: &[u64]) {
        if packets.is_empty() {
            return;
        }
        let Some(entry) = journal.entries.get_mut(id) else { return };
        if entry.receipt.status != CommandStatus::Accepted
            || entry.request.as_ref().is_some_and(|req| matches!(req.operation, Operation::AttackOff))
        {
            return;
        }
        let now_ms = self.now_ms();
        let receipt = Arc::make_mut(&mut entry.receipt);
        receipt.status = CommandStatus::Sent;
        receipt.evidence = Self::with_packets(None, &packets[..1]);
        receipt.updated_at_ms = now_ms;
        entry.status_ns = self.now_ns();
        let receipt = (*entry.receipt).clone();
        self.event_locked(journal, json!({"kind":"command","command":receipt}));
    }

    fn conflict(journal: &Journal, operation: &Operation) -> Option<&'static str> {
        if operation.is_priority() {
            return None;
        }
        let live = || journal.live.iter().filter_map(|id| {
            journal.entries.get(id)?.request.as_ref().map(|req| &req.operation)
        });
        if operation.uses_merchant() && live().any(Operation::uses_merchant) {
            Some("busy_merchant")
        } else if operation.changes_inventory()
            && (journal.inventory_uncertainty.is_some()
                || journal.terminal_loot.as_ref().is_some_and(|claim| claim.loot_active())
                || live().any(Operation::changes_inventory))
        {
            Some("busy_inventory")
        } else if operation.reply_kind().is_some_and(|kind| live().any(|op| op.reply_kind() == Some(kind))) {
            Some("busy_same_kind")
        } else if !operation.is_camp_toggle() && live().any(Operation::spans_fences) {
            Some("lifecycle_pending")
        } else {
            None
        }
    }

    /// PUT processing in the frozen order of design A3: validate the ID, answer a known ID, run
    /// the capacity checks (a 503 consumes nothing), then write the identity, its outcome and the
    /// receipt event in one step under the journal lock.
    fn admit(&self, id: String, identity: Value) -> Result<(StatusCode, CommandReceipt, String), ApiError> {
        if !valid_command_id(&id) {
            return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_command_id".into(), None));
        }
        let payload = digest(canonical(&identity).as_bytes());
        let _mutation = self.mutation();
        let mut journal = self.journal();
        let accepted = Instant::now();
        let now_ms = self.now_ms();
        if let Some(existing) = journal.entries.get(&id) {
            return if existing.payload == payload {
                Ok((StatusCode::OK, (*existing.receipt).clone(), existing.event_cursor.clone()))
            } else {
                Err(changed_payload())
            };
        }
        if let Some(tomb) = journal.tombstones.get(&digest(id.as_bytes())) {
            return if tomb.payload == payload {
                Err(expired(tomb))
            } else {
                Err(changed_payload())
            };
        }
        // Unit operations carry nothing but their kind; an internally tagged enum would ignore
        // extra fields there, so they are checked here (`deny_unknown_fields` covers the rest).
        // Only a JSON object is a command; serde would also accept a positional array.
        if !identity.is_object() {
            return Err(ApiError(StatusCode::UNPROCESSABLE_ENTITY, "invalid_command_payload".into(), None));
        }
        let unit_with_extras = identity["operation"].as_object().is_some_and(|op| {
            matches!(op.get("kind").and_then(Value::as_str),
                Some("stop" | "attack_off" | "sit" | "stand" | "merchant_close" | "camp" | "jump"))
                && op.len() != 1
        });
        if unit_with_extras {
            return Err(ApiError(StatusCode::UNPROCESSABLE_ENTITY, "invalid_command_payload".into(), None));
        }
        // A `goto` or `face` field outside its list is an invalid operation with a receipt, not a
        // malformed body (central-6ly1.4). The payload digest above still covers the whole body.
        let mut parsed = identity.clone();
        let mut unknown_fields: Vec<String> = Vec::new();
        if let Some(op) = parsed.get_mut("operation").and_then(Value::as_object_mut) {
            if let Some(known) = op.get("kind").and_then(Value::as_str).and_then(known_operation_fields) {
                unknown_fields = op.keys().filter(|key| !known.contains(&key.as_str())).cloned().collect();
                op.retain(|key, _| known.contains(&key.as_str()));
            }
        }
        let request: CommandRequest = serde_json::from_value(parsed).map_err(|_| {
            ApiError(StatusCode::UNPROCESSABLE_ENTITY, "invalid_command_payload".into(), None)
        })?;
        let safety = request.operation.is_priority();
        let ordinary_space = journal.identities < self.shared.identity_capacity;
        if !ordinary_space {
            let used = match request.operation {
                Operation::Stop => journal.stop_reserve_used,
                Operation::AttackOff => journal.attack_off_reserve_used,
                _ => {
                    return Err(ApiError(StatusCode::SERVICE_UNAVAILABLE, "session_id_space_exhausted".into(), None))
                }
            };
            if used >= self.shared.safety_reserve {
                return Err(ApiError(StatusCode::SERVICE_UNAVAILABLE, "safety_reserve_exhausted".into(), None));
            }
        }
        // Every live receipt, and every receipt still owing a completion, counts toward the limit;
        // only safety commands are exempt from it (design A3, A2.6).
        if !safety && journal.live.len() + journal.owing.len() >= LIVE_LIMIT {
            return Err(ApiError(StatusCode::SERVICE_UNAVAILABLE, "live_command_limit".into(), None));
        }
        // From here the identity is consumed, whatever the outcome.
        if ordinary_space {
            journal.identities += 1;
        } else if matches!(request.operation, Operation::Stop) {
            journal.stop_reserve_used += 1;
        } else {
            journal.attack_off_reserve_used += 1;
        }
        let mut detail = None;
        let refusal = if request.session != self.shared.session {
            Some("stale_session".to_owned())
        } else if request.zone_epoch != journal.zone_epoch {
            Some("stale_zone_epoch".to_owned())
        } else if !unknown_fields.is_empty() {
            detail = Some(format!("unknown operation field(s): {}", unknown_fields.join(", ")));
            Some("invalid_operation".to_owned())
        } else if let Err(prose) = request.operation.validate() {
            detail = Some(prose.to_owned());
            Some("invalid_operation".to_owned())
        } else if journal.closed || (!safety && !journal.ready) {
            Some("not_ready".to_owned())
        } else if journal.dead && !request.operation.allowed_while_dead() {
            Some("dead".to_owned())
        } else {
            Self::conflict(&journal, &request.operation).map(str::to_owned)
        };
        let status = if refusal.is_some() {
            CommandStatus::Refused
        } else {
            CommandStatus::Accepted
        };
        let receipt = CommandReceipt {
            id: id.clone(),
            status,
            terminal: status.terminal(),
            evidence: (refusal.is_some() && matches!(request.operation, Operation::AttackOff))
                .then(attack_off_not_sent),
            reason: refusal,
            detail,
            accepted_at_ms: now_ms,
            updated_at_ms: now_ms,
            admitted: (status == CommandStatus::Refused).then_some(false),
            completion_pending: None,
            completion: None,
        };
        if status == CommandStatus::Accepted {
            if safety {
                journal = self.fence(journal, "superseded_by_safety_command", |op| {
                    matches!((&request.operation, op),
                        (Operation::Stop, Operation::MoveFor { .. } | Operation::Goto { .. })
                        | (Operation::AttackOff, Operation::Attack { .. }))
                });
            }
            if safety {
                journal.priority.push_back(id.clone());
            } else {
                journal.ordinary.push_back(id.clone());
            }
            journal.live.insert(id.clone());
        }
        journal.entries.insert(
            id.clone(),
            Entry {
                claim: (status == CommandStatus::Accepted)
                    .then(|| Arc::new(ClaimSlot::new(request.zone_epoch, accepted))),
                mailbox_busy: false,
                request: Some(request),
                payload,
                receipt: Arc::new(receipt.clone()),
                event_cursor: String::new(),
                status_ns: self.now_ns(),
                completed_ns: 0,
                admitted_ns: self.now_ns(),
            },
        );
        let cursor = self.event_locked(&mut journal, json!({"kind":"command","command":receipt}));
        if let Some(entry) = journal.entries.get_mut(&id) {
            entry.event_cursor = cursor.clone();
        }
        if status != CommandStatus::Accepted {
            // Terminal at birth: straight into the eviction queue, never live.
            journal.live.insert(id.clone());
            self.retire_locked(&mut journal, &id, false);
        }
        Ok((
            if status == CommandStatus::Accepted {
                StatusCode::ACCEPTED
            } else {
                StatusCode::CONFLICT
            },
            receipt,
            cursor,
        ))
    }

    fn event_batch(&self, after: u64) -> Result<EventBatch, ApiError> {
        // Take event handles under the lock; copy the events outside it.
        let (handles, sequence, gap) = {
            let journal = self.shared.journal.lock().unwrap();
            if after > journal.sequence {
                return Err(ApiError(StatusCode::BAD_REQUEST, "future_event_cursor".into(), None));
            }
            let gap = journal
                .events
                .front()
                .is_some_and(|(first, _, _)| after < first.saturating_sub(1));
            let handles: Vec<Arc<PlayerEvent>> = journal
                .events
                .iter()
                .filter(|(seq, _, _)| *seq > after)
                .map(|(_, _, e)| e.clone())
                .collect();
            (handles, journal.sequence, gap)
        };
        Ok(EventBatch {
            events: handles.iter().map(|e| (**e).clone()).collect(),
            cursor: self.cursor(sequence),
            gap,
        })
    }
}

/// The payload as compared for a retry: serialized JSON (keys are sorted, since `serde_json` is
/// built without `preserve_order`) with `-0.0` written as `0.0`, the one value JSON equality and
/// text equality disagree on.
fn canonical(value: &Value) -> String {
    fn norm(v: &Value) -> Value {
        match v {
            Value::Number(n) if n.as_f64() == Some(0.0) && n.is_f64() => json!(0.0),
            Value::Array(a) => Value::Array(a.iter().map(norm).collect()),
            Value::Object(o) => Value::Object(o.iter().map(|(k, v)| (k.clone(), norm(v))).collect()),
            other => other.clone(),
        }
    }
    norm(value).to_string()
}

/// First 16 bytes of SHA-256: identities and payloads of evicted commands, compared on replay.
fn digest(bytes: &[u8]) -> [u8; 16] {
    let full = Sha256::digest(bytes);
    let mut out = [0u8; 16];
    out.copy_from_slice(&full[..16]);
    out
}

/// Exactly the test axum's `Json` extractor applies: `application/json` or
/// `application/*+json`, parameters parsed (quoted values included), lists rejected.
fn is_json_request(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<mime::Mime>().ok())
        .is_some_and(|m| {
            m.type_() == mime::APPLICATION
                && (m.subtype() == mime::JSON || m.suffix().is_some_and(|s| s == mime::JSON))
        })
}

fn valid_command_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn changed_payload() -> ApiError {
    ApiError(StatusCode::CONFLICT, "command_id_reused_with_changed_payload".into(), None)
}

fn expired(tomb: &Tombstone) -> ApiError {
    ApiError::with_body(
        StatusCode::GONE,
        json!({"error":"command_id_expired","status":tomb.status,"reason":tomb.reason}),
    )
}

#[derive(Debug)]
struct ApiError(StatusCode, String, Option<Value>);

impl ApiError {
    fn with_body(status: StatusCode, body: Value) -> Self {
        Self(status, String::new(), Some(body))
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = self.2.unwrap_or_else(|| json!({"error":self.1}));
        (self.0, Json(body)).into_response()
    }
}

async fn authenticate(
    State(control): State<Control>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let valid = request
        .headers()
        .get_all(axum::http::header::AUTHORIZATION)
        .iter()
        .count()
        == 1
        && request
            .headers()
            .get(axum::http::header::AUTHORIZATION)
            .is_some_and(|value| value.as_bytes() == control.shared.authorization.as_bytes());
    if !valid {
        return ApiError(StatusCode::UNAUTHORIZED, "unauthorized".into(), None).into_response();
    }
    next.run(request).await
}

async fn get_state(State(control): State<Control>) -> Json<Value> {
    Json(control.state())
}

async fn get_command(
    State(control): State<Control>,
    Path(id): Path<String>,
) -> Result<Json<CommandReceipt>, ApiError> {
    control.lookup(&id).map(Json)
}

/// The receipt, plus `event_cursor`: the newest cursor once the command was recorded, so a wait
/// on its events can pass it as `after` and miss nothing.
async fn put_command(
    State(control): State<Control>,
    Path(id): Path<String>,
    request: Request<axum::body::Body>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    // The ID is checked before the body is read (design A3): an invalid ID gets a prompt 400,
    // even from a client that sent headers and then stalled.
    if !valid_command_id(&id) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "invalid_command_id".into(), None));
    }
    if !is_json_request(request.headers()) {
        return Err(ApiError(StatusCode::UNSUPPORTED_MEDIA_TYPE, "content_type_must_be_application_json".into(), None));
    }
    let bytes = axum::body::to_bytes(request.into_body(), 16 * 1024).await.map_err(|_| {
        ApiError(StatusCode::UNPROCESSABLE_ENTITY, "invalid_command_payload".into(), None)
    })?;
    // A body that is not JSON is the same 422 as a payload of the wrong shape.
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| {
        ApiError(StatusCode::UNPROCESSABLE_ENTITY, "invalid_command_payload".into(), None)
    })?;
    let (code, receipt, cursor) = control.admit(id, body)?;
    let mut value = serde_json::to_value(receipt).unwrap();
    value["event_cursor"] = json!(cursor);
    Ok((code, Json(value)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventQuery {
    after: Option<String>,
    wait: Option<f64>,
}

async fn get_events(
    State(control): State<Control>,
    Query(query): Query<EventQuery>,
) -> Result<Json<EventBatch>, ApiError> {
    let after = match query.after {
        None => 0,
        Some(cursor) => {
            let (session, sequence) = cursor.rsplit_once(':').ok_or(ApiError(StatusCode::BAD_REQUEST, "invalid_event_cursor".into(), None))?;
            if session != control.shared.session {
                return Err(ApiError(StatusCode::CONFLICT, "event_cursor_session_changed".into(), None));
            }
            sequence
                .parse()
                .map_err(|_| ApiError(StatusCode::BAD_REQUEST, "invalid_event_cursor".into(), None))?
        }
    };
    let wait = query.wait.unwrap_or(0.0);
    if !wait.is_finite() || !(0.0..=30.0).contains(&wait) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "wait_must_be_between_0_and_30_seconds".into(), None));
    }
    // Subscribe before inspecting the journal, so publication between read and wait is visible.
    let mut changed = control.shared.changed.subscribe();
    let batch = control.event_batch(after)?;
    if !batch.events.is_empty() || batch.gap || wait == 0.0 {
        return Ok(Json(batch));
    }
    // Recheck after every wake until events arrive or the original deadline passes, so a wake
    // that brought no event cannot end the poll early.
    let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(wait);
    loop {
        if tokio::time::timeout_at(deadline, changed.changed()).await.is_err() {
            return Ok(Json(control.event_batch(after)?));
        }
        let batch = control.event_batch(after)?;
        if !batch.events.is_empty() || batch.gap {
            return Ok(Json(batch));
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PacketQuery {
    after: Option<u64>,
    limit: Option<usize>,
    opcode: Option<String>,
    command: Option<String>,
    raw: Option<u8>,
}

async fn get_packets(
    State(control): State<Control>,
    Query(query): Query<PacketQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = query.limit.unwrap_or(500);
    if !(1..=2000).contains(&limit) {
        return Err(ApiError(StatusCode::BAD_REQUEST, "limit_must_be_between_1_and_2000".into(), None));
    }
    let raw = match query.raw {
        None | Some(0) => false,
        Some(1) => true,
        Some(_) => return Err(ApiError(StatusCode::BAD_REQUEST, "raw_must_be_0_or_1".into(), None)),
    };
    let mut page = control.packet_trace.page(
        query.after.unwrap_or(0),
        limit,
        query.opcode.as_deref(),
        query.command.as_deref(),
    );
    if raw {
        for packet in &mut page.packets {
            packet.include_raw_payload();
        }
    }
    Ok(Json(json!({
        "packets": page.packets,
        "next": page.next,
        "gap": page.gap,
        "counters": {
            // Successful EqStream::transmit calls, including retries.
            "sent": page.counts.sent,
            // Successful EqStream::poll_resend transmissions of already-sent datagrams.
            "resent": page.counts.resent,
            // EqStream::on_raw_recv counts socket reads before decoding, including transport control.
            "received": page.counts.received,
            // EqStream's unretried send failures, control queue losses, and reliable sends
            // abandoned at teardown that never reached the socket.
            "dropped_unretried": page.counts.dropped_unretried,
            // EqStream::handle_ordered_decoded counts newly exposed holes in incoming sequences.
            "sequence_gaps": page.counts.sequence_gaps,
        }
    })))
}

#[cfg(test)]
#[path = "control_tests.rs"]
mod tests;

#[path = "control_wait.rs"]
mod control_wait;
