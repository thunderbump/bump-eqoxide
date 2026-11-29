//! A5 predicates read a single publication of state, receipts, and events.
use super::{valid_command_id, ApiError, CommandStatus, Control, Journal};
use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{cmp::Ordering, time::Duration};
use tokio::time::{sleep_until, Instant};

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
    Event(Map<String, Value>, Cursor),
    State(String, StateTest),
}

enum CommandTest {
    Status(Vec<CommandStatus>),
    Terminal,
    Completed(Option<String>),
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
    fn parse(value: Value, depth: usize, start: u64, session: &str) -> Option<Self> {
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
            if !fields.is_empty() || children.len() > 16 {
                return None;
            }
            let children = children
                .into_iter()
                .map(|child| Self::parse(child, depth + 1, start, session))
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
                CommandTest::Status(serde_json::from_value(statuses).ok()?)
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
            return fields.is_empty().then_some(Self::Event(event, after));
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

    fn evaluate(&self, ctx: &mut Snapshot<'_>, path: &str) -> Outcome<'_> {
        match self {
            Self::All(children) | Self::Any(children) => {
                let all = matches!(self, Self::All(_));
                let key = if all { "all" } else { "any" };
                children
                    .iter()
                    .enumerate()
                    .map(|(index, child)| child.evaluate(ctx, &format!("{path}/{key}/{index}")))
                    .reduce(|left, right| left.combine(right, all))
                    .unwrap_or(if all {
                        Outcome::Satisfied
                    } else {
                        Outcome::Impossible("no alternatives")
                    })
            }
            Self::Command(id, test) => match ctx.journal.entries.get(id) {
                Some(entry) => {
                    let receipt = &entry.receipt;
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
                        ctx.matches.push(json!({"path":path,"command":receipt}));
                    }
                    outcome
                }
                None => Outcome::Impossible("command is unknown or expired"),
            },
            Self::Event(fields, after) => {
                if after.session != ctx.session {
                    return Outcome::Impossible("event cursor is from a different session");
                }
                let events = &ctx.journal.events;
                if events
                    .front()
                    .is_some_and(|(first, _)| after.sequence < first.saturating_sub(1))
                {
                    return Outcome::Gap(after);
                }
                let index = events.partition_point(|(seq, _)| *seq <= after.sequence);
                match events.iter().skip(index).find(|(_, entry)| {
                    fields
                        .iter()
                        .all(|(key, value)| entry.event.get(key) == Some(value))
                }) {
                    Some((_, matched)) => {
                        ctx.matches.push(
                            json!({"path":path,"event":matched.event,"cursor":matched.cursor}),
                        );
                        Outcome::Satisfied
                    }
                    None => Outcome::Pending,
                }
            }
            Self::State(pointer, test) => {
                if test.matches(ctx.state.pointer(pointer)) {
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
            Self::Event(_, after) => after.session == session && after.sequence > sequence,
            _ => false,
        }
    }
}

// serde_json decodes the escapes, but treats malformed escapes as literal tokens.
fn valid_pointer(pointer: &str) -> bool {
    (pointer.is_empty() || pointer.starts_with('/'))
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
            "within" => {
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
            Self::Eq(want) => actual == want,
            Self::Ne(want) => {
                std::mem::discriminant(actual) == std::mem::discriminant(want) && actual != want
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

struct Snapshot<'a> {
    session: &'a str,
    journal: &'a Journal,
    state: &'a Value,
    matches: Vec<Value>,
}

enum Outcome<'a> {
    Satisfied,
    Pending,
    Impossible(&'static str),
    Gap(&'a Cursor),
}

impl<'a> Outcome<'a> {
    fn combine(self, other: Self, all: bool) -> Self {
        fn rank(outcome: &Outcome<'_>, all: bool) -> u8 {
            match (all, outcome) {
                (true, Outcome::Impossible(_)) | (false, Outcome::Satisfied) => 3,
                (true, Outcome::Gap(_)) | (false, Outcome::Pending) => 2,
                (true, Outcome::Pending) | (false, Outcome::Gap(_)) => 1,
                _ => 0,
            }
        }
        // Keep the first failed child at equal priority.
        if rank(&other, all) > rank(&self, all) {
            other
        } else {
            self
        }
    }
}

fn invalid_predicate() -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_predicate".into(), None)
}

pub(super) async fn post_wait(
    State(control): State<Control>,
    request: Request<Body>,
) -> Result<Json<Value>, ApiError> {
    use axum::extract::FromRequest;
    let mut events = control.shared.changed.subscribe();
    let mut publications = control.shared.state_published.subscribe();
    let start = control.journal().sequence;
    let Json(request) = Json::<WaitRequest>::from_request(request, &control)
        .await
        .map_err(|_| invalid_predicate())?;
    let node = Node::parse(request.until, 1, start, &control.shared.session)
        .filter(|_| (1..=30_000).contains(&request.timeout_ms))
        .ok_or_else(invalid_predicate)?;
    let deadline = Instant::now() + Duration::from_millis(request.timeout_ms);
    if node.has_future_cursor(&control.shared.session, control.journal().sequence) {
        return Err(invalid_predicate());
    }
    loop {
        if let Some(response) = evaluate_wait(&control, &node, Instant::now() >= deadline) {
            return Ok(Json(response));
        }
        tokio::select! {
            biased;
            _ = sleep_until(deadline) => {},
            _ = events.changed() => {},
            _ = publications.changed() => {},
        }
    }
}

fn evaluate_wait(control: &Control, node: &Node, timed_out: bool) -> Option<Value> {
    let journal = control.journal();
    let at_ms = control.now_ms();
    let state = control.state_locked(&journal, at_ms);
    let mut ctx = Snapshot {
        session: &control.shared.session,
        journal: &journal,
        state: &state,
        matches: Vec::new(),
    };
    let (result, detail, gap) = match node.evaluate(&mut ctx, "") {
        Outcome::Satisfied => ("satisfied", None, None),
        Outcome::Pending if timed_out => ("timeout", None, None),
        Outcome::Pending => return None,
        Outcome::Impossible(detail) => ("impossible", Some(detail), None),
        Outcome::Gap(after) => (
            "gap",
            Some("event cursor fell behind the buffer"),
            Some(after),
        ),
    };
    let mut response = json!({
        "result":result,"at_ms":at_ms,"state":state,"matches":ctx.matches,
        "cursor":control.cursor(journal.sequence),"detail":detail
    });
    if let Some(after) = gap {
        response["gap_after"] = json!(control.cursor(after.sequence));
    }
    Some(response)
}

#[cfg(test)]
#[path = "control_wait_tests.rs"]
mod tests;
