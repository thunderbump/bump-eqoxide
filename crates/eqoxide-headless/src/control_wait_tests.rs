use super::*;
use crate::control::CommandStatus;
use axum::{body::Body, http::Method};
use std::sync::atomic::{AtomicBool, Ordering as Atomic};
use tower::ServiceExt;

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

fn snapshot(events: Vec<(u64, u64)>, more: bool) -> Snapshot {
    Snapshot {
        session: "session".into(),
        event_cursor: "session:0".into(),
        state: Arc::new(json!({})),
        state_at_ms: 0,
        zone_epoch: 1,
        revision: 1,
        sequence: events.last().map_or(0, |(s, _)| *s),
        blocked: Value::Null,
        clock_ms: 0,
        commands: HashMap::new(),
        events: events
            .into_iter()
            .map(|(sequence, at_ms)| {
                (sequence, Arc::new(PlayerEvent { cursor: format!("session:{sequence}"), at_ms, event: json!({"kind":"hit"}) }))
            })
            .collect(),
        oldest: Some(1),
        more,
    }
}

#[test]
fn all_and_any_combine_per_the_table() {
    use Outcome::{Gap as G, Impossible as I, Pending as P, Satisfied as S};
    let all = |c: &[Outcome]| Outcome::combine(c.iter().copied(), true);
    let any = |c: &[Outcome]| Outcome::combine(c.iter().copied(), false);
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
}

#[test]
fn an_event_after_the_deadline_never_satisfies() {
    let mut node = parse(json!({"event":{"kind":"hit"},"after":"session:0"})).unwrap();
    let snap = snapshot(vec![(1, 500)], false);
    let view = View { snapshot: &snap, state: &snap.state, deadline_ms: Some(400) };
    assert!(node.evaluate(&view, "/until", &mut Vec::new()) == Outcome::Pending);
    let view = View { snapshot: &snap, state: &snap.state, deadline_ms: Some(600) };
    assert!(node.evaluate(&view, "/until", &mut Vec::new()) == Outcome::Satisfied);
}

#[test]
fn a_command_changed_after_the_deadline_does_not_count() {
    let mut snap = snapshot(vec![], false);
    snap.commands.insert("c".into(), Summary {
        status: CommandStatus::AppliedLocal,
        updated_at_ms: 500,
        completion_pending: false,
        completion: None,
    });
    let mut node = parse(json!({"command":"c","terminal":true})).unwrap();
    let view = View { snapshot: &snap, state: &snap.state, deadline_ms: Some(400) };
    assert!(node.evaluate(&view, "/until", &mut Vec::new()) == Outcome::Pending);
    let view = View { snapshot: &snap, state: &snap.state, deadline_ms: None };
    assert!(node.evaluate(&view, "/until", &mut Vec::new()) == Outcome::Satisfied);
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

/// The worst single journal take: 16 maximal waits, each with 27 distinct command leaves (432
/// summaries in one take) and an event leaf behind a full ring (`EVENT_TAKE` event handles).
/// Without the event leaf a take could copy 448 summaries and no events.
fn worst_case_bodies() -> Vec<String> {
    (0..WAIT_LIMIT)
        .map(|w| {
            let until = maximal(|i| match i {
                0 => json!({"event":{"kind":"never"},"after":"session:0"}),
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
    for n in 0..32_768 {
        control.publish_event(json!({"kind":"hit","n":n}));
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = control.router();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut bodies = worst_case_bodies();
    // The sixteenth maximal wait arrives as the chunked body below, after the host has evicted
    // `session:0` from the ring, so its event leaves start at registration instead (else `gap`).
    let last = bodies.pop().unwrap().replace(r#""after":"session:0","#, "");
    assert!(!last.contains("after"));
    let mut waits = tokio::task::JoinSet::new();
    for body in bodies.into_iter().filter(|_| waits_on) {
        let router = control.router();
        waits.spawn(async move { router.oneshot(request(body)).await.unwrap() });
    }
    if waits_on {
        registered(&control, WAIT_LIMIT - 1).await;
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
    let (chunk_go, client_go, host_go) = (go.clone(), go.clone(), go);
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
                for _ in 0..20 {
                    control.publish_event(json!({"kind":"hit","n":tick}));
                }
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
    let label = if waits_on { "WAIT_STRESS 16 maximal waits" } else { "WAIT_STRESS_CONTROL no waits" };
    println!(
        "{label}, {workers} API workers, {size} B state, 1000 events/s: TCP max {:?} ({} samples), host late max {:?}, host tick work max {:?}, publish_state max {:?}, longest wait take {:?}",
        max(&latency), latency.len(), max(&late), max(&work), max(&publish), take
    );
    if !waits_on {
        // The control prints its figures beside the wait run; it gates nothing.
        return;
    }
    let bound = Duration::from_millis(5);
    assert_eq!(active, WAIT_LIMIT, "all sixteen waits, the chunked one included, stay pending under load; ended: {ended:?}");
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
