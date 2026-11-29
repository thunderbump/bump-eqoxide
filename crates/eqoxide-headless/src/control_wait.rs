//! `POST /v2/player/wait` (design A5, redesigned for central-6ly1.14).
//!
//! State leaves are level-triggered: they are evaluated against the state current when the
//! predicate is checked, so a state that came and went between checks can be missed. Command and
//! event leaves read the receipt journal and the event ring, which keep every edge.
//!
//! Evaluation runs on one dedicated `wait-eval` OS thread, never on the host loop or the axum
//! workers. Each wake takes the journal lock once for every active waiter and copies only small
//! handles: one `Arc` of the state, a summary per distinct command leaf, and at most
//! `EVENT_TAKE` event `Arc`s. Nothing is freed, scanned beyond that, or allocated in bulk under
//! the lock.
use super::{ApiError, CommandStatus, Control, InventorySend, Journal, PlayerEvent, Shared};
use axum::{
    body::Bytes,
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicU64, Ordering as AtomicOrdering},
        Arc, OnceLock, Weak,
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

/// At most this many waits run at once; the next gets 429 `wait_limit_reached`.
pub(super) const WAIT_LIMIT: usize = 16;
/// The request body, read by the HTTP handler before anything else.
pub(super) const WAIT_BODY_LIMIT: usize = 8 * 1024;
/// How long the handler may spend receiving the body.
pub(super) const WAIT_BODY_READ: Duration = Duration::from_secs(1);
pub(super) const MAX_NODES: usize = 32;
pub(super) const MAX_DEPTH: usize = 3;
pub(super) const MAX_CHILDREN: usize = 8;
pub(super) const MAX_POINTER_BYTES: usize = 128;
pub(super) const MAX_TIMEOUT_MS: u64 = 120_000;
/// Event handles copied in one journal take, shared by every waiter.
pub(super) const EVENT_TAKE: usize = 256;

const STATE_NOTE: &str =
    "state leaves are level-triggered; a state that came and went between evaluations is not seen";
/// Added to a `timeout` for a predicate whose `status` list names a non-terminal status.
const STATUS_NOTE: &str = "a status list naming accepted or sent is matched against the current status only; \
     a status that came and went between evaluations is not seen";

/// Top-level keys of `/v2/player/state` that the journal adds beside the host's state and a
/// predicate may name: each changes only with a state publication or a zone fence.
const METADATA: [&str; 3] = ["session", "zone_epoch", "revision"];
/// Keys `/v2/player/state` computes when it is read (the clock, the newest cursor, and the relog
/// block, which follows a claim's own state). No deadline can date them, so a predicate may not
/// name them: wait on events or receipts instead.
const READ_TIME: [&str; 4] =
    ["event_cursor", "clock_ms", "transactions_blocked_until_relog", "transactions_blocked_by"];

/// Owned by `Shared`: the permits, the worker's channel and the longest journal take seen.
pub(super) struct WaitHub {
    permits: Arc<Semaphore>,
    worker: OnceLock<mpsc::Sender<Job>>,
    longest_take_ns: AtomicU64,
    /// Signalled when a wait's handler goes away, so the worker frees its slot at once.
    cancelled: Arc<tokio::sync::Notify>,
    /// Receipt handles copied and finishing takes made, for tests.
    #[cfg(test)]
    receipt_clones: AtomicU64,
    #[cfg(test)]
    finish_takes: AtomicU64,
}

impl WaitHub {
    pub(super) fn new() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(WAIT_LIMIT)),
            worker: OnceLock::new(),
            longest_take_ns: AtomicU64::new(0),
            cancelled: Arc::new(tokio::sync::Notify::new()),
            #[cfg(test)]
            receipt_clones: AtomicU64::new(0),
            #[cfg(test)]
            finish_takes: AtomicU64::new(0),
        }
    }
}

impl Control {
    /// The longest single journal take by the wait worker so far, in nanoseconds.
    #[cfg(test)]
    pub(crate) fn longest_wait_take_ns(&self) -> u64 {
        self.shared.wait.longest_take_ns.load(AtomicOrdering::Relaxed)
    }
}

/// A finished wait's reply, with its wait slot: the slot is held until the reply's body has been
/// written out, so slow readers cannot hold more reply buffers than there are slots.
type Reply = Result<(Vec<u8>, OwnedSemaphorePermit), ApiError>;

struct Job {
    body: Bytes,
    /// The event sequence when the wait was registered: an event leaf without `after` starts here.
    start: u64,
    deadline: Instant,
    /// `deadline` on the control clock in nanoseconds, for cutting off what came after it.
    deadline_ns: u64,
    reply: oneshot::Sender<Reply>,
    permit: OwnedSemaphorePermit,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitRequest {
    timeout_ms: u64,
    until: Value,
}

enum Node {
    All(Vec<Node>),
    Any(Vec<Node>),
    Command(String, CommandTest),
    Event(EventLeaf),
    State(String, StateTest),
}

enum CommandTest {
    Status(Vec<CommandStatus>),
    Terminal,
    Completed(Option<String>),
}

struct EventLeaf {
    fields: Map<String, Value>,
    /// The last sequence this leaf has examined (or the `after` cursor).
    next: u64,
    /// `after` came from another session: the leaf can never be satisfied.
    foreign: bool,
    matched: Option<Arc<PlayerEvent>>,
    /// Events after `next` were evicted before this leaf read them.
    gap: bool,
}

enum StateTest {
    Eq(Value),
    Ne(Value),
    Lt(Value),
    Le(Value),
    Gt(Value),
    Ge(Value),
    Exists(bool),
    Within { point: Vec<f64>, radius: f64 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Satisfied,
    Pending,
    Impossible,
    Gap,
}

impl Outcome {
    /// `last` is the final evaluation of an expired wait: a pending child can no longer change,
    /// so an `any` with a `gap` child is a `gap`, not a timeout.
    fn combine(children: impl Iterator<Item = Outcome>, all: bool, last: bool) -> Outcome {
        let (mut satisfied, mut pending, mut impossible, mut gap, mut count) =
            (0, false, 0, false, 0);
        for child in children {
            count += 1;
            match child {
                Outcome::Satisfied => satisfied += 1,
                Outcome::Pending => pending = true,
                Outcome::Impossible => impossible += 1,
                Outcome::Gap => gap = true,
            }
        }
        if all {
            if impossible > 0 {
                Outcome::Impossible
            } else if satisfied == count {
                Outcome::Satisfied
            } else if gap {
                Outcome::Gap
            } else {
                Outcome::Pending
            }
        } else if satisfied > 0 {
            Outcome::Satisfied
        } else if impossible == count {
            Outcome::Impossible
        } else if (last || !pending) && gap {
            Outcome::Gap
        } else {
            Outcome::Pending
        }
    }
}

fn invalid_predicate() -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_predicate".into(), None)
}

fn valid_pointer(pointer: &str) -> bool {
    // The root pointer is refused: a whole-state comparison would mean a deep comparison of the
    // largest value on every check.
    !pointer.is_empty()
        && pointer.len() <= MAX_POINTER_BYTES
        && pointer.starts_with('/')
        && pointer.as_bytes().iter().enumerate().all(|(index, byte)| {
            *byte != b'~' || matches!(pointer.as_bytes().get(index + 1), Some(b'0' | b'1'))
        })
}

impl Node {
    fn parse(
        value: Value,
        depth: usize,
        start: u64,
        session: &str,
        remaining: &mut usize,
    ) -> Option<Self> {
        *remaining = remaining.checked_sub(1)?;
        if depth > MAX_DEPTH {
            return None;
        }
        let Value::Object(mut fields) = value else {
            return None;
        };
        if let Some((all, children)) = fields
            .remove("all")
            .map(|v| (true, v))
            .or_else(|| fields.remove("any").map(|v| (false, v)))
        {
            let Value::Array(children) = children else {
                return None;
            };
            if !fields.is_empty() || !(1..=MAX_CHILDREN).contains(&children.len()) {
                return None;
            }
            let children = children
                .into_iter()
                .map(|child| Self::parse(child, depth + 1, start, session, remaining))
                .collect::<Option<_>>()?;
            return Some(if all { Self::All(children) } else { Self::Any(children) });
        }
        if let Some(id) = fields.remove("command") {
            let Value::String(id) = id else { return None };
            if !super::valid_command_id(&id) {
                return None;
            }
            let test = if let Some(statuses) = fields.remove("status") {
                let statuses: Vec<CommandStatus> = serde_json::from_value(statuses).ok()?;
                if statuses.is_empty() {
                    return None;
                }
                CommandTest::Status(statuses)
            } else if let Some(terminal) = fields.remove("terminal") {
                if terminal != Value::Bool(true) {
                    return None;
                }
                CommandTest::Terminal
            } else if fields.remove("completed") == Some(Value::Bool(true)) {
                let result = match fields.remove("result") {
                    None => None,
                    Some(Value::String(result)) if !result.is_empty() => Some(result),
                    Some(_) => return None,
                };
                CommandTest::Completed(result)
            } else {
                return None;
            };
            return fields.is_empty().then_some(Self::Command(id, test));
        }
        if let Some(event) = fields.remove("event") {
            let Value::Object(event) = event else { return None };
            event.get("kind")?.as_str().filter(|kind| !kind.is_empty())?;
            let (next, foreign) = match fields.remove("after") {
                None => (start, false),
                Some(Value::String(after)) => {
                    let (cursor_session, sequence) = after.rsplit_once(':')?;
                    if cursor_session.is_empty()
                        || sequence.is_empty()
                        || !sequence.bytes().all(|b| b.is_ascii_digit())
                    {
                        return None;
                    }
                    let sequence: u64 = sequence.parse().ok()?;
                    if cursor_session != session {
                        (0, true)
                    } else if sequence > start {
                        // A cursor from this session's future cannot be a real cursor.
                        return None;
                    } else {
                        (sequence, false)
                    }
                }
                Some(_) => return None,
            };
            return fields.is_empty().then_some(Self::Event(EventLeaf {
                fields: event,
                next,
                foreign,
                matched: None,
                gap: false,
            }));
        }
        if let Some(Value::Object(mut state)) = fields.remove("state") {
            let Value::String(pointer) = state.remove("pointer")? else {
                return None;
            };
            if !fields.is_empty() || state.len() != 1 || !valid_pointer(&pointer) {
                return None;
            }
            if READ_TIME.contains(&pointer[1..].split('/').next().unwrap_or("")) {
                return None;
            }
            let (op, value) = state.into_iter().next()?;
            return Some(Self::State(pointer, StateTest::parse(&op, value)?));
        }
        None
    }

    fn has_state(&self) -> bool {
        match self {
            Self::All(children) | Self::Any(children) => children.iter().any(Self::has_state),
            Self::State(..) => true,
            _ => false,
        }
    }

    /// A `status` list naming a non-terminal status: matched against the current status only.
    fn has_level_status(&self) -> bool {
        match self {
            Self::All(children) | Self::Any(children) => children.iter().any(Self::has_level_status),
            Self::Command(_, CommandTest::Status(statuses)) => statuses.iter().any(|s| !s.terminal()),
            _ => false,
        }
    }

    fn commands<'a>(&'a self, out: &mut HashSet<&'a str>) {
        match self {
            Self::All(children) | Self::Any(children) => {
                children.iter().for_each(|child| child.commands(out))
            }
            Self::Command(id, _) => {
                out.insert(id);
            }
            _ => {}
        }
    }

    /// The lowest sequence any still-open event leaf has examined.
    fn event_floor(&self) -> Option<u64> {
        match self {
            Self::All(children) | Self::Any(children) => {
                children.iter().filter_map(Self::event_floor).min()
            }
            Self::Event(leaf) if leaf.matched.is_none() && !leaf.foreign && !leaf.gap => {
                Some(leaf.next)
            }
            _ => None,
        }
    }

    fn evaluate(&mut self, view: &View<'_>, path: &str, matches: &mut Vec<Value>) -> Outcome {
        match self {
            Self::All(children) => {
                let outcomes: Vec<Outcome> = children.iter_mut().enumerate()
                    .map(|(index, child)| child.evaluate(view, &format!("{path}/all/{index}"), matches))
                    .collect();
                Outcome::combine(outcomes.into_iter(), true, view.last)
            }
            Self::Any(children) => {
                let outcomes: Vec<Outcome> = children.iter_mut().enumerate()
                    .map(|(index, child)| child.evaluate(view, &format!("{path}/any/{index}"), matches))
                    .collect();
                Outcome::combine(outcomes.into_iter(), false, view.last)
            }
            Self::Command(id, test) => {
                let outcome = view.command(id, test);
                if outcome == Outcome::Satisfied {
                    // The status that satisfied the leaf: the receipt shown is read later and can
                    // have moved on from a non-terminal status.
                    let status = view.snapshot.commands.get(id.as_str()).map(|s| s.status);
                    matches.push(json!({"path":path,"command_id":id,"status":status}));
                }
                outcome
            }
            Self::Event(leaf) => {
                let outcome = view.event(leaf);
                if outcome == Outcome::Satisfied {
                    if let Some(event) = &leaf.matched {
                        matches.push(json!({"path":path,"event":event.event,"cursor":event.cursor}));
                    }
                }
                outcome
            }
            Self::State(pointer, test) => {
                // No state from before the deadline is known: undecided, not false.
                if view.state.is_some() && test.matches(view.state_value(pointer).as_deref()) {
                    Outcome::Satisfied
                } else {
                    Outcome::Pending
                }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Within {
    point: Vec<f64>,
    radius: f64,
}

impl StateTest {
    fn parse(op: &str, value: Value) -> Option<Self> {
        Some(match op {
            "eq" => Self::Eq(value),
            "ne" => Self::Ne(value),
            "lt" if value.is_number() => Self::Lt(value),
            "le" if value.is_number() => Self::Le(value),
            "gt" if value.is_number() => Self::Gt(value),
            "ge" if value.is_number() => Self::Ge(value),
            "exists" => Self::Exists(value.as_bool()?),
            "within" if value.is_object() => {
                let Within { point, radius } = serde_json::from_value(value).ok()?;
                if !(2..=3).contains(&point.len())
                    || !radius.is_finite()
                    || radius < 0.0
                    || !point.iter().all(|c| c.is_finite())
                {
                    return None;
                }
                Self::Within { point, radius }
            }
            _ => return None,
        })
    }

    fn matches(&self, actual: Option<&Value>) -> bool {
        if let Self::Exists(want) = self {
            return actual.is_some() == *want;
        }
        let Some(actual) = actual else { return false };
        match self {
            Self::Eq(want) => json_equal(actual, want),
            Self::Ne(want) => {
                same_kind(actual, want) && !json_equal(actual, want)
            }
            Self::Lt(want) => compare_numbers(actual, want) == Some(Ordering::Less),
            Self::Le(want) => matches!(compare_numbers(actual, want), Some(Ordering::Less | Ordering::Equal)),
            Self::Gt(want) => compare_numbers(actual, want) == Some(Ordering::Greater),
            Self::Ge(want) => matches!(compare_numbers(actual, want), Some(Ordering::Greater | Ordering::Equal)),
            Self::Within { point, radius } => actual.as_array().is_some_and(|coords| {
                if !(point.len()..=3).contains(&coords.len()) || !coords.iter().all(Value::is_number) {
                    return false;
                }
                let distance = coords
                    .iter()
                    .zip(point)
                    .fold(0.0_f64, |distance, (coord, want)| distance.hypot(coord.as_f64().unwrap() - want));
                distance <= *radius
            }),
            Self::Exists(_) => unreachable!(),
        }
    }
}

fn same_kind(a: &Value, b: &Value) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
}

fn compare_numbers(a: &Value, b: &Value) -> Option<Ordering> {
    fn integer(value: &Value) -> Option<i128> {
        value.as_i64().map(i128::from).or_else(|| value.as_u64().map(i128::from))
    }
    fn compare_integer_with_float(integer: i128, float: f64) -> Ordering {
        integer
            .cmp(&(float as i128))
            .then_with(|| 0.0_f64.partial_cmp(&float.fract()).unwrap_or(Ordering::Equal))
    }
    match (integer(a), integer(b)) {
        (Some(a), Some(b)) => Some(a.cmp(&b)),
        (Some(a), None) => Some(compare_integer_with_float(a, b.as_f64()?)),
        (None, Some(b)) => Some(compare_integer_with_float(b, a.as_f64()?).reverse()),
        _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

/// JSON equality with numbers compared by value (90 equals 90.0).
fn json_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(_), Value::Number(_)) => compare_numbers(left, right) == Some(Ordering::Equal),
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len() && left.iter().zip(right).all(|(l, r)| json_equal(l, r))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left.iter().all(|(key, l)| right.get(key).is_some_and(|r| json_equal(l, r)))
        }
        _ => left == right,
    }
}

impl EventLeaf {
    fn matches(&self, event: &PlayerEvent) -> bool {
        self.fields
            .iter()
            .all(|(key, value)| event.event.get(key).is_some_and(|actual| json_equal(actual, value)))
    }
}

/// What a command leaf needs from a receipt, copied under the journal lock.
#[derive(Clone)]
struct Summary {
    status: CommandStatus,
    /// Control-clock nanoseconds of the last status change.
    status_ns: u64,
    completion_pending: bool,
    /// The completion's result and when it was written.
    completion: Option<(Option<String>, u64)>,
    /// When it was admitted (0 for an evicted receipt, admitted long before).
    admitted_ns: u64,
}

/// One journal take, shared by every waiter in a wake.
struct Snapshot {
    session: String,
    event_cursor: String,
    state: Arc<Value>,
    state_at_ns: u64,
    /// When the lock was taken: every event after `sequence` was published after it.
    taken_ns: u64,
    zone_epoch: u64,
    revision: u64,
    sequence: u64,
    blocked: Value,
    clock_ms: u64,
    commands: HashMap<String, Summary>,
    /// Events after `floor`, oldest first, at most `EVENT_TAKE`.
    events: Vec<(u64, u64, Arc<PlayerEvent>)>,
    oldest: Option<u64>,
    /// Some events after the last one taken were left for the next take.
    more: bool,
}

/// A snapshot as one waiter sees it: what was published after its deadline is hidden.
struct View<'a> {
    snapshot: &'a Snapshot,
    /// The newest state, with its zone epoch and revision, that this waiter has seen from before
    /// its deadline. `None` when every one it has seen came later: its state leaves then stay
    /// pending.
    state: Option<&'a Seen>,
    deadline_ns: u64,
    /// The final evaluation of an expired wait whose scan reached its deadline.
    last: bool,
}

/// A state and the metadata that changes with it, as of one take.
struct Seen {
    state: Arc<Value>,
    zone_epoch: u64,
    revision: u64,
}

impl View<'_> {
    /// Borrowed from the state: a pointer never copies the subtree it names.
    fn state_value(&self, pointer: &str) -> Option<std::borrow::Cow<'_, Value>> {
        let top = pointer[1..].split('/').next().unwrap_or("");
        let seen = self.state?;
        if METADATA.contains(&top) {
            let meta = json!({
                "session": self.snapshot.session,
                "zone_epoch": seen.zone_epoch,
                "revision": seen.revision,
            });
            return meta.pointer(pointer).cloned().map(std::borrow::Cow::Owned);
        }
        seen.state.pointer(pointer).map(std::borrow::Cow::Borrowed)
    }

    fn command(&self, id: &str, test: &CommandTest) -> Outcome {
        // An ID admitted after the deadline is undecided here too: its status was set after it.
        let Some(summary) = self.snapshot.commands.get(id) else {
            // Not submitted yet, or never: wait for it (the timeout names it).
            return Outcome::Pending;
        };
        // A status set after the deadline does not count.
        if summary.status_ns > self.deadline_ns {
            return Outcome::Pending;
        }
        let terminal = summary.status.terminal();
        match test {
            CommandTest::Status(statuses) => {
                if statuses.contains(&summary.status) {
                    Outcome::Satisfied
                } else if terminal {
                    Outcome::Impossible
                } else {
                    Outcome::Pending
                }
            }
            CommandTest::Terminal => {
                if terminal { Outcome::Satisfied } else { Outcome::Pending }
            }
            CommandTest::Completed(want) => match &summary.completion {
                Some((result, at_ns)) => {
                    if *at_ns > self.deadline_ns {
                        Outcome::Pending
                    } else if want.as_ref().is_none_or(|want| result.as_deref() == Some(want.as_str())) {
                        Outcome::Satisfied
                    } else {
                        Outcome::Impossible
                    }
                }
                // Terminal, owes nothing and has no completion: none will come. An owing receipt
                // is never evicted, so an evicted one's summary never owes.
                None if terminal && !summary.completion_pending => Outcome::Impossible,
                None => Outcome::Pending,
            },
        }
    }

    fn event(&self, leaf: &mut EventLeaf) -> Outcome {
        if leaf.matched.is_some() {
            return Outcome::Satisfied;
        }
        if leaf.foreign {
            return Outcome::Impossible;
        }
        if leaf.gap {
            return Outcome::Gap;
        }
        // Events after this leaf's position were evicted before it read them. The wait cannot
        // date them, so some may have come before the deadline.
        if self.snapshot.oldest.is_some_and(|oldest| oldest > leaf.next.saturating_add(1)) {
            leaf.gap = true;
            return Outcome::Gap;
        }
        for (sequence, at_ns, event) in &self.snapshot.events {
            if *sequence <= leaf.next {
                continue;
            }
            // Read through the deadline: nothing later counts.
            if *at_ns > self.deadline_ns {
                return Outcome::Pending;
            }
            leaf.next = *sequence;
            if leaf.matches(event) {
                leaf.matched = Some(event.clone());
                return Outcome::Satisfied;
            }
        }
        Outcome::Pending
    }
}

/// Every distinct command id the waiters name, with its tombstone digest, hashed off the lock
/// once per change to the set of waiters.
fn command_ids(waiters: &[Waiter]) -> Vec<(String, [u8; 16])> {
    let mut ids = HashSet::new();
    for waiter in waiters {
        waiter.node.commands(&mut ids);
    }
    ids.into_iter().map(|id| (id.to_owned(), super::digest(id.as_bytes()))).collect()
}

fn gather(shared: &Shared, ids: &[(String, [u8; 16])], floor: Option<u64>) -> Snapshot {
    let (snapshot, summaries, took) = {
        let journal: std::sync::MutexGuard<'_, Journal> =
            shared.journal.lock().unwrap_or_else(|poison| poison.into_inner());
        // Hold time only: waiting for the host to release the lock is not work under it.
        let started = std::time::Instant::now();
        let taken_ns = shared.started.elapsed().as_nanos() as u64;
        let blocked = journal
            .inventory_uncertainty
            .as_ref()
            .filter(|block| block.claim.inventory_send() == InventorySend::Accepted)
            .map_or(Value::Null, |block| json!({"command":block.command,"reason":block.reason}));
        let mut summaries = Vec::with_capacity(ids.len());
        for (id, digest) in ids {
            summaries.push(if let Some(entry) = journal.entries.get(id) {
                let receipt = &entry.receipt;
                Some(Summary {
                    status: receipt.status,
                    status_ns: entry.status_ns,
                    completion_pending: receipt.completion_pending == Some(true),
                    completion: receipt.completion.as_ref().map(|c| {
                        (c.get("result").and_then(Value::as_str).map(str::to_owned), entry.completed_ns)
                    }),
                    admitted_ns: entry.admitted_ns,
                })
            } else {
                // An evicted receipt keeps its final status, its time and its completion result.
                journal.tombstones.get(digest).map(|tombstone| Summary {
                    status: tombstone.status,
                    status_ns: tombstone.status_ns,
                    completion_pending: false,
                    completion: tombstone
                        .completion
                        .as_deref()
                        .map(|(result, at_ns)| (Some(result.to_string()), *at_ns)),
                    admitted_ns: tombstone.admitted_ns,
                })
            });
        }
        let oldest = journal.events.front().map(|(sequence, _, _)| *sequence);
        let mut events = Vec::new();
        let mut more = false;
        if let Some(floor) = floor {
            // The ring is ordered by sequence: skip to the floor without visiting older events.
            let first = journal.events.partition_point(|(sequence, _, _)| *sequence <= floor);
            let available = journal.events.len() - first;
            let take = available.min(EVENT_TAKE);
            events.reserve_exact(take);
            events.extend(journal.events.range(first..first + take).map(|(s, t, e)| (*s, *t, e.clone())));
            more = available > take;
        }
        let snapshot = Snapshot {
            session: String::new(),
            event_cursor: String::new(),
            state: journal.state.clone(),
            state_at_ns: journal.state_at_ns,
            taken_ns,
            zone_epoch: journal.zone_epoch,
            revision: journal.revision,
            sequence: journal.sequence,
            blocked,
            clock_ms: shared.started.elapsed().as_millis() as u64,
            commands: HashMap::new(),
            events,
            oldest,
            more,
        };
        (snapshot, summaries, started.elapsed().as_nanos() as u64)
    };
    shared.wait.longest_take_ns.fetch_max(took, AtomicOrdering::Relaxed);
    let mut snapshot = snapshot;
    snapshot.commands = ids
        .iter()
        .zip(summaries)
        .filter_map(|((id, _), summary)| Some((id.clone(), summary?)))
        .collect();
    snapshot.session = shared.session.clone();
    snapshot.event_cursor = cursor(shared, snapshot.sequence);
    snapshot
}

/// The one extra take a finished wait makes: it copies a handle to each distinct matched
/// receipt (at most 28 `Arc` clones, no receipt copied) and, for a timeout, finds the deadline's
/// cursor by a binary search of the ring. Serialization happens after the lock is released. An
/// evicted receipt is rendered from its tombstone as `{"id","status","reason","expired":true}`.
/// Returns the reply's event sequence.
fn finish_take(shared: &Shared, matches: &mut [Value], timeout: Option<(u64, u64)>, newest: u64) -> u64 {
    let mut ids: Vec<String> = matches
        .iter()
        .filter_map(|m| m.get("command_id")?.as_str().map(str::to_owned))
        .collect();
    ids.sort();
    ids.dedup();
    if ids.is_empty() && timeout.is_none() {
        return newest;
    }
    let digests: Vec<[u8; 16]> = ids.iter().map(|id| super::digest(id.as_bytes())).collect();
    enum Found {
        Receipt(Arc<super::CommandReceipt>),
        Expired(CommandStatus, Option<String>),
    }
    let (found, sequence): (Vec<Option<Found>>, u64) = {
        let journal = shared.journal.lock().unwrap_or_else(|poison| poison.into_inner());
        let started = std::time::Instant::now();
        #[cfg(test)]
        {
            shared.wait.receipt_clones.fetch_add(ids.len() as u64, AtomicOrdering::Relaxed);
            shared.wait.finish_takes.fetch_add(1, AtomicOrdering::Relaxed);
        }
        let found = ids
            .iter()
            .zip(&digests)
            .map(|(id, digest)| match journal.entries.get(id) {
                Some(entry) => Some(Found::Receipt(entry.receipt.clone())),
                None => journal
                    .tombstones
                    .get(digest)
                    .map(|tomb| Found::Expired(tomb.status, tomb.reason.clone())),
            })
            .collect();
        // The newest event at or before the deadline; if the ring no longer holds one, the
        // newest sequence the wait saw before its deadline, which is never later.
        let sequence = match timeout {
            Some((deadline_ns, seen)) => {
                let after = journal.events.partition_point(|(_, at_ns, _)| *at_ns <= deadline_ns);
                after.checked_sub(1).map_or(seen, |index| journal.events[index].0.max(seen))
            }
            None => newest,
        };
        shared
            .wait
            .longest_take_ns
            .fetch_max(started.elapsed().as_nanos() as u64, AtomicOrdering::Relaxed);
        (found, sequence)
    };
    let rendered: HashMap<&str, Value> = ids
        .iter()
        .zip(found)
        .filter_map(|(id, found)| {
            let value = match found? {
                Found::Receipt(receipt) => serde_json::to_value(&*receipt).ok()?,
                Found::Expired(status, reason) => {
                    json!({"id":id,"status":status,"reason":reason,"expired":true})
                }
            };
            Some((id.as_str(), value))
        })
        .collect();
    for entry in matches.iter_mut() {
        let Some(object) = entry.as_object_mut() else { continue };
        let Some(id) = object.get("command_id").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        if let Some(receipt) = rendered.get(id.as_str()) {
            object.remove("command_id");
            object.insert("command".into(), receipt.clone());
        }
    }
    sequence
}

struct Waiter {
    node: Node,
    deadline: Instant,
    deadline_ns: u64,
    /// The newest state seen that was published before the deadline (a handle, not a copy).
    seen: Option<Seen>,
    reply: Option<oneshot::Sender<Reply>>,
    permit: Option<OwnedSemaphorePermit>,
    /// The newest journal sequence seen in a take that began before the deadline (at first, the
    /// registration sequence): never later than the deadline's own sequence.
    seen_sequence: u64,
    has_state: bool,
    has_level_status: bool,
}

fn cursor(shared: &Shared, sequence: u64) -> String {
    format!("{}:{sequence}", shared.session)
}

/// The state as `GET /v2/player/state` shows it, written straight from the shared handle: the
/// journal's metadata replaces or joins the host's keys, in the same sorted order, with no copy.
struct StateReply<'a> {
    state: &'a Value,
    meta: std::collections::BTreeMap<&'static str, Value>,
}

impl serde::Serialize for StateReply<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let Value::Object(fields) = self.state else {
            return self.state.serialize(serializer);
        };
        let mut map = serializer.serialize_map(None)?;
        let mut meta = self.meta.iter().peekable();
        for (key, value) in fields {
            while let Some((name, extra)) = meta.next_if(|(name, _)| **name < key.as_str()) {
                map.serialize_entry(name, extra)?;
            }
            match meta.next_if(|(name, _)| **name == key.as_str()) {
                Some((name, extra)) => map.serialize_entry(name, extra)?,
                None => map.serialize_entry(key, value)?,
            }
        }
        for (name, extra) in meta {
            map.serialize_entry(name, extra)?;
        }
        map.end()
    }
}

fn state_reply<'a>(shared: &Shared, snapshot: &Snapshot, sequence: u64, seen: &'a Seen) -> StateReply<'a> {
    let meta = [
        ("session", json!(shared.session)),
        ("zone_epoch", json!(seen.zone_epoch)),
        ("revision", json!(seen.revision)),
        ("event_cursor", json!(cursor(shared, sequence))),
        ("clock_ms", json!(snapshot.clock_ms)),
        ("transactions_blocked_until_relog", json!(!snapshot.blocked.is_null())),
        ("transactions_blocked_by", snapshot.blocked.clone()),
    ]
    .into_iter()
    .collect();
    StateReply { state: &seen.state, meta }
}

fn reply_body(
    shared: &Shared,
    result: &str,
    snapshot: &Snapshot,
    sequence: u64,
    seen: &Seen,
    matches: Vec<Value>,
    extra: Map<String, Value>,
) -> Vec<u8> {
    #[derive(serde::Serialize)]
    #[serde(untagged)]
    enum Field<'a> {
        Json(Value),
        State(StateReply<'a>),
    }
    let mut body: std::collections::BTreeMap<String, Field<'_>> = extra
        .into_iter()
        .map(|(key, value)| (key, Field::Json(value)))
        .collect();
    body.insert("result".into(), Field::Json(json!(result)));
    body.insert("at_ms".into(), Field::Json(json!(snapshot.clock_ms)));
    body.insert("state".into(), Field::State(state_reply(shared, snapshot, sequence, seen)));
    body.insert("matches".into(), Field::Json(Value::Array(matches)));
    body.insert("cursor".into(), Field::Json(json!(cursor(shared, sequence))));
    body.insert("detail".into(), Field::Json(Value::Null));
    serde_json::to_vec(&body).unwrap_or_default()
}

fn unknown_commands(node: &Node, snapshot: &Snapshot, deadline_ns: u64) -> Vec<String> {
    let mut ids = HashSet::new();
    node.commands(&mut ids);
    let mut unknown: Vec<String> = ids
        .into_iter()
        .filter(|id| snapshot.commands.get(*id).is_none_or(|s| s.admitted_ns > deadline_ns))
        .map(str::to_owned)
        .collect();
    unknown.sort();
    unknown
}

/// A waiter times out only on a snapshot taken strictly after its deadline, which therefore
/// holds everything published up to and at it.
fn finish(shared: &Shared, waiter: &mut Waiter, snapshot: &Snapshot) -> bool {
    if snapshot.taken_ns <= waiter.deadline_ns {
        waiter.seen_sequence = waiter.seen_sequence.max(snapshot.sequence);
    }
    if snapshot.state_at_ns <= waiter.deadline_ns {
        waiter.seen = Some(Seen {
            state: snapshot.state.clone(),
            zone_epoch: snapshot.zone_epoch,
            revision: snapshot.revision,
        });
    }
    let mut matches = Vec::new();
    let mut view = View { snapshot, state: waiter.seen.as_ref(), deadline_ns: waiter.deadline_ns, last: false };
    let mut outcome = waiter.node.evaluate(&view, "/until", &mut matches);
    // Strictly after: anything published later carries a later time, so a take at the deadline's
    // own nanosecond could still be followed by an event that the tie rule counts.
    let expired = snapshot.taken_ns > waiter.deadline_ns;
    // Not done while events published before the deadline are still unread: the chunk must be
    // the last one, or must already reach past the deadline.
    let scanned = !snapshot.more
        || snapshot.events.last().is_some_and(|(_, at_ns, _)| *at_ns > waiter.deadline_ns);
    if outcome == Outcome::Pending && expired && scanned {
        // Nothing can change now: decide once more with every pending child final. Leaves only
        // move forward and keep what they found, so this second pass reads nothing new.
        view.last = true;
        matches.clear();
        outcome = waiter.node.evaluate(&view, "/until", &mut matches);
    }
    let (result, mut extra) = match outcome {
        Outcome::Satisfied => ("satisfied", Map::new()),
        Outcome::Impossible => ("impossible", Map::new()),
        Outcome::Gap => {
            let mut extra = Map::new();
            if let Some(floor) = waiter.node.gap_floor() {
                extra.insert("gap_after".into(), json!(cursor(shared, floor)));
            }
            ("gap", extra)
        }
        Outcome::Pending if expired && scanned => ("timeout", Map::new()),
        Outcome::Pending => return false,
    };
    if result == "timeout" {
        let mut notes = Vec::new();
        if waiter.has_state {
            notes.push(json!(STATE_NOTE));
        }
        if waiter.has_level_status {
            notes.push(json!(STATUS_NOTE));
        }
        let unknown = unknown_commands(&waiter.node, snapshot, waiter.deadline_ns);
        if !unknown.is_empty() {
            notes.push(json!(format!("no command with id {} was submitted before the deadline", unknown.join(", "))));
            extra.insert("unknown_commands".into(), json!(unknown));
        }
        if !notes.is_empty() {
            extra.insert("notes".into(), json!(notes));
        }
    }
    // A timeout's cursors stop at the deadline, so the next wait chained from them reads every
    // event this one did not.
    let timeout = (result == "timeout").then_some((waiter.deadline_ns, waiter.seen_sequence));
    let sequence = finish_take(shared, &mut matches, timeout, snapshot.sequence);
    // The state it was decided against; with none from before the deadline, the newest.
    let seen = waiter.seen.take().unwrap_or_else(|| Seen {
        state: snapshot.state.clone(),
        zone_epoch: snapshot.zone_epoch,
        revision: snapshot.revision,
    });
    if let (Some(reply), Some(permit)) = (waiter.reply.take(), waiter.permit.take()) {
        let body = reply_body(shared, result, snapshot, sequence, &seen, matches, extra);
        let _ = reply.send(Ok((body, permit)));
    }
    true
}

impl Node {
    fn gap_floor(&self) -> Option<u64> {
        match self {
            Self::All(children) | Self::Any(children) => children.iter().filter_map(Self::gap_floor).min(),
            Self::Event(leaf) if leaf.gap => Some(leaf.next),
            _ => None,
        }
    }
}

fn parse_job(shared: &Shared, job: &Job) -> Result<Node, ApiError> {
    let value: Value = serde_json::from_slice(&job.body).map_err(|_| invalid_predicate())?;
    // Positional (array) forms are not accepted for the envelope.
    if !value.is_object() {
        return Err(invalid_predicate());
    }
    let request: WaitRequest = serde_json::from_value(value).map_err(|_| invalid_predicate())?;
    if !(1..=MAX_TIMEOUT_MS).contains(&request.timeout_ms) {
        return Err(invalid_predicate());
    }
    let mut remaining = MAX_NODES;
    Node::parse(request.until, 1, job.start, &shared.session, &mut remaining).ok_or_else(invalid_predicate)
}

fn spawn_worker(shared: &Arc<Shared>) -> mpsc::Sender<Job> {
    let (tx, rx) = mpsc::channel::<Job>(WAIT_LIMIT);
    let weak = Arc::downgrade(shared);
    let events = shared.changed.subscribe();
    let states = shared.state_changed.subscribe();
    let cancelled = shared.wait.cancelled.clone();
    std::thread::Builder::new()
        .name("wait-eval".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build();
            if let Ok(runtime) = runtime {
                runtime.block_on(worker(weak, rx, events, states, cancelled));
            }
        })
        .expect("spawn wait-eval thread");
    tx
}

async fn worker(
    shared: Weak<Shared>,
    mut jobs: mpsc::Receiver<Job>,
    mut events: tokio::sync::watch::Receiver<u64>,
    mut states: tokio::sync::watch::Receiver<u64>,
    cancelled: Arc<tokio::sync::Notify>,
) {
    let mut waiters: Vec<Waiter> = Vec::new();
    // Command ids and their digests, rebuilt only when a wait joins or leaves.
    let mut ids: Option<Vec<(String, [u8; 16])>> = None;
    loop {
        // Wait for a job, an event or receipt change, a state publication, or a deadline. The
        // watches coalesce: many publications between wakes are one wake.
        let next_deadline = waiters.iter().map(|w| w.deadline).min();
        tokio::select! {
            job = jobs.recv() => match job {
                Some(job) => {
                    accept(&shared, &mut waiters, job);
                    ids = None;
                }
                None => return,
            },
            changed = events.changed() => if changed.is_err() { return },
            changed = states.changed() => if changed.is_err() { return },
            // A handler went away: free its slot now, with no journal take.
            _ = cancelled.notified() => {
                let before = waiters.len();
                waiters.retain(|waiter| waiter.reply.as_ref().is_some_and(|reply| !reply.is_closed()));
                if waiters.len() != before {
                    ids = None;
                }
                continue;
            }
            _ = async {
                match next_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {}
        }
        let Some(strong) = shared.upgrade() else { return };
        // Take as many times as needed to read every event published so far, in chunks. New
        // waits join between chunks, so none waits for another's scan before its first read.
        loop {
            while let Ok(job) = jobs.try_recv() {
                accept(&shared, &mut waiters, job);
                ids = None;
            }
            if waiters.is_empty() {
                break;
            }
            let floor = waiters.iter().filter_map(|w| w.node.event_floor()).min();
            let snapshot = gather(&strong, ids.get_or_insert_with(|| command_ids(&waiters)), floor);
            let before = waiters.len();
            waiters.retain_mut(|waiter| {
                let done = waiter.reply.as_ref().is_none_or(|reply| reply.is_closed())
                    || finish(&strong, waiter, &snapshot);
                !done
            });
            if waiters.len() != before {
                ids = None;
            }
            if !snapshot.more {
                break;
            }
            // Let the host and the API in between chunks.
            tokio::task::yield_now().await;
        }
        drop(strong);
    }
}

fn accept(shared: &Weak<Shared>, waiters: &mut Vec<Waiter>, mut job: Job) {
    let Some(strong) = shared.upgrade() else { return };
    match parse_job(&strong, &job) {
        Ok(node) => waiters.push(Waiter {
            has_state: node.has_state(),
            has_level_status: node.has_level_status(),
            node,
            deadline: job.deadline,
            deadline_ns: job.deadline_ns,
            seen: None,
            reply: Some(std::mem::replace(&mut job.reply, oneshot::channel().0)),
            permit: Some(job.permit),
            seen_sequence: job.start,
        }),
        Err(error) => {
            let _ = job.reply.send(Err(error));
        }
    }
}

fn wait_limit() -> ApiError {
    ApiError(StatusCode::TOO_MANY_REQUESTS, "wait_limit_reached".into(), None)
}

pub(super) async fn post_wait(
    State(control): State<Control>,
    request: Request<axum::body::Body>,
) -> Response {
    match run_wait(control, request).await {
        Ok((bytes, permit)) => (
            StatusCode::OK,
            [
                (axum::http::header::CONTENT_TYPE, "application/json".to_owned()),
                (axum::http::header::CONTENT_LENGTH, bytes.len().to_string()),
            ],
            streamed(bytes, permit),
        )
            .into_response(),
        Err(error) => error.into_response(),
    }
}

/// The reply body in 64 KiB pieces, each copied from the reply when hyper asks for it, holding
/// the wait slot until the last piece is taken. A slow reader then holds one slot, and at most
/// the pieces hyper has buffered once the slot is free.
fn streamed(bytes: Vec<u8>, permit: OwnedSemaphorePermit) -> axum::body::Body {
    const PIECE: usize = 64 * 1024;
    let stream = futures_util::stream::unfold((bytes, 0, Some(permit)), |(bytes, offset, permit)| async move {
        if offset >= bytes.len() {
            drop(permit);
            return None;
        }
        let end = (offset + PIECE).min(bytes.len());
        let piece = Bytes::copy_from_slice(&bytes[offset..end]);
        Some((Ok::<_, std::convert::Infallible>(piece), (bytes, end, permit)))
    });
    axum::body::Body::from_stream(stream)
}

async fn run_wait(control: Control, request: Request<axum::body::Body>) -> Result<(Vec<u8>, OwnedSemaphorePermit), ApiError> {
    if !super::is_json_request(request.headers()) {
        return Err(ApiError(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "content_type_must_be_application_json".into(),
            None,
        ));
    }
    let shared = &control.shared;
    let permit = shared.wait.permits.clone().try_acquire_owned().map_err(|_| wait_limit())?;
    // The body is bounded in size and in receive time before any parsing: a slow or chunked body
    // cannot hold this worker past the read deadline.
    let body = tokio::time::timeout(
        WAIT_BODY_READ,
        axum::body::to_bytes(request.into_body(), WAIT_BODY_LIMIT),
    )
    .await
    .map_err(|_| invalid_predicate())?
    .map_err(|_| invalid_predicate())?;
    // The timeout is read here only to set the deadline; the worker validates it again.
    let timeout_ms = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|v| v.get("timeout_ms").and_then(Value::as_u64))
        .filter(|ms| (1..=MAX_TIMEOUT_MS).contains(ms))
        .ok_or_else(invalid_predicate)?;
    let (start, registered_ns) = {
        let journal = shared.journal.lock().unwrap_or_else(|poison| poison.into_inner());
        (journal.sequence, shared.started.elapsed().as_nanos() as u64)
    };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let deadline_ns = registered_ns + timeout_ms * 1_000_000;
    let sender = shared.wait.worker.get_or_init(|| spawn_worker(shared));
    let (reply, response) = oneshot::channel();
    sender
        .try_send(Job { body, start, deadline, deadline_ns, reply, permit })
        .map_err(|_| wait_limit())?;
    // If this handler is dropped (the client went away), the worker frees the slot at once.
    struct Cancel(Arc<tokio::sync::Notify>);
    impl Drop for Cancel {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    let _cancel = Cancel(shared.wait.cancelled.clone());
    // The handler is parked on the reply: a long wait costs no worker thread.
    response
        .await
        .map_err(|_| ApiError(StatusCode::SERVICE_UNAVAILABLE, "wait_worker_stopped".into(), None))?
}


#[cfg(test)]
#[path = "control_wait_tests.rs"]
mod tests;
