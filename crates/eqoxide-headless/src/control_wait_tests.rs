use super::*;
use crate::control::CommandStatus;
use axum::{body::Body, http::Method};
use std::sync::atomic::{AtomicBool, Ordering as Atomic};
use tower::ServiceExt;

fn fresh(events: usize) -> Control {
    control(events)
}

fn control(events: usize) -> Control {
    let control = Control::new("session".into(), "token".into(), 64, events).unwrap();
    control
        .publish_state(1, json!({"phase":"ready","self":{"sitting":false,"position":[3,4,0]}}))
        .unwrap();
    control.set_ready(true);
    control
}

fn request(body: impl Into<Body>) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/v2/player/wait")
        .header("content-type", "application/json")
        .header("authorization", "Bearer token")
        .body(body.into())
        .unwrap()
}

async fn send(control: &Control, body: impl Into<Body>) -> (StatusCode, Value) {
    let response = control.router().oneshot(request(body)).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 22).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn wait(control: &Control, until: Value, timeout_ms: u64) -> (StatusCode, Value) {
    send(control, json!({"timeout_ms":timeout_ms,"until":until}).to_string()).await
}

fn admit(control: &Control, id: &str) {
    control
        .admit(id.into(), json!({"session":"session","zone_epoch":1,"operation":{"kind":"stop"}}))
        .unwrap();
}

/// Waits until `count` waits are registered with the worker.
async fn registered(control: &Control, count: usize) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while WAIT_LIMIT - control.shared.wait.permits.available_permits() < count {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();
    // Let the worker accept the job before the test publishes.
    tokio::time::sleep(Duration::from_millis(20)).await;
}

fn parse(until: Value) -> Option<Node> {
    Node::parse(until, 1, 0, "session", &mut { MAX_NODES })
}

/// A predicate of exactly `MAX_NODES` nodes at `MAX_DEPTH` with the most leaves any valid
/// predicate can have, 28: a root `all` of three full groups and four direct leaves.
fn maximal(leaf: impl Fn(usize) -> Value) -> Value {
    let mut children: Vec<Value> =
        (0..3).map(|g| json!({"all":(0..MAX_CHILDREN).map(|i| leaf(g * MAX_CHILDREN + i)).collect::<Vec<_>>()})).collect();
    children.extend((24..28).map(&leaf));
    json!({"all":children})
}

#[test]
fn limits_are_enforced_at_parse() {
    let leaf = json!({"state":{"pointer":"/phase","eq":"x"}});
    assert!(parse(leaf.clone()).is_some());
    // Depth 3 is allowed, 4 is not.
    assert!(parse(json!({"all":[{"all":[leaf.clone()]}]})).is_some());
    assert!(parse(json!({"all":[{"all":[{"all":[leaf.clone()]}]}]})).is_none());
    // Children per group.
    assert!(parse(json!({"any":vec![leaf.clone(); MAX_CHILDREN]})).is_some());
    assert!(parse(json!({"any":vec![leaf.clone(); MAX_CHILDREN + 1]})).is_none());
    // Node count: the maximal tree fits, one more node does not.
    let tree = maximal(|_| leaf.clone());
    let mut count = MAX_NODES;
    assert!(Node::parse(tree.clone(), 1, 0, "session", &mut count).is_some());
    assert_eq!(count, 0);
    let mut too_many = MAX_NODES - 1;
    assert!(Node::parse(tree, 1, 0, "session", &mut too_many).is_none());
    // Pointer length and the root pointer.
    let long = format!("/{}", "a".repeat(MAX_POINTER_BYTES - 1));
    assert!(parse(json!({"state":{"pointer":long,"exists":false}})).is_some());
    let longer = format!("/{}", "a".repeat(MAX_POINTER_BYTES));
    assert!(parse(json!({"state":{"pointer":longer,"exists":false}})).is_none());
    // The limit is in bytes: 64 two-byte characters are 129 bytes with the slash.
    let wide = format!("/{}", "é".repeat(64));
    assert!(wide.chars().count() <= MAX_POINTER_BYTES && wide.len() > MAX_POINTER_BYTES);
    assert!(parse(json!({"state":{"pointer":wide,"exists":false}})).is_none());
    assert!(parse(json!({"state":{"pointer":"","eq":{}}})).is_none());
    // Empty groups and statuses, positional within.
    assert!(parse(json!({"all":[]})).is_none());
    assert!(parse(json!({"any":[]})).is_none());
    assert!(parse(json!({"command":"a","status":[]})).is_none());
    assert!(parse(json!({"state":{"pointer":"/p","within":[[0,0],1]}})).is_none());
    // A cursor from this session's future is invalid.
    assert!(Node::parse(json!({"event":{"kind":"x"},"after":"session:5"}), 1, 4, "session", &mut { MAX_NODES }).is_none());
}

#[tokio::test]
async fn http_limits_and_errors() {
    let control = control(64);
    // Envelope must be an object, the timeout in range.
    assert_eq!(send(&control, "[100,{}]").await.0, StatusCode::BAD_REQUEST);
    let leaf = json!({"state":{"pointer":"/phase","eq":"ready"}});
    assert_eq!(wait(&control, leaf.clone(), 0).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(wait(&control, leaf.clone(), MAX_TIMEOUT_MS + 1).await.0, StatusCode::BAD_REQUEST);
    let (status, body) = wait(&control, leaf.clone(), MAX_TIMEOUT_MS).await;
    assert_eq!((status, body["result"].clone()), (StatusCode::OK, json!("satisfied")));
    // The body limit.
    let padding = "x".repeat(WAIT_BODY_LIMIT);
    let big = format!(r#"{{"timeout_ms":10,"until":{{"state":{{"pointer":"/p","eq":"{padding}"}}}}}}"#);
    let (status, body) = send(&control, big).await;
    assert_eq!((status, body["error"].clone()), (StatusCode::BAD_REQUEST, json!("invalid_predicate")));
    // A body that stalls past the read deadline.
    use futures_util::StreamExt;
    let stalled = Body::from_stream(
        futures_util::stream::once(async { Ok::<_, std::io::Error>(Bytes::from_static(b"{\"timeout_ms\":")) })
            .chain(futures_util::stream::pending()),
    );
    let started = std::time::Instant::now();
    let (status, body) = send(&control, stalled).await;
    assert_eq!((status, body["error"].clone()), (StatusCode::BAD_REQUEST, json!("invalid_predicate")));
    assert!(started.elapsed() >= WAIT_BODY_READ && started.elapsed() < WAIT_BODY_READ * 3);
}

#[tokio::test]
async fn the_seventeenth_wait_is_refused() {
    let control = control(64);
    let pending = json!({"state":{"pointer":"/phase","eq":"never"}});
    let mut waits = tokio::task::JoinSet::new();
    for _ in 0..WAIT_LIMIT {
        let (control, pending) = (control.clone(), pending.clone());
        waits.spawn(async move { wait(&control, pending, 3_000).await });
    }
    registered(&control, WAIT_LIMIT).await;
    let (status, body) = wait(&control, pending.clone(), 100).await;
    assert_eq!((status, body["error"].clone()), (StatusCode::TOO_MANY_REQUESTS, json!("wait_limit_reached")));
    waits.shutdown().await;
    // Cancelled waits release their permits.
    tokio::time::timeout(Duration::from_secs(2), async {
        while control.shared.wait.permits.available_permits() < WAIT_LIMIT {
            control.publish_state(1, json!({"phase":"ready"})).unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_unknown_command_waits_and_its_timeout_names_it() {
    let control = control(64);
    let (_, body) = wait(&control, json!({"command":"later","terminal":true}), 50).await;
    assert_eq!(body["result"], "timeout");
    assert_eq!(body["unknown_commands"], json!(["later"]));
    assert_eq!(body["notes"], json!(["no command with id later was submitted before the deadline"]));
    // Submitted after the wait starts: the wait sees it.
    let task = {
        let control = control.clone();
        tokio::spawn(async move { wait(&control, json!({"command":"later","status":["accepted"]}), 2_000).await })
    };
    registered(&control, 1).await;
    admit(&control, "later");
    let (_, body) = task.await.unwrap();
    assert_eq!(body["result"], "satisfied", "{body}");
    assert_eq!(body["matches"][0]["command"]["id"], "later");
}

#[tokio::test]
async fn a_terminal_command_with_another_status_is_impossible() {
    let control = control(64);
    admit(&control, "atk");
    control.publish_outcome("atk", CommandStatus::Unknown, Some("no_server_evidence_within_window".into()), None).unwrap();
    let (_, body) = wait(&control, json!({"command":"atk","status":["confirmed"]}), 5_000).await;
    assert_eq!(body["result"], "impossible");
    let (_, body) = wait(&control, json!({"command":"atk","terminal":true}), 5_000).await;
    assert_eq!(body["result"], "satisfied");
    // A terminal receipt that owes no completion can never be `completed`.
    let (_, body) = wait(&control, json!({"command":"atk","completed":true}), 5_000).await;
    assert_eq!(body["result"], "impossible");
}

#[tokio::test]
async fn a_non_terminal_status_is_level_triggered_and_says_so() {
    let control = control(64);
    // Still `accepted`: a wait for `sent` times out with the status note.
    admit(&control, "pending");
    let (_, body) = wait(&control, json!({"command":"pending","status":["sent"]}), 50).await;
    assert_eq!(body["result"], "timeout");
    assert_eq!(body["notes"][0], STATUS_NOTE);
    // accepted -> refused: a wait for `sent` is impossible at once, not a timeout.
    admit(&control, "refused");
    let task = {
        let control = control.clone();
        tokio::spawn(async move { wait(&control, json!({"command":"refused","status":["sent"]}), 5_000).await })
    };
    registered(&control, 1).await;
    let settled = std::time::Instant::now();
    control.publish_outcome("refused", CommandStatus::Refused, Some("not_ready".into()), None).unwrap();
    assert_eq!(task.await.unwrap().1["result"], "impossible");
    assert!(settled.elapsed() < Duration::from_millis(500));
    // A terminal-only status list carries no status note.
    let (_, body) = wait(&control, json!({"command":"pending","status":["confirmed"]}), 50).await;
    assert_eq!(body["result"], "timeout");
    assert!(body.get("notes").is_none(), "{body}");
}

#[tokio::test]
async fn completion_results_satisfy_or_are_impossible() {
    let control = control(64);
    admit(&control, "walk");
    control.publish_outcome_owing("walk", CommandStatus::AppliedLocal, Some(json!({"kind":"controller_goal"}))).unwrap();
    let task = {
        let control = control.clone();
        tokio::spawn(async move { wait(&control, json!({"command":"walk","completed":true,"result":"arrived"}), 2_000).await })
    };
    registered(&control, 1).await;
    control.complete("walk", json!({"result":"arrived","at_ms":1})).unwrap();
    assert_eq!(task.await.unwrap().1["result"], "satisfied");
    admit(&control, "walk2");
    control.publish_outcome_owing("walk2", CommandStatus::AppliedLocal, Some(json!({"kind":"controller_goal"}))).unwrap();
    control.complete("walk2", json!({"result":"blocked","at_ms":1})).unwrap();
    let (_, body) = wait(&control, json!({"command":"walk2","completed":true,"result":"arrived"}), 2_000).await;
    assert_eq!(body["result"], "impossible");
}

#[tokio::test]
async fn an_event_leaf_starts_at_registration_or_after() {
    let control = control(64);
    let before = control.publish_event(json!({"kind":"hit","n":1}));
    // Without `after`, an event published before the wait does not count.
    let (_, body) = wait(&control, json!({"event":{"kind":"hit"}}), 50).await;
    assert_eq!(body["result"], "timeout");
    // With `after` older than it, it does; the match carries its own cursor.
    let (_, body) = wait(&control, json!({"event":{"kind":"hit"},"after":"session:0"}), 1_000).await;
    assert_eq!((body["result"].clone(), body["matches"][0]["cursor"].clone()), (json!("satisfied"), json!(before)));
    // Numbers compare by value.
    control.publish_event(json!({"kind":"dmg","amount":90.0}));
    let (_, body) = wait(&control, json!({"event":{"kind":"dmg","amount":90},"after":"session:0"}), 1_000).await;
    assert_eq!(body["result"], "satisfied");
    // Another session's cursor can never match.
    let (_, body) = wait(&control, json!({"event":{"kind":"hit"},"after":"other:0"}), 1_000).await;
    assert_eq!(body["result"], "impossible");
}

#[tokio::test]
async fn evicted_events_are_a_gap_naming_the_cursor() {
    let control = control(4);
    for n in 0..10 {
        control.publish_event(json!({"kind":"hit","n":n}));
    }
    let (_, body) = wait(&control, json!({"event":{"kind":"miss"},"after":"session:1"}), 1_000).await;
    assert_eq!(body["result"], "gap");
    assert_eq!(body["gap_after"], "session:1");
}

#[tokio::test]
async fn state_leaves_are_level_triggered_and_say_so_on_timeout() {
    let control = control(64);
    let (_, body) = wait(&control, json!({"state":{"pointer":"/self/sitting","eq":false}}), 1_000).await;
    assert_eq!(body["result"], "satisfied");
    assert_eq!(body["state"]["session"], "session");
    let (_, body) = wait(&control, json!({"state":{"pointer":"/self/sitting","eq":true}}), 50).await;
    assert_eq!(body["result"], "timeout");
    assert_eq!(body["notes"][0], STATE_NOTE);
    // Metadata pointers resolve.
    let (_, body) = wait(&control, json!({"all":[
        {"state":{"pointer":"/zone_epoch","eq":1}},
        {"state":{"pointer":"/session","eq":"session"}},
        {"state":{"pointer":"/self/position","within":{"point":[0,0],"radius":5}}}
    ]}), 1_000).await;
    assert_eq!(body["result"], "satisfied", "{body}");
    // A later publication wakes the wait.
    let task = {
        let control = control.clone();
        tokio::spawn(async move { wait(&control, json!({"state":{"pointer":"/self/sitting","eq":true}}), 2_000).await })
    };
    registered(&control, 1).await;
    let published = std::time::Instant::now();
    control.publish_state(1, json!({"phase":"ready","self":{"sitting":true}})).unwrap();
    assert_eq!(task.await.unwrap().1["result"], "satisfied");
    // Woken by the publication itself, not by its deadline.
    assert!(published.elapsed() < Duration::from_millis(500));
}

/// A snapshot taken at `taken_ns` holding `(sequence, at_ns)` events.
fn snapshot(events: Vec<(u64, u64)>, more: bool, taken_ns: u64) -> Snapshot {
    Snapshot {
        session: "session".into(),
        event_cursor: "session:0".into(),
        state: Arc::new(json!({})),
        state_at_ns: 0,
        taken_ns,
        zone_epoch: 1,
        revision: 1,
        sequence: events.last().map_or(0, |(s, _)| *s),
        blocked: Value::Null,
        clock_ms: 0,
        commands: HashMap::new(),
        events: events
            .into_iter()
            .map(|(sequence, at_ns)| {
                let event = PlayerEvent { cursor: format!("session:{sequence}"), at_ms: at_ns / 1_000_000, event: json!({"kind":"hit"}) };
                (sequence, at_ns, Arc::new(event))
            })
            .collect(),
        oldest: Some(1),
        more,
    }
}

#[test]
fn all_and_any_combine_per_the_table() {
    use Outcome::{Gap as G, Impossible as I, Pending as P, Satisfied as S};
    let all = |c: &[Outcome]| Outcome::combine(c.iter().copied(), true, false);
    let any = |c: &[Outcome]| Outcome::combine(c.iter().copied(), false, false);
    for (children, want_all, want_any) in [
        (&[S, S][..], S, S),
        (&[S, P], P, S),
        (&[S, I], I, S),
        (&[I, I], I, I),
        (&[P, I], I, P),
        (&[G, P], G, P),
        (&[G, I], I, G),
        (&[G, S], G, S),
        (&[G, G], G, G),
        (&[P, P], P, P),
    ] {
        assert!(all(children) == want_all && any(children) == want_any);
    }
    // On an expired wait's final evaluation a pending child is final: `any` reports its gap.
    let last_any = |c: &[Outcome]| Outcome::combine(c.iter().copied(), false, true);
    assert!(last_any(&[G, P]) == G && last_any(&[P, P]) == P && last_any(&[S, G]) == S);
    assert!(Outcome::combine([G, P].into_iter(), true, true) == G);
}

/// A waiter as `accept` builds it, holding a real permit, for driving `finish` directly.
fn waiter(control: &Control, until: Value, registered_ns: u64, deadline_ns: u64) -> (Waiter, oneshot::Receiver<Reply>) {
    let start = control.shared.journal.lock().unwrap().sequence;
    let node = Node::parse(until, 1, start, "session", &mut { MAX_NODES }).unwrap();
    let _ = registered_ns;
    let (reply, receive) = oneshot::channel();
    let waiter = Waiter {
        has_state: node.has_state(),
        has_level_status: node.has_level_status(),
        node,
        deadline: Instant::now() + Duration::from_nanos(deadline_ns.saturating_sub(control.now_ns())),
        deadline_ns,
        seen: None,
        reply: Some(reply),
        permit: Some(control.shared.wait.permits.clone().try_acquire_owned().unwrap()),
        seen_sequence: control.shared.journal.lock().unwrap().sequence,
    };
    (waiter, receive)
}

fn reply(receive: &mut oneshot::Receiver<Reply>) -> Value {
    serde_json::from_slice(&receive.try_recv().unwrap().ok().unwrap().0).unwrap()
}

fn seen(snap: &Snapshot) -> Seen {
    Seen { state: snap.state.clone(), zone_epoch: snap.zone_epoch, revision: snap.revision }
}

fn take(control: &Control, ids: &[&str], floor: Option<u64>) -> Snapshot {
    let ids: Vec<_> = ids.iter().map(|id| (id.to_string(), super::super::digest(id.as_bytes()))).collect();
    gather(&control.shared, &ids, floor)
}

#[test]
fn an_event_after_the_deadline_never_satisfies_to_the_nanosecond() {
    // Published 0.8 ms after a 10.1 ms deadline: both fall in the same millisecond.
    let mut node = parse(json!({"event":{"kind":"hit"},"after":"session:0"})).unwrap();
    let snap = snapshot(vec![(1, 10_900_000)], false, 20_000_000);
    let view = View { snapshot: &snap, state: Some(&seen(&snap)), deadline_ns: 10_100_000, last: false };
    assert!(node.evaluate(&view, "/until", &mut Vec::new()) == Outcome::Pending);
    let mut node = parse(json!({"event":{"kind":"hit"},"after":"session:0"})).unwrap();
    let view = View { snapshot: &snap, state: Some(&seen(&snap)), deadline_ns: 10_900_000, last: false };
    assert!(node.evaluate(&view, "/until", &mut Vec::new()) == Outcome::Satisfied);
}

#[test]
fn a_state_published_at_the_deadline_nanosecond_counts() {
    // The tie rule: published at exactly the deadline is before it.
    let control = control(64);
    let now = control.now_ns();
    let (mut tie, mut tie_reply) = waiter(&control, json!({"state":{"pointer":"/phase","eq":"tie"}}), now, now + 1_000_000);
    let mut snap = snapshot(vec![], false, now + 2_000_000);
    snap.state = Arc::new(json!({"phase":"tie"}));
    snap.state_at_ns = now + 1_000_000;
    assert!(finish(&control.shared, &mut tie, &snap));
    assert_eq!(reply(&mut tie_reply)["result"], "satisfied");
    let (mut after, mut after_reply) = waiter(&control, json!({"state":{"pointer":"/phase","eq":"tie"}}), now, now + 1_000_000);
    snap.state_at_ns = now + 1_000_001;
    assert!(finish(&control.shared, &mut after, &snap));
    assert_eq!(reply(&mut after_reply)["result"], "timeout");
}

#[test]
fn a_command_changed_after_the_deadline_does_not_count() {
    let mut snap = snapshot(vec![], false, 0);
    snap.commands.insert("c".into(), Summary {
        status: CommandStatus::AppliedLocal,
        status_ns: 500,
        completion_pending: false,
        completion: None,
        admitted_ns: 0,
    });
    let mut node = parse(json!({"command":"c","terminal":true})).unwrap();
    let view = View { snapshot: &snap, state: Some(&seen(&snap)), deadline_ns: 499, last: false };
    assert!(node.evaluate(&view, "/until", &mut Vec::new()) == Outcome::Pending);
    let view = View { snapshot: &snap, state: Some(&seen(&snap)), deadline_ns: 500, last: false };
    assert!(node.evaluate(&view, "/until", &mut Vec::new()) == Outcome::Satisfied);
}

#[test]
fn a_completion_written_after_the_deadline_does_not_count() {
    let mut snap = snapshot(vec![], false, 0);
    snap.commands.insert("walk".into(), Summary {
        status: CommandStatus::AppliedLocal,
        status_ns: 100,
        completion_pending: false,
        completion: Some((Some("arrived".into()), 500)),
        admitted_ns: 0,
    });
    let mut node = parse(json!({"command":"walk","completed":true})).unwrap();
    let view = View { snapshot: &snap, state: Some(&seen(&snap)), deadline_ns: 499, last: false };
    assert!(node.evaluate(&view, "/until", &mut Vec::new()) == Outcome::Pending);
    let view = View { snapshot: &snap, state: Some(&seen(&snap)), deadline_ns: 500, last: false };
    assert!(node.evaluate(&view, "/until", &mut Vec::new()) == Outcome::Satisfied);
}

#[test]
fn a_snapshot_from_before_the_deadline_never_times_out() {
    // A take from before the deadline cannot show that nothing arrived before it.
    let control = control(64);
    admit(&control, "c");
    let now = control.now_ns();
    let (mut event, mut event_reply) = waiter(&control, json!({"event":{"kind":"target"}}), now, now + 1_000_000);
    let (mut command, mut command_reply) = waiter(&control, json!({"command":"c","terminal":true}), now, now + 1_000_000);
    let old = take(&control, &["c"], Some(0));
    control.publish_event(json!({"kind":"target"}));
    control.publish_outcome("c", CommandStatus::Confirmed, None, Some(json!({"kind":"fixture"}))).unwrap();
    std::thread::sleep(Duration::from_millis(5));
    assert!(!finish(&control.shared, &mut event, &old));
    assert!(!finish(&control.shared, &mut command, &old));
    let fresh = take(&control, &["c"], Some(0));
    assert!(finish(&control.shared, &mut event, &fresh));
    assert!(finish(&control.shared, &mut command, &fresh));
    assert_eq!(reply(&mut event_reply)["result"], "satisfied");
    assert_eq!(reply(&mut command_reply)["result"], "satisfied");
}

#[test]
fn a_receipt_made_terminal_after_the_deadline_and_evicted_does_not_count() {
    let control = Control::new("session".into(), "token".into(), 1, 64).unwrap();
    control.publish_state(1, json!({"phase":"ready"})).unwrap();
    control.set_ready(true);
    admit(&control, "c");
    let now = control.now_ns();
    let (mut late, mut late_reply) = waiter(&control, json!({"command":"c","terminal":true}), now, now + 1);
    std::thread::sleep(Duration::from_millis(2));
    control.publish_outcome("c", CommandStatus::Confirmed, None, Some(json!({"kind":"fixture"}))).unwrap();
    admit(&control, "newer");
    control.publish_outcome("newer", CommandStatus::Confirmed, None, Some(json!({"kind":"fixture"}))).unwrap();
    assert!(control.command("c").is_none(), "c must be evicted");
    assert!(finish(&control.shared, &mut late, &take(&control, &["c"], None)));
    assert_eq!(reply(&mut late_reply)["result"], "timeout");
    // Asked after the fact, the tombstone satisfies and renders as an expired receipt.
    let now = control.now_ns();
    let (mut after, mut after_reply) = waiter(&control, json!({"command":"c","status":["confirmed"]}), now, now + 1_000_000_000);
    assert!(finish(&control.shared, &mut after, &take(&control, &["c"], None)));
    let body = reply(&mut after_reply);
    assert_eq!(body["result"], "satisfied");
    assert_eq!(body["matches"][0]["command"], json!({"id":"c","status":"confirmed","reason":null,"expired":true}));
}

#[test]
fn a_completion_survives_its_receipts_eviction() {
    let control = Control::new("session".into(), "token".into(), 1, 64).unwrap();
    control.publish_state(1, json!({"phase":"ready"})).unwrap();
    control.set_ready(true);
    admit(&control, "c");
    control.publish_outcome_owing("c", CommandStatus::AppliedLocal, Some(json!({"kind":"fixture"}))).unwrap();
    let now = control.now_ns();
    let (mut waiting, mut waiting_reply) = waiter(&control, json!({"command":"c","completed":true,"result":"arrived"}), now, now + 1_000_000_000);
    assert!(!finish(&control.shared, &mut waiting, &take(&control, &["c"], None)));
    control.complete("c", json!({"result":"arrived"})).unwrap();
    admit(&control, "newer");
    control.publish_outcome("newer", CommandStatus::Confirmed, None, Some(json!({"kind":"fixture"}))).unwrap();
    assert!(control.command("c").is_none(), "c must be evicted");
    assert!(finish(&control.shared, &mut waiting, &take(&control, &["c"], None)));
    assert_eq!(reply(&mut waiting_reply)["result"], "satisfied");
    // A different result on the tombstone is still impossible.
    let now = control.now_ns();
    let (mut other, mut other_reply) = waiter(&control, json!({"command":"c","completed":true,"result":"blocked"}), now, now + 1_000_000_000);
    assert!(finish(&control.shared, &mut other, &take(&control, &["c"], None)));
    assert_eq!(reply(&mut other_reply)["result"], "impossible");
}

#[test]
fn a_state_published_after_the_deadline_never_satisfies() {
    let control = control(64);
    let now = control.now_ns();
    let (mut late, mut late_reply) = waiter(&control, json!({"state":{"pointer":"/phase","eq":"late"}}), now, now + 1);
    std::thread::sleep(Duration::from_millis(2));
    control.publish_state(1, json!({"phase":"late"})).unwrap();
    // The worker never saw a state from before the deadline: the leaf stays undecided.
    assert!(finish(&control.shared, &mut late, &take(&control, &[], None)));
    let body = reply(&mut late_reply);
    assert_eq!(body["result"], "timeout");
    assert_eq!(body["notes"][0], STATE_NOTE);
    // `exists: false` is not satisfied by an unknown state either.
    let now = control.now_ns();
    let (mut absent, mut absent_reply) = waiter(&control, json!({"state":{"pointer":"/nothing","exists":false}}), now, now + 1);
    std::thread::sleep(Duration::from_millis(2));
    control.publish_state(1, json!({"phase":"later"})).unwrap();
    assert!(finish(&control.shared, &mut absent, &take(&control, &[], None)));
    assert_eq!(reply(&mut absent_reply)["result"], "timeout");
}

#[test]
fn unread_evicted_events_are_a_gap() {
    // Evicted before the wait read them, with the deadline still ahead: a real gap.
    let control = fresh(1);
    let start = control.shared.journal.lock().unwrap().sequence;
    let now = control.now_ns();
    let (mut early, mut early_reply) = waiter(&control, json!({"event":{"kind":"target"}}), now, now + 60_000_000_000);
    control.publish_event(json!({"kind":"unrelated"}));
    control.publish_event(json!({"kind":"unrelated"}));
    assert!(finish(&control.shared, &mut early, &take(&control, &[], Some(start))));
    let body = reply(&mut early_reply);
    assert_eq!((body["result"].clone(), body["gap_after"].clone()), (json!("gap"), json!(format!("session:{start}"))));
    // Past the deadline and caught up: a timeout.
    let control = fresh(1);
    let start = control.shared.journal.lock().unwrap().sequence;
    let now = control.now_ns();
    let (mut read, mut read_reply) = waiter(&control, json!({"event":{"kind":"target"}}), now, now + 1_000_000);
    std::thread::sleep(Duration::from_millis(2));
    assert!(finish(&control.shared, &mut read, &take(&control, &[], Some(start))));
    assert_eq!(reply(&mut read_reply)["result"], "timeout");
    // Evicted unread, some possibly before the deadline: the wait cannot date them, so `gap`.
    let control = fresh(1);
    let start = control.shared.journal.lock().unwrap().sequence;
    let now = control.now_ns();
    let (mut undated, mut undated_reply) = waiter(&control, json!({"event":{"kind":"target"}}), now, now + 1_000_000);
    std::thread::sleep(Duration::from_millis(2));
    control.publish_event(json!({"kind":"unrelated"}));
    control.publish_event(json!({"kind":"unrelated"}));
    assert!(finish(&control.shared, &mut undated, &take(&control, &[], Some(start))));
    assert_eq!(reply(&mut undated_reply)["result"], "gap");
}

#[test]
fn a_command_admitted_after_the_deadline_is_named_unknown() {
    let control = control(64);
    let now = control.now_ns();
    let (mut late, mut late_reply) = waiter(&control, json!({"command":"late","terminal":true}), now, now + 1);
    std::thread::sleep(Duration::from_millis(2));
    admit(&control, "late");
    control.publish_outcome("late", CommandStatus::Confirmed, None, Some(json!({"kind":"fixture"}))).unwrap();
    assert!(finish(&control.shared, &mut late, &take(&control, &["late"], None)));
    let body = reply(&mut late_reply);
    assert_eq!((body["result"].clone(), body["unknown_commands"].clone()), (json!("timeout"), json!(["late"])));
}

#[test]
fn a_timeouts_cursors_stop_at_the_deadline() {
    let control = control(64);
    let now = control.now_ns();
    let (mut quiet, mut quiet_reply) = waiter(&control, json!({"state":{"pointer":"/phase","eq":"never"}}), now, now + 2_000_000);
    let before = control.publish_event(json!({"kind":"before"}));
    std::thread::sleep(Duration::from_millis(4));
    control.publish_event(json!({"kind":"after"}));
    control.publish_event(json!({"kind":"after"}));
    assert!(finish(&control.shared, &mut quiet, &take(&control, &[], None)));
    let body = reply(&mut quiet_reply);
    assert_eq!(body["result"], "timeout");
    assert_eq!((body["cursor"].clone(), body["state"]["event_cursor"].clone()), (json!(before), json!(before)));
}

#[test]
fn metadata_changed_after_the_deadline_does_not_count() {
    for (until, change) in [
        (json!({"state":{"pointer":"/zone_epoch","eq":2}}), "fence"),
        (json!({"state":{"pointer":"/revision","gt":1}}), "publish"),
    ] {
        let control = control(64);
        let now = control.now_ns();
        let (mut late, mut late_reply) = waiter(&control, until, now, now + 2_000_000);
        // Seen once before the deadline, then changed after it.
        assert!(!finish(&control.shared, &mut late, &take(&control, &[], None)));
        std::thread::sleep(Duration::from_millis(4));
        match change {
            "fence" => control.fence_zone(2).unwrap(),
            _ => control.publish_state(1, json!({"phase":"later"})).unwrap(),
        }
        assert!(finish(&control.shared, &mut late, &take(&control, &[], None)));
        let body = reply(&mut late_reply);
        assert_eq!(body["result"], "timeout", "{change}: {body}");
        // The reply's state and its metadata are from the same moment.
        assert_eq!((body["state"]["phase"].clone(), body["state"]["revision"].clone(), body["state"]["zone_epoch"].clone()), (json!("ready"), json!(1), json!(1)));
    }
}

#[test]
fn read_time_keys_are_not_predicate_targets() {
    for pointer in ["/clock_ms", "/event_cursor", "/transactions_blocked_until_relog", "/transactions_blocked_by/reason"] {
        assert!(parse(json!({"state":{"pointer":pointer,"exists":true}})).is_none(), "{pointer}");
    }
    for pointer in ["/session", "/zone_epoch", "/revision", "/clockwork"] {
        assert!(parse(json!({"state":{"pointer":pointer,"exists":true}})).is_some(), "{pointer}");
    }
}

#[tokio::test]
async fn an_expired_any_with_an_evicted_event_is_a_gap() {
    let control = control(4);
    let cursor = control.state()["event_cursor"].as_str().unwrap().to_owned();
    control.publish_event(json!({"kind":"target"}));
    for _ in 0..8 {
        control.publish_event(json!({"kind":"unrelated"}));
    }
    let until = json!({"any":[{"event":{"kind":"target"},"after":cursor},{"command":"never","terminal":true}]});
    let (_, body) = wait(&control, until, 50).await;
    assert_eq!((body["result"].clone(), body["gap_after"].clone()), (json!("gap"), json!(cursor)));
}

#[test]
fn a_timeout_cursor_never_passes_an_evicted_event() {
    // Ring of one: what came after the deadline is evicted before the reply is built.
    let control = fresh(1);
    let start = control.shared.journal.lock().unwrap().sequence;
    let now = control.now_ns();
    let (mut quiet, mut quiet_reply) = waiter(&control, json!({"command":"never","terminal":true}), now, now + 1_000_000);
    std::thread::sleep(Duration::from_millis(2));
    control.publish_event(json!({"kind":"target"}));
    control.publish_event(json!({"kind":"unrelated"}));
    assert!(finish(&control.shared, &mut quiet, &take(&control, &["never"], None)));
    let body = reply(&mut quiet_reply);
    assert_eq!(body["result"], "timeout");
    // Chained from here, the next wait reports the eviction as a gap.
    assert_eq!(body["cursor"], json!(format!("session:{start}")));
}

#[tokio::test]
async fn a_reply_holds_its_slot_until_its_body_is_read() {
    let control = control(64);
    let response = control
        .router()
        .oneshot(request(json!({"timeout_ms":1000,"until":{"state":{"pointer":"/phase","eq":"ready"}}}).to_string()))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let length: usize = response.headers()["content-length"].to_str().unwrap().parse().unwrap();
    assert_eq!(control.shared.wait.permits.available_permits(), WAIT_LIMIT - 1);
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 22).await.unwrap();
    assert_eq!(bytes.len(), length);
    assert_eq!(control.shared.wait.permits.available_permits(), WAIT_LIMIT);
}

#[test]
fn a_match_names_the_status_that_satisfied_it() {
    let control = control(64);
    admit(&control, "c");
    let now = control.now_ns();
    let (mut accepted, mut accepted_reply) = waiter(&control, json!({"command":"c","status":["accepted"]}), now, now + 1_000_000_000);
    let before = take(&control, &["c"], None);
    control.publish_outcome("c", CommandStatus::Refused, Some("not_ready".into()), None).unwrap();
    assert!(finish(&control.shared, &mut accepted, &before));
    let body = reply(&mut accepted_reply);
    assert_eq!(body["result"], "satisfied");
    assert_eq!((body["matches"][0]["status"].clone(), body["matches"][0]["command"]["status"].clone()), (json!("accepted"), json!("refused")));
}

#[test]
fn an_id_admitted_after_the_deadline_and_evicted_is_still_unknown() {
    let control = Control::new("session".into(), "token".into(), 1, 64).unwrap();
    control.publish_state(1, json!({"phase":"ready"})).unwrap();
    control.set_ready(true);
    let now = control.now_ns();
    let (mut late, mut late_reply) = waiter(&control, json!({"command":"late","terminal":true}), now, now + 1);
    std::thread::sleep(Duration::from_millis(2));
    for id in ["late", "newer"] {
        admit(&control, id);
        control.publish_outcome(id, CommandStatus::Confirmed, None, Some(json!({"kind":"fixture"}))).unwrap();
    }
    assert!(control.command("late").is_none(), "late must be evicted");
    assert!(finish(&control.shared, &mut late, &take(&control, &["late"], None)));
    assert_eq!(reply(&mut late_reply)["unknown_commands"], json!(["late"]));
}

#[tokio::test]
async fn a_zone_fence_wakes_a_wait() {
    let control = control(64);
    let task = {
        let control = control.clone();
        tokio::spawn(async move { wait(&control, json!({"state":{"pointer":"/zone_epoch","eq":2}}), 5_000).await })
    };
    registered(&control, 1).await;
    let fenced = std::time::Instant::now();
    control.fence_zone(2).unwrap();
    assert_eq!(task.await.unwrap().1["result"], "satisfied");
    assert!(fenced.elapsed() < Duration::from_millis(500));
}

#[test]
fn every_comparison_holds_and_fails() {
    let snap = snapshot(vec![], false, 0);
    let mut snap = snap;
    snap.state = Arc::new(json!({"n":5,"s":"b","p":[3,4,0]}));
    let seen = seen(&snap);
    let view = View { snapshot: &snap, state: Some(&seen), deadline_ns: 1, last: false };
    let check = |op: &str, value: Value, pointer: &str| {
        parse(json!({"state":{"pointer":pointer,op:value}})).unwrap().evaluate(&view, "/u", &mut Vec::new()) == Outcome::Satisfied
    };
    for (op, yes, no) in [
        ("eq", json!(5.0), json!(6)),
        ("ne", json!(6), json!(5)),
        ("lt", json!(6), json!(5)),
        ("le", json!(5), json!(4)),
        ("gt", json!(4), json!(5)),
        ("ge", json!(5), json!(6)),
    ] {
        assert!(check(op, yes.clone(), "/n") && !check(op, no.clone(), "/n"), "{op}");
    }
    // Orderings take numbers only.
    assert!(parse(json!({"state":{"pointer":"/s","lt":"c"}})).is_none());
    assert!(check("exists", json!(true), "/s") && check("exists", json!(false), "/x") && !check("exists", json!(true), "/x"));
    assert!(check("within", json!({"point":[0,0],"radius":5}), "/p") && !check("within", json!({"point":[0,0],"radius":4.9}), "/p"));
    // A type mismatch is false for an ordering.
    assert!(!check("lt", json!(6), "/s"));
}

#[tokio::test]
async fn a_dropped_wait_frees_its_slot_at_once() {
    let control = control(64);
    let mut waits = tokio::task::JoinSet::new();
    for _ in 0..WAIT_LIMIT {
        let control = control.clone();
        waits.spawn(async move { wait(&control, json!({"event":{"kind":"target"}}), 60_000).await });
    }
    registered(&control, WAIT_LIMIT).await;
    waits.shutdown().await;
    // No event, receipt or state wakes the worker: the handlers' going away does.
    tokio::time::timeout(Duration::from_millis(200), async {
        while control.shared.wait.permits.available_permits() < WAIT_LIMIT {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("slots freed within 200 ms");
    assert_eq!(wait(&control, json!({"state":{"pointer":"/phase","eq":"ready"}}), 100).await.0, StatusCode::OK);
}

#[test]
fn a_large_matched_receipt_is_cloned_once_per_take() {
    let control = control(64);
    admit(&control, "c");
    let rows: Vec<_> = (0..4096).map(|i| json!({"x":i,"y":i+1,"z":i+2})).collect();
    control.publish_outcome("c", CommandStatus::Confirmed, None, Some(json!({"kind":"fixture","rows":rows}))).unwrap();
    admit(&control, "d");
    control.publish_outcome("d", CommandStatus::Confirmed, None, Some(json!({"kind":"fixture"}))).unwrap();
    // 28 leaves naming two receipts: one take, two clones, matches rendered after it.
    let mut matches = vec![json!({"path":"/until","command_id":"c","status":"confirmed"}); 27];
    matches.push(json!({"path":"/until","command_id":"d","status":"confirmed"}));
    let before = control.shared.wait.receipt_clones.load(Atomic::Relaxed);
    let takes = control.shared.wait.finish_takes.load(Atomic::Relaxed);
    finish_take(&control.shared, &mut matches, None, 0);
    assert_eq!(control.shared.wait.receipt_clones.load(Atomic::Relaxed) - before, 2);
    assert_eq!(control.shared.wait.finish_takes.load(Atomic::Relaxed) - takes, 1);
    assert!(matches[..27].iter().all(|m| m["command"]["id"] == "c" && m.get("command_id").is_none()));
    assert_eq!(matches[27]["command"]["id"], "d");
    // The take is measured.
    assert!(control.longest_wait_take_ns() > 0);
}

#[test]
fn twenty_eight_large_receipts_are_handles_under_the_lock() {
    // 28 receipts with 4096-row evidence: the finishing take copies handles, not receipts.
    let control = control(64);
    let rows: Vec<_> = (0..4096).map(|i| json!({"x":i,"y":i+1,"z":i+2})).collect();
    let mut matches = Vec::new();
    for n in 0..28 {
        let id = format!("big-{n}");
        admit(&control, &id);
        control.publish_outcome(&id, CommandStatus::Confirmed, None, Some(json!({"kind":"fixture","rows":rows}))).unwrap();
        matches.push(json!({"path":"/until","command_id":id,"status":"confirmed"}));
    }
    control.shared.wait.longest_take_ns.store(0, Atomic::Relaxed);
    finish_take(&control.shared, &mut matches, None, 0);
    assert!(matches.iter().all(|m| m["command"]["evidence"]["rows"].as_array().is_some_and(|r| r.len() == 4096)));
    let held = Duration::from_nanos(control.longest_wait_take_ns());
    assert!(held < Duration::from_millis(1), "held the journal lock {held:?}");
    // A receipt a reply still holds is copied once by the host's next change to it, no more.
    admit(&control, "owing");
    control.publish_outcome_owing("owing", CommandStatus::AppliedLocal, Some(json!({"kind":"fixture"}))).unwrap();
    let held = control.shared.journal.lock().unwrap().entries.get("owing").unwrap().receipt.clone();
    control.complete("owing", json!({"result":"arrived"})).unwrap();
    assert!(held.completion.is_none());
    assert_eq!(control.command("owing").unwrap().completion.unwrap()["result"], "arrived");
}

#[test]
fn the_host_never_copies_a_held_receipt_under_the_journal_lock() {
    use std::sync::atomic::Ordering::Relaxed;
    let control = control(64);
    let rows: Vec<_> = (0..4096).map(|i| json!({"x":i,"y":i+1,"z":i+2})).collect();
    let big = json!({"kind":"fixture","rows":rows});
    // An outcome replaces the evidence: a held receipt is rebuilt without copying the old one.
    admit(&control, "c");
    control.publish_outcome_with_detail("c", CommandStatus::Sent, None, None, Some(big.clone())).unwrap();
    let held = control.shared.journal.lock().unwrap().entries.get("c").unwrap().receipt.clone();
    let before = control.shared.receipts_rebuilt_without_evidence.load(Relaxed);
    control.publish_outcome("c", CommandStatus::Confirmed, None, Some(big.clone())).unwrap();
    assert_eq!(control.shared.receipts_rebuilt_without_evidence.load(Relaxed) - before, 1);
    assert_eq!((held.status, held.evidence.as_ref()), (CommandStatus::Sent, Some(&big)));
    let now = control.command("c").unwrap();
    assert_eq!((now.status, now.evidence.as_ref(), now.accepted_at_ms), (CommandStatus::Confirmed, Some(&big), held.accepted_at_ms));
    drop(held);
    // A completion keeps the evidence: a held receipt is copied outside the journal lock.
    admit(&control, "walk");
    control.publish_outcome_owing("walk", CommandStatus::AppliedLocal, Some(big.clone())).unwrap();
    let held = control.shared.journal.lock().unwrap().entries.get("walk").unwrap().receipt.clone();
    let before = control.shared.receipt_copies_outside_lock.load(Relaxed);
    control.complete("walk", json!({"result":"arrived"})).unwrap();
    assert_eq!(control.shared.receipt_copies_outside_lock.load(Relaxed) - before, 1);
    assert!(held.completion.is_none());
    let now = control.command("walk").unwrap();
    assert_eq!((now.completion.unwrap()["result"].clone(), now.evidence), (json!("arrived"), Some(big)));
    // With no reply holding them, both change in place.
    let (rebuilt, copied) = (control.shared.receipts_rebuilt_without_evidence.load(Relaxed), control.shared.receipt_copies_outside_lock.load(Relaxed));
    admit(&control, "d");
    control.publish_outcome_owing("d", CommandStatus::AppliedLocal, Some(json!({"kind":"fixture"}))).unwrap();
    control.complete("d", json!({"result":"arrived"})).unwrap();
    assert_eq!(control.shared.receipts_rebuilt_without_evidence.load(Relaxed), rebuilt);
    assert_eq!(control.shared.receipt_copies_outside_lock.load(Relaxed), copied);
}

#[test]
fn a_take_at_the_deadline_nanosecond_does_not_time_out() {
    let control = control(64);
    let now = control.now_ns();
    let (mut tie, _tie_reply) = waiter(&control, json!({"command":"never","terminal":true}), now, now + 1_000_000);
    let snap = snapshot(vec![], false, now + 1_000_000);
    assert!(!finish(&control.shared, &mut tie, &snap));
    let snap = snapshot(vec![], false, now + 1_000_001);
    assert!(finish(&control.shared, &mut tie, &snap));
}

#[test]
fn a_status_restated_after_the_deadline_still_counts() {
    let control = control(64);
    admit(&control, "c");
    control.publish_outcome_with_detail("c", CommandStatus::Sent, None, None, Some(json!({"kind":"transport_accepted","packets":[1]}))).unwrap();
    let now = control.now_ns();
    let (mut sent, mut sent_reply) = waiter(&control, json!({"command":"c","status":["sent"]}), now, now + 1);
    std::thread::sleep(Duration::from_millis(2));
    control.publish_outcome_with_detail("c", CommandStatus::Sent, None, None, Some(json!({"kind":"transport_accepted","packets":[1,2]}))).unwrap();
    assert!(finish(&control.shared, &mut sent, &take(&control, &["c"], None)));
    assert_eq!(reply(&mut sent_reply)["result"], "satisfied");
}

#[test]
fn an_expired_any_reads_every_chunk_before_answering_gap() {
    // A gap child and an event child whose match lies in the second 256-event chunk.
    let control = control(400);
    for _ in 0..200 {
        control.publish_event(json!({"kind":"filler"}));
    }
    let cursor = control.shared.journal.lock().unwrap().sequence;
    for _ in 0..300 {
        control.publish_event(json!({"kind":"filler"}));
    }
    control.publish_event(json!({"kind":"target"}));
    let oldest = control.shared.journal.lock().unwrap().events.front().unwrap().0;
    let now = control.now_ns();
    let until = json!({"any":[
        {"event":{"kind":"lost"},"after":"session:1"},
        {"event":{"kind":"target"},"after":format!("session:{}", oldest - 1)},
    ]});
    let (mut both, mut both_reply) = waiter(&control, until, now, now + 1);
    std::thread::sleep(Duration::from_millis(2));
    let mut floor = Some(0);
    let body = loop {
        let snap = take(&control, &[], floor);
        if finish(&control.shared, &mut both, &snap) {
            break reply(&mut both_reply);
        }
        assert!(snap.more, "pending only while chunks remain");
        floor = both.node.event_floor();
    };
    assert_eq!(body["result"], "satisfied", "{body}");
    let _ = cursor;
}

#[test]
fn a_final_gap_reply_lists_each_match_once() {
    let control = control(4);
    admit(&control, "c");
    control.publish_outcome("c", CommandStatus::Confirmed, None, Some(json!({"kind":"fixture"}))).unwrap();
    for _ in 0..8 {
        control.publish_event(json!({"kind":"filler"}));
    }
    let now = control.now_ns();
    let until = json!({"any":[
        {"all":[{"command":"c","terminal":true},{"state":{"pointer":"/phase","eq":"never"}}]},
        {"event":{"kind":"lost"},"after":"session:1"},
    ]});
    let (mut partial, mut partial_reply) = waiter(&control, until, now, now + 1);
    std::thread::sleep(Duration::from_millis(2));
    assert!(finish(&control.shared, &mut partial, &take(&control, &["c"], Some(0))));
    let body = reply(&mut partial_reply);
    assert_eq!(body["result"], "gap");
    assert_eq!(body["matches"].as_array().unwrap().len(), 1, "{body}");
}

#[test]
fn the_streamed_state_reply_equals_the_copied_one() {
    let control = control(64);
    control.publish_state(1, json!({"zone_epoch":"host-value","alpha":1,"self":{"a":[1,2]},"zz":null,"revision":"x"})).unwrap();
    let snap = take(&control, &[], None);
    let streamed = serde_json::to_vec(&state_reply(&control.shared, &snap, snap.sequence, &seen(&snap))).unwrap();
    let mut copied = (*snap.state).clone();
    let object = copied.as_object_mut().unwrap();
    for (key, value) in state_reply(&control.shared, &snap, snap.sequence, &seen(&snap)).meta {
        object.insert(key.into(), value);
    }
    assert_eq!(String::from_utf8(streamed).unwrap(), serde_json::to_string(&copied).unwrap());
}

#[tokio::test]
async fn an_evicted_receipt_keeps_its_status_and_cannot_be_completed() {
    // `control` keeps 64 terminal receipts; the 65th terminal one evicts the first to a tombstone.
    let control = control(64);
    for n in 0..65 {
        let id = format!("old-{n}");
        admit(&control, &id);
        control.publish_outcome(&id, CommandStatus::Confirmed, None, Some(json!({"kind":"fixture"}))).unwrap();
    }
    assert!(control.command("old-0").is_none(), "old-0 must be evicted");
    let (_, body) = wait(&control, json!({"command":"old-0","status":["confirmed"]}), 1_000).await;
    assert_eq!(body["result"], "satisfied", "{body}");
    let (_, body) = wait(&control, json!({"command":"old-0","status":["unknown"]}), 1_000).await;
    assert_eq!(body["result"], "impossible");
    let (_, body) = wait(&control, json!({"command":"old-0","completed":true}), 1_000).await;
    assert_eq!(body["result"], "impossible");
}

/// The cancelled-scan case: a short deadline that fires while the worker is still reading a full
/// ring must still find a match published before the wait. It never reports `timeout` for it.
#[tokio::test]
async fn a_deadline_mid_scan_still_reads_every_earlier_event() {
    let control = control(32_768);
    for n in 0..32_767 {
        control.publish_event(json!({"kind":"hit","n":n}));
    }
    control.publish_event(json!({"kind":"target","n":"last"}));
    for timeout in [1, 2, 5] {
        let (_, body) = wait(&control, json!({"event":{"kind":"target"},"after":"session:0"}), timeout).await;
        assert_eq!(body["result"], "satisfied", "timeout {timeout}: {body}");
    }
}

/// Maximal pending waits: each with 26 distinct command leaves (summaries in one take), an event
/// leaf behind a full ring (`EVENT_TAKE` event handles) and a state leaf on the state's largest
/// subtree. Without the event and state leaves a take could copy 448 summaries and no events.
fn worst_case_bodies(after: u64) -> Vec<String> {
    (0..WAIT_LIMIT)
        .map(|w| {
            let until = maximal(|i| match i {
                0 => json!({"event":{"kind":"never"},"after":format!("session:{after}")}),
                // A state leaf on the largest subtree: evaluated by reference, never copied.
                1 => json!({"state":{"pointer":"/nearby/entities","eq":[]}}),
                _ => json!({"command":format!("missing-{w}-{i}"),"terminal":true}),
            });
            json!({"timeout_ms":30_000,"until":until}).to_string()
        })
        .collect()
}

fn large_state(tick: u64) -> Value {
    let entities: Vec<_> = (0..256)
        .map(|id| json!({
            "id":id,"name":format!("a_mob{id:03}"),"npc":true,"dead":false,
            "position":[id as f64 * 1.5,2.0,3.0],"distance":id,"heading":12.5,
            "equipment":[0,0,0,0,0,0,0,0,tick],"hp_pct":100,"level":5,"los":true,
            "los_source":"local_native_static_geometry"
        }))
        .collect();
    let items: Vec<_> = (0..80)
        .map(|id| json!({
            "slot":id,"item_id":1000+id,"name":format!("Item {id}"),"charges":1,
            "stack":1,"bag":null,"flags":{"lore":false,"nodrop":false},"price":10
        }))
        .collect();
    json!({"phase":"ready","padding":"x".repeat(3800),"tick":tick,"nearby":{"entities":entities},"inventory":{"items":items,"revision":tick}})
}

/// The 5 ms contract (docs/headless-player.md): 16 maximal waits, a ~70 KB state published every
/// 20 ms, 1000 events/s over a full 32 768-event ring. Cheap request latency over TCP, host tick
/// lateness and `publish_state` must each stay at or under 5 ms, and the longest journal take
/// by the wait worker at or under 1 ms.
async fn stress(workers: usize, waits_on: bool) {
    use std::io::{Read, Write};
    let control = control(32_768);
    let state = large_state(0);
    let size = state.to_string().len();
    assert!((65_000..=75_000).contains(&size), "{size}");
    control.publish_state(1, state).unwrap();
    // 25 settled receipts with evidence, for the finishing wait to match and serialize (with its
    // event and state leaves in four groups, 32 nodes).
    let done: Vec<String> = (0..25).map(|n| format!("done-{n}")).collect();
    for id in &done {
        admit(&control, id);
        let packets: Vec<u64> = (0..64).collect();
        control.publish_outcome(id, CommandStatus::Confirmed, None, Some(json!({"kind":"fixture","packets":packets}))).unwrap();
    }
    for n in 0..32_768 {
        control.publish_event(json!({"kind":"hit","n":n}));
    }
    let filled = control.shared.journal.lock().unwrap().sequence;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = control.router();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    // Fourteen maximal waits stay pending; the fifteenth arrives as the chunked body below, after
    // the host has evicted its first cursor, so its event leaves start at registration (else `gap`).
    // The sixteenth slot is the finishing wait.
    // Every pending event leaf starts at the oldest event the full ring still holds.
    let oldest = filled - 32_768;
    let mut bodies = worst_case_bodies(oldest);
    bodies.truncate(WAIT_LIMIT - 1);
    let last = bodies.pop().unwrap().replace(&format!(r#""after":"session:{oldest}","#), "");
    assert!(!last.contains("after"));
    let mut waits = tokio::task::JoinSet::new();
    for body in bodies.into_iter().filter(|_| waits_on) {
        let router = control.router();
        waits.spawn(async move { router.oneshot(request(body)).await.unwrap() });
    }
    if waits_on {
        registered(&control, WAIT_LIMIT - 2).await;
    }

    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    // Set by the host once its states are built: the measured window starts there.
    let go = Arc::new(AtomicBool::new(false));
    let await_go = |go: &AtomicBool| {
        while !go.load(Atomic::Acquire) {
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let (chunk_go, client_go, finisher_go, host_go) = (go.clone(), go.clone(), go.clone(), go);
    // The finishing wait, over and over: each one reads ~30 000 events back from the newest
    // cursor, waits for the host's next `mark`, and matches 25 receipts and a state leaf, so its
    // reply carries the receipts and the whole state.
    let finishing = stop.clone();
    let finisher = std::thread::spawn(move || -> (usize, usize) {
        let (mut finished, mut scanned) = (0, 0);
        if !waits_on {
            return (finished, scanned);
        }
        await_go(&finisher_go);
        let (mut newest, mut mark) = (filled, 0u64);
        while !finishing.load(Atomic::Acquire) {
            let after = newest - 30_000;
            let mut leaves: Vec<Value> = done.iter().map(|id| json!({"command":id,"status":["confirmed"]})).collect();
            leaves.push(json!({"event":{"kind":"mark","n":mark},"after":format!("session:{after}")}));
            leaves.push(json!({"state":{"pointer":"/phase","eq":"ready"}}));
            let groups: Vec<Value> = leaves.chunks(MAX_CHILDREN).map(|chunk| json!({"all":chunk})).collect();
            let body = json!({"timeout_ms":2_000,"until":{"all":groups}}).to_string();
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            stream.write_all(format!("POST /v2/player/wait HTTP/1.1\r\nhost: l\r\nauthorization: Bearer token\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).unwrap();
            let split = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            let reply: Value = serde_json::from_slice(&response[split..]).unwrap();
            if finishing.load(Atomic::Acquire) && reply["result"] == "timeout" {
                break;
            }
            assert_eq!(reply["result"], "satisfied", "{reply}");
            assert_eq!(reply["matches"].as_array().unwrap().len(), 26);
            assert_eq!(reply["state"]["phase"], "ready");
            // The whole state and the full receipts, not a reduced reply.
            assert_eq!(reply["state"]["nearby"]["entities"].as_array().unwrap().len(), 256);
            let receipts: Vec<&Value> = reply["matches"].as_array().unwrap().iter().filter_map(|m| m.get("command")).collect();
            assert_eq!(receipts.len(), 25);
            assert!(receipts.iter().all(|r| r["evidence"]["packets"].as_array().is_some_and(|p| p.len() == 64)));
            newest = reply["cursor"].as_str().unwrap().rsplit_once(':').unwrap().1.parse().unwrap();
            mark = reply["matches"].as_array().unwrap().iter()
                .find_map(|m| m["event"]["n"].as_u64()).unwrap() + 1;
            finished += 1;
            scanned = 30_000;
        }
        (finished, scanned)
    });
    // The sixteenth wait: an 8 KiB body (padded with JSON whitespace) sent in 32-byte chunks
    // beside the measured requests.
    let chunked = std::thread::spawn(move || -> Option<std::net::TcpStream> {
        if !waits_on {
            return None;
        }
        let body = format!("{}{last}", " ".repeat(WAIT_BODY_LIMIT - 16 - last.len()));
        assert!(body.len() > WAIT_BODY_LIMIT - 32 && body.len() <= WAIT_BODY_LIMIT);
        await_go(&chunk_go);
        let mut stream = std::net::TcpStream::connect(addr).unwrap();
        stream.write_all(format!("POST /v2/player/wait HTTP/1.1\r\nhost: l\r\nauthorization: Bearer token\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n").as_bytes()).unwrap();
        for piece in body.as_bytes().chunks(32) {
            stream.write_all(format!("{:x}\r\n", piece.len()).as_bytes()).unwrap();
            stream.write_all(piece).unwrap();
            stream.write_all(b"\r\n").unwrap();
            std::thread::sleep(Duration::from_micros(200));
        }
        stream.write_all(b"0\r\n\r\n").unwrap();
        // Held open until the test ends; the wait stays pending.
        Some(stream)
    });
    let (measured, measurements) = oneshot::channel();
    let client = std::thread::spawn(move || {
        let mut latency = Vec::new();
        await_go(&client_go);
        while !stopping.load(Atomic::Acquire) {
            let start = std::time::Instant::now();
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            stream.write_all(b"GET /v2/player/commands/nope HTTP/1.1\r\nhost: l\r\nauthorization: Bearer token\r\nconnection: close\r\n\r\n").unwrap();
            let mut reply = Vec::new();
            stream.read_to_end(&mut reply).unwrap();
            assert!(reply.starts_with(b"HTTP/1.1 404"));
            latency.push(start.elapsed());
            std::thread::sleep(Duration::from_millis(5));
        }
        measured.send(latency).unwrap();
    });
    let host = tokio::spawn({
        let control = control.clone();
        async move {
            // Built by the host task before the measured window, so each state is allocated
            // and freed on the host's thread as a real host's is.
            let publications: Vec<_> = (0..50).map(large_state).collect();
            host_go.store(true, Atomic::Release);
            let mut interval = tokio::time::interval(Duration::from_millis(20));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Grown as it goes: the host allocates while the worker runs, as a real host does.
            let (mut late, mut publish, mut work) = (Vec::new(), Vec::new(), Vec::new());
            for (tick, state) in publications.into_iter().enumerate() {
                let due = interval.tick().await;
                let began = std::time::Instant::now();
                late.push(Instant::now().saturating_duration_since(due));
                for _ in 0..19 {
                    control.publish_event(json!({"kind":"hit","n":tick}));
                }
                control.publish_event(json!({"kind":"mark","n":tick}));
                let start = std::time::Instant::now();
                control.publish_state(1, state).unwrap();
                publish.push(start.elapsed());
                work.push(began.elapsed());
            }
            (late, publish, work)
        }
    });
    let (late, publish, work) = host.await.unwrap();
    let chunked = chunked.join().unwrap();
    let mut early = Vec::new();
    if let Some(mut stream) = chunked.as_ref() {
        stream.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let _ = stream.read_to_end(&mut early);
    }
    assert!(early.is_empty(), "the chunked wait answered early: {}", String::from_utf8_lossy(&early[..early.len().min(400)]));
    let active = WAIT_LIMIT - control.shared.wait.permits.available_permits();
    stop.store(true, Atomic::Release);
    // Release the finishing wait's last iteration, which waits for a mark past the last tick.
    for n in 50..52 {
        control.publish_event(json!({"kind":"mark","n":n}));
    }
    let (finished, scanned) = finisher.join().unwrap();
    let mut ended = Vec::new();
    while let Some(Ok(response)) = waits.try_join_next() {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 22).await.unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        ended.push(json!({"result":body["result"],"gap_after":body["gap_after"],"error":body["error"],"cursor":body["state"]["event_cursor"]}));
    }
    stop.store(true, Atomic::Release);
    let latency = measurements.await.unwrap();
    client.join().unwrap();
    drop(chunked);
    waits.shutdown().await;
    server.abort();
    let max = |samples: &[Duration]| *samples.iter().max().unwrap();
    let take = Duration::from_nanos(control.longest_wait_take_ns());
    let label = if waits_on {
        format!("WAIT_STRESS 15 maximal waits + {finished} finished waits (each from {scanned} events back)")
    } else {
        "WAIT_STRESS_CONTROL no waits".to_owned()
    };
    println!(
        "{label}, {workers} API workers, {size} B state, 1000 events/s: TCP max {:?} ({} samples), host late max {:?}, host tick work max {:?}, publish_state max {:?}, longest wait take {:?}",
        max(&latency), latency.len(), max(&late), max(&work), max(&publish), take
    );
    if !waits_on {
        // The control prints its figures beside the wait run; it gates nothing.
        return;
    }
    let bound = Duration::from_millis(5);
    // The fifteen pending waits, the chunked one included, never end; the finishing slot may be
    // between two of its waits.
    assert!(ended.is_empty() && active >= WAIT_LIMIT - 1, "pending waits ended under load ({active}): {ended:?}");
    // Waits finished all through the measured window, each after reading ~30 000 events.
    assert!(finished >= 10, "only {finished} finishing waits completed");
    assert!(latency.len() >= 30);
    assert!(max(&latency) <= bound, "cheap TCP request exceeded 5 ms");
    assert!(max(&late) <= bound, "host tick exceeded 5 ms lateness");
    assert!(max(&publish) <= bound, "publish_state exceeded 5 ms");
    assert!(max(&work) <= bound, "one host tick's work exceeded 5 ms");
    assert!(take <= Duration::from_millis(1), "one wait-worker journal take exceeded 1 ms");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[ignore = "timed fixture, run serially by scripts/check-headless-crates"]
async fn wait_stress_on_one_api_worker() {
    stress(1, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "timed fixture, run serially by scripts/check-headless-crates"]
async fn wait_stress_on_two_api_workers() {
    stress(2, true).await;
}

/// The same harness with no waits, printed beside the wait figures by the check script.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[ignore = "timed fixture, run serially by scripts/check-headless-crates"]
async fn wait_stress_control_on_one_api_worker() {
    stress(1, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "timed fixture, run serially by scripts/check-headless-crates"]
async fn wait_stress_control_on_two_api_workers() {
    stress(2, false).await;
}
