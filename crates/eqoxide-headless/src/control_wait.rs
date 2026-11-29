//! A5 predicates read a single publication of state, receipts, and events.
use super::{
    json_content_type, valid_command_id, ApiError, CommandReceipt, CommandStatus, Control,
    InventorySend, Journal, PlayerEvent,
};
use axum::{
    body::{Body, Bytes},
    extract::State,
    http::{Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{
    cmp::Ordering,
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::{sleep_until, Instant},
};

pub(super) const WAIT_LIMIT: usize = 16;
const PUBLICATION_HISTORY: usize = 512;
const HISTORY_BYTES: usize = 32 * 1024 * 1024;
const WAIT_BODY_LIMIT: usize = 2 * 1024 * 1024;
const MAX_NODES: usize = 512;
const MAX_POINTER_BYTES: usize = 512;
const EVENT_CHUNK: usize = 256;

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
    Event(EventTest),
    State(String, StateTest),
}

enum CommandTest {
    Status(Vec<CommandStatus>),
    Terminal,
    Completed(Option<String>),
}

struct EventTest {
    fields: Map<String, Value>,
    after: Cursor,
    matched: Option<Arc<PlayerEvent>>,
    gap: Option<u64>,
    seeding: bool,
}

struct Cursor {
    session: String,
    sequence: u64,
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

impl Node {
    fn parse(
        value: Value,
        depth: usize,
        start: u64,
        session: &str,
        remaining: &mut usize,
    ) -> Option<Self> {
        *remaining = remaining.checked_sub(1)?;
        if depth > 4 {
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
            if !fields.is_empty() || !(1..=16).contains(&children.len()) {
                return None;
            }
            let children = children
                .into_iter()
                .map(|child| Self::parse(child, depth + 1, start, session, remaining))
                .collect::<Option<_>>()?;
            return Some(if all {
                Self::All(children)
            } else {
                Self::Any(children)
            });
        }
        if let Some(id) = fields.remove("command") {
            let Value::String(id) = id else { return None };
            if !valid_command_id(&id) {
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
                let result = fields
                    .remove("result")
                    .map(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned));
                CommandTest::Completed(match result {
                    Some(result) => Some(result?),
                    None => None,
                })
            } else {
                return None;
            };
            return fields.is_empty().then_some(Self::Command(id, test));
        }
        if let Some(Value::Object(event)) = fields.remove("event") {
            event
                .get("kind")?
                .as_str()
                .filter(|kind| !kind.is_empty())?;
            let after = match fields.remove("after") {
                None => Cursor {
                    session: session.to_owned(),
                    sequence: start,
                },
                Some(after) => {
                    let (session, sequence) = after.as_str()?.split_once(':')?;
                    if session.is_empty()
                        || sequence.is_empty()
                        || !sequence.bytes().all(|b| b.is_ascii_digit())
                    {
                        return None;
                    }
                    Cursor {
                        session: session.to_owned(),
                        sequence: sequence.parse().ok()?,
                    }
                }
            };
            return fields.is_empty().then_some(Self::Event(EventTest {
                fields: event,
                after,
                matched: None,
                gap: None,
                seeding: false,
            }));
        }
        if let Some(Value::Object(mut state)) = fields.remove("state") {
            let Value::String(pointer) = state.remove("pointer")? else {
                return None;
            };
            if !fields.is_empty() || state.len() != 1 || !valid_pointer(&pointer) {
                return None;
            }
            let (op, value) = state.into_iter().next()?;
            return Some(Self::State(pointer, StateTest::parse(&op, value)?));
        }
        None
    }

    fn evaluate(&mut self, ctx: &mut Evaluation<'_>, path: &str) -> Outcome {
        let all = matches!(self, Self::All(_));
        match self {
            Self::All(children) | Self::Any(children) => {
                let key = if all { "all" } else { "any" };
                children
                    .iter_mut()
                    .enumerate()
                    .map(|(index, child)| child.evaluate(ctx, &format!("{path}/{key}/{index}")))
                    .reduce(|left, right| left.combine(right, all))
                    .expect("validated nonempty group")
            }
            Self::Command(id, test) => match ctx.commands.get(id).and_then(Option::as_deref) {
                Some(receipt) => {
                    let outcome = match test {
                        CommandTest::Status(statuses) if statuses.contains(&receipt.status) => {
                            Outcome::Satisfied
                        }
                        CommandTest::Status(_) if receipt.terminal => {
                            Outcome::Impossible("terminal status differs")
                        }
                        CommandTest::Terminal if receipt.terminal => Outcome::Satisfied,
                        CommandTest::Completed(result)
                            if receipt.terminal && receipt.completion_pending == Some(false) =>
                        {
                            match &receipt.completion {
                                Some(completion)
                                    if result.as_ref().is_none_or(|want| {
                                        completion["result"].as_str() == Some(want)
                                    }) =>
                                {
                                    Outcome::Satisfied
                                }
                                _ => Outcome::Impossible("completion result differs"),
                            }
                        }
                        CommandTest::Completed(_)
                            if receipt.terminal && receipt.completion_pending != Some(true) =>
                        {
                            Outcome::Impossible("command owes no completion")
                        }
                        _ => Outcome::Pending,
                    };
                    if matches!(outcome, Outcome::Satisfied) {
                        ctx.matches.push(Matched::Command(
                            path.to_owned(),
                            ctx.commands[id].as_ref().unwrap().clone(),
                        ));
                    }
                    outcome
                }
                None => Outcome::Impossible("command is unknown or expired"),
            },
            Self::Event(test) => {
                if test.after.session != ctx.session {
                    return Outcome::Impossible("event cursor is from a different session");
                }
                if test.matched.is_none()
                    && test.gap.is_none()
                    && !test.seeding
                    && ctx.snapshot.sequence > test.after.sequence
                {
                    test.matched = ctx.event.filter(|event| test.matches(event)).cloned();
                }
                if let Some(matched) = &test.matched {
                    ctx.matches
                        .push(Matched::Event(path.to_owned(), matched.clone()));
                    Outcome::Satisfied
                } else if let Some(after) = test.gap {
                    Outcome::Gap(after)
                } else {
                    Outcome::Pending
                }
            }
            Self::State(pointer, test) => {
                if ctx.state.matches(pointer, test) {
                    Outcome::Satisfied
                } else {
                    Outcome::Pending
                }
            }
        }
    }

    fn has_future_cursor(&self, session: &str, sequence: u64) -> bool {
        match self {
            Self::All(children) | Self::Any(children) => children
                .iter()
                .any(|child| child.has_future_cursor(session, sequence)),
            Self::Event(test) => test.after.session == session && test.after.sequence > sequence,
            _ => false,
        }
    }

    fn commands(&self, commands: &mut Commands) {
        match self {
            Self::All(children) | Self::Any(children) => {
                children.iter().for_each(|node| node.commands(commands))
            }
            Self::Command(id, _) => {
                commands.insert(id.clone(), None);
            }
            _ => {}
        }
    }

    fn events<'a>(&'a mut self, events: &mut Vec<&'a mut EventTest>) {
        match self {
            Self::All(children) | Self::Any(children) => {
                children.iter_mut().for_each(|node| node.events(events))
            }
            Self::Event(test) => events.push(test),
            _ => {}
        }
    }

    fn dependencies(&self, deps: &mut Dependencies) {
        match self {
            Self::All(children) | Self::Any(children) => {
                for child in children {
                    child.dependencies(deps);
                }
            }
            Self::Event(test) => {
                deps.event_kinds.insert(test.kind().to_owned());
            }
            Self::State(pointer, test) => {
                if pointer.is_empty() {
                    // A root predicate without the invariant metadata keys is constant.
                    if matches!(test, StateTest::Eq(v) | StateTest::Ne(v) if root_candidate(v)) {
                        deps.state |= u8::MAX;
                    }
                } else {
                    let field = pointer[1..].split('/').next().unwrap();
                    deps.state |= match field {
                        "session" => 0,
                        "event_cursor" => EVENT_CURSOR,
                        "clock_ms" => CLOCK,
                        "revision" => REVISION,
                        "zone_epoch" => EPOCH,
                        "transactions_blocked_until_relog" | "transactions_blocked_by" => BLOCKED,
                        _ => RAW_STATE,
                    };
                }
            }
            Self::Command(..) => {}
        }
    }
}

// serde_json decodes the escapes, but treats malformed escapes as literal tokens.
fn valid_pointer(pointer: &str) -> bool {
    pointer.len() <= MAX_POINTER_BYTES
        && (pointer.is_empty() || pointer.starts_with('/'))
        && pointer.as_bytes().iter().enumerate().all(|(index, byte)| {
            *byte != b'~' || matches!(pointer.as_bytes().get(index + 1), Some(b'0' | b'1'))
        })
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
                if !(2..=3).contains(&point.len()) || radius < 0.0 {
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
            Self::Eq(want) => state_equal(actual, want),
            Self::Ne(want) => {
                std::mem::discriminant(actual) == std::mem::discriminant(want)
                    && !state_equal(actual, want)
            }
            Self::Lt(want) => compare_numbers(actual, want) == Some(Ordering::Less),
            Self::Le(want) => matches!(
                compare_numbers(actual, want),
                Some(Ordering::Less | Ordering::Equal)
            ),
            Self::Gt(want) => compare_numbers(actual, want) == Some(Ordering::Greater),
            Self::Ge(want) => matches!(
                compare_numbers(actual, want),
                Some(Ordering::Greater | Ordering::Equal)
            ),
            Self::Within { point, radius } => actual.as_array().is_some_and(|coords| {
                if !(point.len()..=3).contains(&coords.len())
                    || !coords.iter().all(Value::is_number)
                {
                    return false;
                }
                let distance = coords
                    .iter()
                    .zip(point)
                    .fold(0.0_f64, |distance, (coord, want)| {
                        distance.hypot(coord.as_f64().unwrap() - want)
                    });
                distance <= *radius
            }),
            Self::Exists(_) => unreachable!(),
        }
    }
}

fn compare_numbers(a: &Value, b: &Value) -> Option<Ordering> {
    fn integer(value: &Value) -> Option<i128> {
        value
            .as_i64()
            .map(i128::from)
            .or_else(|| value.as_u64().map(i128::from))
    }
    fn compare_integer_with_float(integer: i128, float: f64) -> Ordering {
        // JSON integers fit in i64/u64. Saturation at i128's limits still compares
        // correctly, and comparing the integer parts first preserves precision.
        integer
            .cmp(&(float as i128))
            .then_with(|| 0.0_f64.partial_cmp(&float.fract()).unwrap())
    }
    match (integer(a), integer(b)) {
        (Some(a), Some(b)) => Some(a.cmp(&b)),
        (Some(a), None) => Some(compare_integer_with_float(a, b.as_f64()?)),
        (None, Some(b)) => Some(compare_integer_with_float(b, a.as_f64()?).reverse()),
        _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

fn state_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(_), Value::Number(_)) => {
            compare_numbers(left, right) == Some(Ordering::Equal)
        }
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| state_equal(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .all(|(key, left)| right.get(key).is_some_and(|right| state_equal(left, right)))
        }
        _ => left == right,
    }
}

type Commands = HashMap<String, Option<Arc<CommandReceipt>>>;
type IndexedEvent = (u64, Arc<PlayerEvent>);

#[derive(Clone)]
pub(super) struct StateSnapshot {
    raw: Arc<Value>,
    raw_bytes: usize,
    at_ms: u64,
    sequence: u64,
    oldest_cursor: u64,
    revision: u64,
    epoch: u64,
    blocked: Option<(String, String)>,
}

impl StateSnapshot {
    pub(super) fn capture(journal: &Journal, at_ms: u64) -> Self {
        Self {
            raw: journal.state.clone(),
            raw_bytes: journal.state_bytes,
            at_ms,
            sequence: journal.sequence,
            oldest_cursor: journal.sequence - journal.events.len() as u64,
            revision: journal.revision,
            epoch: journal.zone_epoch,
            blocked: journal
                .inventory_uncertainty
                .as_ref()
                .filter(|block| block.claim.inventory_send() == InventorySend::Accepted)
                .map(|block| (block.command.clone(), block.reason.clone())),
        }
    }

    pub(super) fn view(&self, session: &str) -> StateView<'_> {
        StateView {
            raw: &self.raw,
            metadata: json!({
                "clock_ms":self.at_ms,"session":session,"zone_epoch":self.epoch,"revision":self.revision,
                "event_cursor":format!("{session}:{}", self.sequence),
                "transactions_blocked_until_relog":self.blocked.is_some(),
                "transactions_blocked_by":self.blocked.as_ref().map(|(command, reason)| json!({"command":command,"reason":reason}))
            }),
        }
    }
}

pub(super) struct StateView<'a> {
    raw: &'a Value,
    metadata: Value,
}

const METADATA_KEYS: [&str; 7] = [
    "clock_ms",
    "session",
    "zone_epoch",
    "revision",
    "event_cursor",
    "transactions_blocked_until_relog",
    "transactions_blocked_by",
];

fn root_candidate(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|fields| METADATA_KEYS.iter().all(|key| fields.contains_key(*key)))
}

#[cfg(test)]
thread_local! {
    static STATE_MATERIALIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl StateView<'_> {
    pub(super) fn into_value(self) -> Value {
        #[cfg(test)]
        STATE_MATERIALIZATIONS.set(STATE_MATERIALIZATIONS.get() + 1);
        let mut state = self.raw.clone();
        let Value::Object(metadata) = self.metadata else {
            unreachable!()
        };
        state.as_object_mut().unwrap().extend(metadata);
        state
    }

    fn matches(&self, path: &str, test: &StateTest) -> bool {
        if path.is_empty() {
            return match test {
                StateTest::Exists(want) => *want,
                StateTest::Eq(want) if want.is_object() => self.root_equals(want),
                StateTest::Ne(want) if want.is_object() => !self.root_equals(want),
                _ => false,
            };
        }
        let first = path[1..].split('/').next().unwrap();
        let actual = if self.metadata.get(first).is_some() {
            self.metadata.pointer(path)
        } else {
            self.raw.pointer(path)
        };
        test.matches(actual)
    }

    fn root_equals(&self, want: &Value) -> bool {
        if !root_candidate(want) {
            return false;
        }
        let expected = want.as_object().unwrap();
        let raw = self.raw.as_object().unwrap();
        let count = raw.len()
            + METADATA_KEYS
                .iter()
                .filter(|key| !raw.contains_key(**key))
                .count();
        count == expected.len()
            && METADATA_KEYS
                .iter()
                .all(|key| state_equal(&self.metadata[*key], &expected[*key]))
            && expected
                .iter()
                .filter(|(key, _)| self.metadata.get(*key).is_none())
                .all(|(key, want)| raw.get(key).is_some_and(|actual| state_equal(actual, want)))
    }
}

// Watch notifications are hints. Each waiter replays the queue, but only evaluates
// a frame when at least one of its inputs could have changed.
const RAW_STATE: u8 = 1;
const CLOCK: u8 = 2;
const EVENT_CURSOR: u8 = 4;
const REVISION: u8 = 8;
const EPOCH: u8 = 16;
const BLOCKED: u8 = 32;

#[derive(Default)]
struct Dependencies {
    state: u8,
    event_kinds: HashSet<String>,
}

impl Dependencies {
    fn state_changed(&self, before: &StateSnapshot, after: &StateSnapshot) -> bool {
        let state = self.state;
        (state & RAW_STATE != 0 && !Arc::ptr_eq(&before.raw, &after.raw))
            || (state & CLOCK != 0 && before.at_ms != after.at_ms)
            || (state & EVENT_CURSOR != 0 && before.sequence != after.sequence)
            || (state & REVISION != 0 && before.revision != after.revision)
            || (state & EPOCH != 0 && before.epoch != after.epoch)
            || (state & BLOCKED != 0 && before.blocked != after.blocked)
    }

    fn relevant_event(&self, event: &PlayerEvent) -> bool {
        event.event["kind"]
            .as_str()
            .is_some_and(|kind| self.event_kinds.contains(kind))
    }
}

// Upper accounting charges include container/node overhead and allocated string bytes.
// A state's allocation is charged once, even when many event frames refer to it.
pub(super) fn value_charge(value: &Value) -> usize {
    let children = match value {
        Value::Object(fields) => fields
            .iter()
            .map(|(key, value)| key.capacity() + value_charge(value))
            .sum(),
        Value::Array(values) => {
            (values.capacity() - values.len()) * size_of::<Value>()
                + values.iter().map(value_charge).sum::<usize>()
        }
        Value::String(text) => text.capacity(),
        _ => 0,
    };
    128 + children
}

#[derive(Default)]
pub(super) struct History {
    frames: VecDeque<Arc<Frame>>,
    state_references: HashMap<usize, usize>,
    evicted: Vec<String>,
    serial: u64,
    bytes: usize,
    readers: usize,
}

struct Frame {
    serial: u64,
    at: Instant,
    state: StateSnapshot,
    event: Option<Arc<PlayerEvent>>,
    receipt: Option<Arc<CommandReceipt>>,
    evicted: Vec<String>,
    own_bytes: usize,
}

impl History {
    pub(super) fn active(&self) -> bool {
        self.readers != 0
    }

    pub(super) fn evicted(&mut self, id: &str) {
        if self.active() {
            self.evicted.push(id.to_owned());
        }
    }

    fn state_key(state: &StateSnapshot) -> usize {
        Arc::as_ptr(&state.raw) as usize
    }

    fn remove_first(&mut self) {
        let frame = self.frames.pop_front().unwrap();
        self.bytes -= frame.own_bytes;
        let key = Self::state_key(&frame.state);
        let count = self.state_references.get_mut(&key).unwrap();
        *count -= 1;
        if *count == 0 {
            self.state_references.remove(&key);
            self.bytes -= frame.state.raw_bytes;
        }
    }

    pub(super) fn push(
        &mut self,
        state: StateSnapshot,
        event: Option<Arc<PlayerEvent>>,
        receipt: Option<Arc<CommandReceipt>>,
    ) -> u64 {
        self.serial += 1;
        let evicted = std::mem::take(&mut self.evicted);
        let own_bytes =
            512 + event.as_ref().map_or(0, |event| {
                event.cursor.capacity() + value_charge(&event.event)
            }) + receipt.as_ref().map_or(0, |receipt| {
                receipt.id.capacity()
                    + receipt.reason.as_ref().map_or(0, String::capacity)
                    + receipt.detail.as_ref().map_or(0, String::capacity)
                    + receipt.evidence.as_ref().map_or(0, value_charge)
                    + receipt.completion.as_ref().map_or(0, value_charge)
            }) + evicted
                .iter()
                .map(|id| size_of::<String>() + id.capacity())
                .sum::<usize>();
        if own_bytes + state.raw_bytes > HISTORY_BYTES {
            // A single oversized publication is a hole in the stream. Existing frames
            // can still satisfy a predicate earlier than that hole.
            return self.serial;
        }
        let key = Self::state_key(&state);
        while self.frames.len() >= PUBLICATION_HISTORY
            || self.bytes
                + own_bytes
                + if self.state_references.contains_key(&key) {
                    0
                } else {
                    state.raw_bytes
                }
                > HISTORY_BYTES
        {
            self.remove_first();
        }
        let count = self.state_references.entry(key).or_default();
        if *count == 0 {
            self.bytes += state.raw_bytes;
        }
        *count += 1;
        self.bytes += own_bytes;
        self.frames.push_back(Arc::new(Frame {
            serial: self.serial,
            at: Instant::now(),
            state,
            event,
            receipt,
            evicted,
            own_bytes,
        }));
        self.serial
    }

    fn next(&self, after: u64) -> Result<Option<Arc<Frame>>, ()> {
        if after == self.serial {
            return Ok(None);
        }
        let index = self.frames.partition_point(|frame| frame.serial <= after);
        self.frames
            .get(index)
            .filter(|frame| frame.serial == after + 1)
            .cloned()
            .map(Some)
            .ok_or(())
    }
}

struct HistoryReader<'a>(&'a Control);

impl Drop for HistoryReader<'_> {
    fn drop(&mut self) {
        let retired = {
            let mut journal = self.0.journal();
            let history = &mut journal.wait_history;
            history.readers -= 1;
            if history.readers == 0 {
                history.bytes = 0;
                history.state_references.clear();
                history.evicted.clear();
                std::mem::take(&mut history.frames)
            } else {
                VecDeque::new()
            }
        };
        drop(retired);
    }
}

struct Evaluation<'a> {
    session: &'a str,
    snapshot: &'a StateSnapshot,
    commands: &'a Commands,
    event: Option<&'a Arc<PlayerEvent>>,
    state: StateView<'a>,
    matches: Vec<Matched>,
}

enum Matched {
    Command(String, Arc<CommandReceipt>),
    Event(String, Arc<PlayerEvent>),
}

impl Matched {
    fn into_value(self) -> Value {
        match self {
            Self::Command(path, receipt) => json!({"path":path,"command":&*receipt}),
            Self::Event(path, event) => {
                json!({"path":path,"event":event.event,"cursor":event.cursor})
            }
        }
    }
}

enum Outcome {
    Satisfied,
    Pending,
    Impossible(&'static str),
    Gap(u64),
}

impl Outcome {
    fn combine(self, other: Self, all: bool) -> Self {
        fn rank(outcome: &Outcome, all: bool) -> u8 {
            match (all, outcome) {
                (true, Outcome::Impossible(_)) | (false, Outcome::Satisfied) => 3,
                (true, Outcome::Gap(_)) | (false, Outcome::Pending) => 2,
                (true, Outcome::Pending) | (false, Outcome::Gap(_)) => 1,
                _ => 0,
            }
        }
        if rank(&other, all) > rank(&self, all) {
            other
        } else {
            self
        }
    }
}

impl EventTest {
    fn kind(&self) -> &str {
        self.fields["kind"].as_str().unwrap()
    }

    fn matches(&self, event: &PlayerEvent) -> bool {
        self.fields.iter().all(|(key, value)| {
            event
                .event
                .get(key)
                .is_some_and(|actual| state_equal(actual, value))
        })
    }
}

fn invalid_predicate() -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_predicate".into(), None)
}

type WaitReply = Result<Vec<u8>, ApiError>;

struct Job {
    control: Control,
    start: u64,
    body: Bytes,
    reply: oneshot::Sender<WaitReply>,
    permit: tokio::sync::OwnedSemaphorePermit,
}

#[derive(Default)]
pub(super) struct Worker(OnceLock<Result<mpsc::Sender<Job>, ()>>);

impl Worker {
    fn sender(&self) -> Result<&mpsc::Sender<Job>, ApiError> {
        self.0.get_or_init(|| {
            let (sender, mut receiver) = mpsc::channel::<Job>(WAIT_LIMIT);
            std::thread::Builder::new().name("eqoxide-wait".into()).spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_time().build() else {
                    return;
                };
                runtime.block_on(async move {
                    while let Some(Job { control, start, body, mut reply, permit }) = receiver.recv().await {
                        tokio::spawn(async move {
                            let _permit = permit;
                            tokio::select! {
                                biased;
                                _ = reply.closed() => {},
                                result = execute_wait(&control, start, body) => { let _ = reply.send(result); },
                            }
                        });
                    }
                });
            }).map_err(|_| ())?;
            Ok(sender)
        }).as_ref().map_err(|_| wait_limit())
    }
}

fn wait_limit() -> ApiError {
    ApiError(
        StatusCode::TOO_MANY_REQUESTS,
        "wait_limit_reached".into(),
        None,
    )
}

pub(super) async fn post_wait(
    State(control): State<Control>,
    request: Request<Body>,
) -> Result<Response, ApiError> {
    let permit = control
        .shared
        .wait_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| wait_limit())?;
    let start = control.journal().sequence;
    if !json_content_type(request.headers()) {
        return Err(invalid_predicate());
    }
    let body = axum::body::to_bytes(request.into_body(), WAIT_BODY_LIMIT)
        .await
        .map_err(|_| invalid_predicate())?;

    // Simulated-clock unit fixtures drive the same engine on their paused test runtime.
    #[cfg(test)]
    if control
        .shared
        .wait_inline
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        return execute_wait(&control, start, body).await.map(json_response);
    }

    let (reply, received) = oneshot::channel();
    control
        .shared
        .wait_worker
        .sender()?
        .send(Job {
            control: control.clone(),
            start,
            body,
            reply,
            permit,
        })
        .await
        .map_err(|_| wait_limit())?;
    received.await.map_err(|_| wait_limit())?.map(json_response)
}

fn json_response(bytes: Vec<u8>) -> Response {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        bytes,
    )
        .into_response()
}

async fn execute_wait(control: &Control, start: u64, body: Bytes) -> WaitReply {
    if body
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
        != Some(b'{')
    {
        return Err(invalid_predicate());
    }
    let request: WaitRequest = serde_json::from_slice(&body).map_err(|_| invalid_predicate())?;
    drop(body);
    let response = wait_for_predicate(control, start, request).await?;
    Ok(serde_json::to_vec(&response).expect("JSON values always serialize"))
}

async fn wait_for_predicate(
    control: &Control,
    start: u64,
    request: WaitRequest,
) -> Result<Value, ApiError> {
    let mut nodes_remaining = MAX_NODES;
    let mut node = Node::parse(
        request.until,
        1,
        start,
        &control.shared.session,
        &mut nodes_remaining,
    )
    .filter(|_| (1..=30_000).contains(&request.timeout_ms))
    .ok_or_else(invalid_predicate)?;
    let mut deps = Dependencies::default();
    node.dependencies(&mut deps);
    let mut changes = control.shared.wait_changed.subscribe();
    let (mut snapshot, mut serial, mut commands) = initial_snapshot(control, &node, true);
    let deadline = Instant::now() + Duration::from_millis(request.timeout_ms);
    let _reader = HistoryReader(control);
    if node.has_future_cursor(&control.shared.session, snapshot.sequence) {
        return Err(invalid_predicate());
    }

    // If seeding hits the deadline, unresolved historical event leaves stay pending.
    // Other leaves can still make the composite decisive in a pre-deadline frame.
    let _ = tokio::time::timeout_at(deadline, seed_events(control, &mut node, &snapshot)).await;
    let mut matches = match evaluate_result(control, &mut node, &snapshot, &commands, None) {
        Ok(response) => return Ok(response),
        Err(pending) => pending,
    };
    loop {
        let next = control.journal().wait_history.next(serial);
        match next {
            Ok(Some(frame)) if frame.at < deadline => {
                let mut relevant = deps.state_changed(&snapshot, &frame.state);
                let event = frame
                    .event
                    .as_ref()
                    .filter(|event| deps.relevant_event(event));
                relevant |= event.is_some();
                for id in &frame.evicted {
                    if let Some(receipt) = commands.get_mut(id) {
                        relevant |= receipt.take().is_some();
                    }
                }
                if let Some(receipt) = &frame.receipt {
                    if let Some(current) = commands.get_mut(&receipt.id) {
                        *current = Some(receipt.clone());
                        relevant = true;
                    }
                }
                if relevant {
                    match evaluate_result(control, &mut node, &frame.state, &commands, event) {
                        Ok(response) => return Ok(response),
                        Err(pending) => matches = pending,
                    }
                }
                snapshot = frame.state.clone();
                serial = frame.serial;
                // One frame per scheduling turn. The worker has at most 16 active jobs,
                // so a publication triggers no more than 16 bounded predicate walks.
                tokio::task::yield_now().await;
            }
            Ok(Some(_)) => return Ok(timeout_response(control, &snapshot, matches)),
            Err(()) => return Ok(history_gap(control, &snapshot)),
            Ok(None) if Instant::now() >= deadline => {
                return Ok(timeout_response(control, &snapshot, matches))
            }
            Ok(None) => tokio::select! {
                biased;
                _ = sleep_until(deadline) => {},
                _ = changes.changed() => {},
            },
        }
    }
}

fn initial_snapshot(
    control: &Control,
    node: &Node,
    subscribe: bool,
) -> (StateSnapshot, u64, Commands) {
    let mut commands = Commands::new();
    node.commands(&mut commands);
    let mut journal = control.journal();
    if subscribe {
        journal.wait_history.readers += 1;
    }
    for (id, receipt) in &mut commands {
        *receipt = journal.entries.get(id).map(|entry| entry.receipt.clone());
    }
    (
        StateSnapshot::capture(&journal, control.now_ms()),
        journal.wait_history.serial,
        commands,
    )
}

// Copy bounded batches, then index and scan them outside the journal lock. An event leaf
// searches the initial buffer once. Each later frame supplies at most one new event.
async fn seed_events(control: &Control, node: &mut Node, snapshot: &StateSnapshot) {
    let mut tests = Vec::new();
    node.events(&mut tests);
    tests.retain_mut(|test| {
        if test.after.session != control.shared.session {
            return false;
        }
        if test.after.sequence < snapshot.oldest_cursor {
            test.gap = Some(test.after.sequence);
            return false;
        }
        test.seeding = test.after.sequence < snapshot.sequence;
        test.seeding
    });
    let mut indexed: HashMap<String, Vec<IndexedEvent>> = HashMap::new();
    for test in &tests {
        indexed.entry(test.kind().to_owned()).or_default();
    }
    let Some(mut after) = tests.iter().map(|test| test.after.sequence).min() else {
        return;
    };
    let mut lost = Vec::new();
    while after < snapshot.sequence {
        let chunk = {
            let journal = control.journal();
            let oldest = journal.sequence - journal.events.len() as u64;
            if let Some(start) = after.checked_sub(oldest) {
                let start = start as usize;
                let count = EVENT_CHUNK.min((snapshot.sequence - after) as usize);
                Ok(journal
                    .events
                    .range(start..start + count)
                    .cloned()
                    .collect::<Vec<_>>())
            } else {
                Err(oldest.min(snapshot.sequence))
            }
        };
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(resume) => {
                lost.push((after, resume));
                after = resume;
                tokio::task::yield_now().await;
                continue;
            }
        };
        after += chunk.len() as u64;
        for (sequence, event) in chunk {
            if let Some(bucket) = event.event["kind"]
                .as_str()
                .and_then(|kind| indexed.get_mut(kind))
            {
                bucket.push((sequence, event));
            }
        }
        tokio::task::yield_now().await;
    }
    for test in tests {
        // A gap only affects leaves that needed the lost events. A match before the
        // gap still resolves the leaf, and a cursor beyond it can scan the suffix.
        test.gap = lost
            .iter()
            .find(|(_, end)| *end > test.after.sequence)
            .map(|(start, _)| (*start).max(test.after.sequence));
        let events = &indexed[test.kind()];
        let start = events.partition_point(|(seq, _)| *seq <= test.after.sequence);
        let end = test.gap.map_or(events.len(), |gap| {
            events.partition_point(|(seq, _)| *seq <= gap)
        });
        for batch in events[start..end].chunks(EVENT_CHUNK) {
            if let Some(event) = scan_event_batch(control, test, batch) {
                test.matched = Some(event);
                break;
            }
            tokio::task::yield_now().await;
        }
        test.seeding = false;
    }
}

fn scan_event_batch(
    _control: &Control,
    test: &EventTest,
    batch: &[IndexedEvent],
) -> Option<Arc<PlayerEvent>> {
    #[cfg(test)]
    probe(_control);
    batch
        .iter()
        .find_map(|(_, event)| test.matches(event).then(|| event.clone()))
}

#[cfg(test)]
fn probe(control: &Control) {
    let hook = control.shared.wait_probe.lock().unwrap().clone();
    if let Some(hook) = hook {
        hook();
    }
}

fn evaluate_result(
    control: &Control,
    node: &mut Node,
    snapshot: &StateSnapshot,
    commands: &Commands,
    event: Option<&Arc<PlayerEvent>>,
) -> Result<Value, Vec<Matched>> {
    #[cfg(test)]
    control
        .shared
        .wait_evaluations
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut ctx = Evaluation {
        session: &control.shared.session,
        snapshot,
        commands,
        event,
        state: snapshot.view(&control.shared.session),
        matches: Vec::new(),
    };
    let outcome = node.evaluate(&mut ctx, "");
    match outcome {
        Outcome::Satisfied => Ok(response(control, snapshot, "satisfied", None, ctx.matches)),
        Outcome::Pending => Err(ctx.matches),
        Outcome::Impossible(detail) => Ok(response(
            control,
            snapshot,
            "impossible",
            Some(detail),
            ctx.matches,
        )),
        Outcome::Gap(after) => Ok(event_gap(control, snapshot, after, ctx.matches)),
    }
}

fn response(
    control: &Control,
    snapshot: &StateSnapshot,
    result: &str,
    detail: Option<&str>,
    matches: Vec<Matched>,
) -> Value {
    json!({
        "result":result,"at_ms":snapshot.at_ms,"state":snapshot.view(&control.shared.session).into_value(),
        "matches":matches.into_iter().map(Matched::into_value).collect::<Vec<_>>(),
        "cursor":control.cursor(snapshot.sequence),"detail":detail
    })
}

fn timeout_response(control: &Control, snapshot: &StateSnapshot, matches: Vec<Matched>) -> Value {
    response(control, snapshot, "timeout", None, matches)
}

fn event_gap(
    control: &Control,
    snapshot: &StateSnapshot,
    after: u64,
    matches: Vec<Matched>,
) -> Value {
    let mut reply = response(
        control,
        snapshot,
        "gap",
        Some("event cursor fell behind the buffer"),
        matches,
    );
    reply["gap_after"] = json!(control.cursor(after));
    reply
}

fn history_gap(control: &Control, snapshot: &StateSnapshot) -> Value {
    let mut reply = response(
        control,
        snapshot,
        "gap",
        Some("publication history overran the wait"),
        Vec::new(),
    );
    reply["gap_after_revision"] = json!(snapshot.revision);
    reply["gap_after"] = json!(control.cursor(snapshot.sequence));
    reply
}

#[cfg(test)]
#[path = "control_wait_tests.rs"]
mod tests;
