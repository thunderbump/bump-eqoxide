use super::*;
use axum::{body::to_bytes, http::Method};
use tower::ServiceExt;

fn control(retain: usize, events: usize) -> Control {
    let control = Control::new("session".into(), "token".into(), retain, events).unwrap();
    control
        .publish_state(
            1,
            json!({"phase":"ready","point":[3,4,12],"a/b":{"~x":null}}),
        )
        .unwrap();
    control.set_ready(true);
    control
        .shared
        .wait_inline
        .store(true, std::sync::atomic::Ordering::Relaxed);
    control
}

fn parse(until: Value) -> Option<Node> {
    Node::parse(until, 1, 0, "session", &mut { MAX_NODES })
}

fn evaluate(control: &Control, until: Value) -> Value {
    let mut node = parse(until).unwrap();
    let (snapshot, _, commands) = initial_snapshot(control, &node, false);
    // Unit fixtures never have enough events to require an async yield within the scanner.
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(seed_events(control, &mut node, &snapshot));
    evaluate_result(control, &mut node, &snapshot, &commands, None)
        .unwrap_or_else(|matches| timeout_response(control, &snapshot, matches))
}

fn state(test: Value, actual: Option<&Value>) -> bool {
    let Node::State(_, test) = parse(json!({"state":test})).unwrap() else {
        unreachable!()
    };
    test.matches(actual)
}

fn admit(control: &Control, id: &str) {
    control
        .admit(
            id.into(),
            json!({
                "session":"session","zone_epoch":1,"operation":{"kind":"stop"}
            }),
        )
        .unwrap();
}

fn settle(control: &Control, id: &str) {
    control
        .publish_outcome(
            id,
            CommandStatus::AppliedLocal,
            None,
            Some(json!({"kind":"test"})),
        )
        .unwrap();
}

async fn http(control: Control, body: Value, auth: bool) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/v2/player/wait")
        .header("content-type", "application/json");
    if auth {
        request = request.header("authorization", "Bearer token");
    }
    let response = control
        .router()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn wait(control: Control, until: Value, timeout_ms: u64) -> (StatusCode, Value) {
    http(
        control,
        json!({"until":until,"timeout_ms":timeout_ms}),
        true,
    )
    .await
}

#[test]
fn a5_predicates_require_exact_shapes() {
    for invalid in [
        json!(null),
        json!({"any":{}}),
        json!({"all":[],"any":[]}),
        json!({"command":"/","terminal":true}),
        json!({"command":"a","terminal":false}),
        json!({"command":"a","completed":false}),
        json!({"command":"a","terminal":true,"completed":true}),
        json!({"command":"a","terminal":false,"completed":true}),
        json!({"command":"a","status":["bogus"]}),
        json!({"command":"a","status":"sent"}),
        json!({"command":"a","status":["sent"],"result":"x"}),
        json!({"command":"a","completed":true,"result":null}),
        json!({"command":"a","completed":true,"result":""}),
        json!({"event":{"reason":"camp"}}),
        json!({"event":{"kind":"camp"},"extra":true}),
        json!({"event":{"kind":1}}),
        json!({"event":{"kind":"x"},"after":null}),
        json!({"event":{"kind":"x"},"after":"session"}),
        json!({"event":{"kind":"x"},"after":"session:+01"}),
        json!({"event":{"kind":"x"},"after":"session:18446744073709551616"}),
        json!({"state":{"pointer":"x","eq":1}}),
        json!({"state":{"pointer":"/~2","eq":1}}),
        json!({"state":{"pointer":"/x","eq":1,"ne":2}}),
        json!({"state":{"pointer":"/x","le":"a"}}),
        json!({"state":{"pointer":"/x","exists":1}}),
        json!({"state":{"pointer":"/x","where":1}}),
        json!({"state":{"pointer":"/x","within":{"point":[1],"radius":1}}}),
        json!({"state":{"pointer":"/x","within":{"point":[1,2,3,4],"radius":1}}}),
        json!({"state":{"pointer":"/x","within":{"point":[1,2],"radius":-1}}}),
        json!({"state":{"pointer":"/x","within":{"point":[1,"2"],"radius":1}}}),
        json!({"state":{"pointer":"/x","within":{"point":[1,2],"radius":1,"extra":1}}}),
    ] {
        assert!(parse(invalid.clone()).is_none(), "{invalid}");
    }
}

#[test]
fn a5_composite_limits() {
    let leaf = json!({"state":{"pointer":"","exists":true}});
    let depth_four = json!({"all":[{"any":[{"all":[leaf]}]}]});
    assert!(parse(depth_four.clone()).is_some());
    assert!(parse(json!({"any":[depth_four]})).is_none());
    assert!(parse(json!({"all":vec![leaf.clone(); 16]})).is_some());
    assert!(parse(json!({"any":vec![leaf; 17]})).is_none());
}

#[test]
fn a5_state_equality_and_existence() {
    let control = control(2, 8);
    for (operator, expected) in [
        (json!({"pointer":"/a~1b/~0x","eq":null}), "satisfied"),
        (json!({"pointer":"/a~1b/~0x","exists":true}), "satisfied"),
        (json!({"pointer":"/missing","exists":false}), "satisfied"),
        (json!({"pointer":"/missing","eq":null}), "timeout"),
        (json!({"pointer":"/missing","ne":1}), "timeout"),
        (json!({"pointer":"/phase","ne":1}), "timeout"),
        (json!({"pointer":"/phase","ne":"starting"}), "satisfied"),
        (json!({"pointer":"/phase","ne":"ready"}), "timeout"),
        (json!({"pointer":"","exists":true}), "satisfied"),
    ] {
        let result = evaluate(&control, json!({"state":operator}));
        assert_eq!(result["result"], expected, "{operator}");
        assert_eq!(result["matches"], json!([]));
    }
}

#[test]
fn a5_numeric_comparisons() {
    for (op, equal, higher, lower) in [
        ("lt", false, true, false),
        ("le", true, true, false),
        ("gt", false, false, true),
        ("ge", true, false, true),
    ] {
        for (target, expected) in [(2, equal), (3, higher), (1, lower)] {
            let test = json!({"pointer":"/n",(op):target});
            assert_eq!(state(test.clone(), Some(&json!(2))), expected, "{test}");
            assert!(!state(test.clone(), Some(&json!("2"))));
            assert!(!state(test, None));
        }
    }
    assert!(state(
        json!({"pointer":"/n","gt":9007199254740992_u64}),
        Some(&json!(9007199254740993_u64))
    ));
    assert!(state(
        json!({"pointer":"/n","gt":9007199254740992.0}),
        Some(&json!(9007199254740993_u64))
    ));
    assert!(state(json!({"pointer":"/n","lt":-1}), Some(&json!(-1.5))));
}

#[test]
fn a5_within_uses_the_requested_dimensions_and_inclusive_radius() {
    let test = |point, radius| json!({"pointer":"/point","within":{"point":point,"radius":radius}});
    let point = json!([3, 4, 12]);
    assert!(state(test(json!([0, 0]), 5), Some(&point)));
    assert!(!state(test(json!([0, 0]), 4), Some(&point)));
    assert!(state(test(json!([0, 0, 0]), 13), Some(&point)));
    assert!(!state(test(json!([0, 0, 0]), 12), Some(&point)));
    assert!(!state(test(json!([0, 0, 0]), 100), Some(&json!([3, 4]))));
    assert!(!state(test(json!([0, 0]), 100), Some(&json!([3, "4"]))));
}

#[test]
fn a5_command_status_and_terminality() {
    let control = control(1, 16);
    let status = |id, statuses| evaluate(&control, json!({"command":id,"status":statuses}));
    let terminal = |id| evaluate(&control, json!({"command":id,"terminal":true}));
    assert_eq!(terminal("unknown")["result"], "impossible");
    admit(&control, "first");
    assert_eq!(
        status("first", json!(["sent", "accepted"]))["result"],
        "satisfied"
    );
    assert_eq!(status("first", json!(["refused"]))["result"], "timeout");
    assert_eq!(terminal("first")["result"], "timeout");
    settle(&control, "first");
    assert_eq!(status("first", json!(["refused"]))["result"], "impossible");
    let found = terminal("first");
    assert_eq!(found["result"], "satisfied");
    assert_eq!(found["matches"][0]["path"], "");
    assert_eq!(found["matches"][0]["command"]["id"], "first");
    admit(&control, "next");
    settle(&control, "next");
    assert_eq!(terminal("first")["result"], "impossible");
    assert_eq!(
        evaluate(&control, json!({"command":"next","completed":true}))["result"],
        "impossible"
    );
}

#[test]
fn a5_completion_distinguishes_admission_owing_and_result() {
    let control = control(2, 8);
    admit(&control, "walk");
    let completed = |result| {
        evaluate(
            &control,
            json!({"command":"walk","completed":true,"result":result}),
        )
    };
    assert_eq!(completed("arrived")["result"], "timeout");
    control
        .publish_outcome_owing(
            "walk",
            CommandStatus::AppliedLocal,
            Some(json!({"kind":"test"})),
        )
        .unwrap();
    assert_eq!(completed("arrived")["result"], "timeout");
    assert_eq!(
        evaluate(&control, json!({"command":"walk","terminal":true}))["result"],
        "satisfied"
    );
    control
        .complete("walk", json!({"result":"arrived"}))
        .unwrap();
    assert_eq!(
        completed("arrived")["matches"][0]["command"]["completion_pending"],
        false
    );
    assert_eq!(completed("arrived")["result"], "satisfied");
    assert_eq!(completed("blocked")["result"], "impossible");
    assert_eq!(
        evaluate(&control, json!({"command":"walk","completed":true}))["result"],
        "satisfied"
    );
}

#[test]
fn a5_completion_requires_both_terminal_and_cleared_pending_flag() {
    let control = control(2, 8);
    admit(&control, "walk");
    let completed = || {
        evaluate(
            &control,
            json!({"command":"walk","completed":true,"result":"arrived"}),
        )
    };
    {
        let mut journal = control.journal();
        let receipt = Arc::make_mut(&mut journal.entries.get_mut("walk").unwrap().receipt);
        receipt.completion = Some(json!({"result":"arrived"}));
        receipt.completion_pending = Some(false);
    }
    assert_eq!(completed()["result"], "timeout");
    {
        let mut journal = control.journal();
        let receipt = Arc::make_mut(&mut journal.entries.get_mut("walk").unwrap().receipt);
        receipt.terminal = true;
        receipt.completion_pending = None;
    }
    assert_eq!(completed()["result"], "impossible");
}

#[test]
fn a5_event_cursors_are_exclusive_and_matches_chain_in_order() {
    let control = control(2, 4);
    control.publish_event(json!({"kind":"zone","name":"qeynos2","extra":3}));
    control.publish_event(json!({"kind":"zone","name":"qeynos","extra":4}));
    control.publish_event(json!({"kind":"zone","name":"qeynos2","extra":5}));
    let matcher = |after| {
        evaluate(
            &control,
            json!({"event":{"kind":"zone","name":"qeynos2"},"after":after}),
        )
    };
    let first = matcher("session:0");
    assert_eq!(
        first["matches"],
        json!([{"path":"","event":{"kind":"zone","name":"qeynos2","extra":3},"cursor":"session:1"}])
    );
    assert_eq!(first["cursor"], "session:3");
    assert_eq!(matcher("session:1")["matches"][0]["cursor"], "session:3");
    assert_eq!(matcher("session:3")["result"], "timeout");
    assert_eq!(matcher("other:0")["result"], "impossible");
    assert_eq!(
        evaluate(
            &control,
            json!({"event":{"kind":"zone","nested":{"name":"qeynos2"}},"after":"session:0"})
        )["result"],
        "timeout"
    );
    control.publish_event(json!({"kind":"zone","nested":{"name":"qeynos2","extra":1}}));
    assert_eq!(
        evaluate(
            &control,
            json!({"event":{"kind":"zone","nested":{"name":"qeynos2"}},"after":"session:0"})
        )["result"],
        "timeout"
    );
}

#[test]
fn a5_gap_names_the_lost_cursor_even_if_a_retained_event_matches() {
    let control = control(2, 2);
    for _ in 0..3 {
        control.publish_event(json!({"kind":"hit"}));
    }
    let gap = evaluate(
        &control,
        json!({"event":{"kind":"hit"},"after":"session:0"}),
    );
    assert_eq!(gap["result"], "gap");
    assert_eq!(gap["gap_after"], "session:0");
    assert_eq!(gap["cursor"], "session:3");
    assert_eq!(gap["matches"], json!([]));
    let readable = evaluate(
        &control,
        json!({"event":{"kind":"hit"},"after":"session:1"}),
    );
    assert_eq!(readable["result"], "satisfied");
    assert_eq!(readable["matches"][0]["cursor"], "session:2");
}

#[test]
fn a5_composite_outcome_precedence_and_match_paths() {
    let control = control(2, 2);
    for _ in 0..3 {
        control.publish_event(json!({"kind":"yes"}));
    }
    let gap = json!({"event":{"kind":"yes"},"after":"session:0"});
    let yes = json!({"event":{"kind":"yes"},"after":"session:1"});
    let pending = json!({"event":{"kind":"no"},"after":"session:3"});
    let impossible = json!({"command":"none","terminal":true});
    for (kind, children, expected) in [
        ("all", vec![yes.clone(), yes.clone()], "satisfied"),
        ("all", vec![yes.clone(), pending.clone()], "timeout"),
        ("all", vec![pending.clone(), gap.clone()], "gap"),
        ("all", vec![gap.clone(), impossible.clone()], "impossible"),
        ("all", vec![impossible.clone(), gap.clone()], "impossible"),
        (
            "any",
            vec![impossible.clone(), impossible.clone()],
            "impossible",
        ),
        ("any", vec![gap.clone(), impossible], "gap"),
        ("any", vec![gap.clone(), pending.clone()], "timeout"),
        ("any", vec![pending, yes.clone(), gap], "satisfied"),
    ] {
        assert_eq!(
            evaluate(&control, json!({(kind):children}))["result"],
            expected,
            "{children:?}"
        );
    }
    let found = evaluate(&control, json!({"all":[{"any":[yes.clone()]},yes]}));
    assert_eq!(found["matches"][0]["path"], "/all/0/any/0");
    assert_eq!(found["matches"][1]["path"], "/all/1");
}

#[tokio::test(start_paused = true)]
async fn a5_http_errors_and_timeout_bounds() {
    let control = control(2, 8);
    let valid = json!({"state":{"pointer":"/phase","eq":"ready"}});
    for timeout_ms in [1, 30_000] {
        let (code, result) = wait(control.clone(), valid.clone(), timeout_ms).await;
        assert_eq!(
            (code, &result["result"]),
            (StatusCode::OK, &json!("satisfied"))
        );
        assert_eq!(result["state"]["clock_ms"], result["at_ms"]);
        assert_eq!(result["state"]["event_cursor"], result["cursor"]);
        assert_eq!(result["detail"], Value::Null);
    }
    for body in [
        json!({"timeout_ms":0,"until":valid}),
        json!({"timeout_ms":30_001,"until":valid}),
        json!({"timeout_ms":1.5,"until":valid}),
        json!({"until":valid}),
        json!({"timeout_ms":1,"until":valid,"session":"session"}),
        json!({"timeout_ms":1,"until":{"any":[valid,{"event":{"kind":"yes"},"after":"session:1"}]}}),
    ] {
        assert_eq!(
            http(control.clone(), body, true).await,
            (
                StatusCode::BAD_REQUEST,
                json!({"error":"invalid_predicate"})
            )
        );
    }
    assert_eq!(
        http(control, json!({"until":valid,"timeout_ms":1}), false).await,
        (StatusCode::UNAUTHORIZED, json!({"error":"unauthorized"}))
    );
}

#[tokio::test]
async fn a5_full_predicate_tree_fits_the_route_body_limit() {
    let control = control(2, 8);
    let leaf = json!({"state":{"pointer":format!("/{}", "q".repeat(128)),"exists":false}});
    let depth_one = maximal_predicate(leaf);
    assert!(depth_one.to_string().len() > 16 * 1024);
    let (code, reply) = wait(control, depth_one, 100).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(reply["result"], "satisfied");
}

#[tokio::test(start_paused = true)]
async fn a5_new_events_and_state_publications_wake_pending_waits() {
    let control = control(2, 8);
    control.publish_event(json!({"kind":"ready"}));
    let event = tokio::spawn(wait(
        control.clone(),
        json!({"event":{"kind":"ready"}}),
        1000,
    ));
    let state = tokio::spawn(wait(
        control.clone(),
        json!({"state":{"pointer":"/phase","eq":"zoned"}}),
        1000,
    ));
    let completed = tokio::spawn({
        admit(&control, "goto");
        control
            .publish_outcome_owing(
                "goto",
                CommandStatus::AppliedLocal,
                Some(json!({"kind":"test"})),
            )
            .unwrap();
        wait(
            control.clone(),
            json!({"command":"goto","completed":true,"result":"arrived"}),
            1000,
        )
    });
    tokio::task::yield_now().await;
    assert!(!event.is_finished());
    assert!(!state.is_finished());
    assert!(!completed.is_finished());
    control.publish_state(2, json!({"phase":"zoned"})).unwrap();
    tokio::task::yield_now().await;
    assert!(state.is_finished());
    assert!(!event.is_finished());
    let cursor = control.publish_event(json!({"kind":"ready"}));
    control
        .complete("goto", json!({"result":"arrived"}))
        .unwrap();
    tokio::task::yield_now().await;
    assert_eq!(event.await.unwrap().1["matches"][0]["cursor"], cursor);
    assert_eq!(state.await.unwrap().1["state"]["zone_epoch"], 2);
    assert_eq!(completed.await.unwrap().1["result"], "satisfied");
}

#[tokio::test(start_paused = true)]
async fn a5_publications_do_not_extend_the_deadline() {
    let control = control(2, 8);
    let waiter = tokio::spawn(wait(
        control.clone(),
        json!({"state":{"pointer":"/phase","eq":"other"}}),
        100,
    ));
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(80)).await;
    control.publish_state(2, json!({"phase":"zoned"})).unwrap();
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished());
    tokio::time::advance(Duration::from_millis(20)).await;
    tokio::task::yield_now().await;
    assert!(waiter.is_finished());
    let (code, reply) = waiter.await.unwrap();
    assert_eq!(code, StatusCode::OK);
    assert_eq!(reply["result"], "timeout");
    assert_eq!(reply["state"]["phase"], "zoned");
}

#[tokio::test]
async fn a5_malformed_json_and_gap_use_the_wait_response_contract() {
    let control = control(2, 1);
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v2/player/wait")
        .header("content-type", "application/json")
        .header("authorization", "Bearer token")
        .body(Body::from("{"))
        .unwrap();
    let response = control.router().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap(),
        json!({"error":"invalid_predicate"})
    );

    control.publish_event(json!({"kind":"hit"}));
    control.publish_event(json!({"kind":"hit"}));
    let (code, reply) = wait(
        control.clone(),
        json!({"event":{"kind":"hit"},"after":"session:0"}),
        100,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(reply["result"], "gap");
    assert_eq!(reply["gap_after"], "session:0");
    let (code, reply) = wait(control, json!({"command":"missing","terminal":true}), 100).await;
    assert_eq!(code, StatusCode::OK);
    assert_eq!(reply["result"], "impossible");
}

async fn assert_pending<F: std::future::Future>(mut future: std::pin::Pin<&mut F>) {
    std::future::poll_fn(|cx| {
        assert!(future.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
}

fn maximal_predicate(leaf: Value) -> Value {
    let full = json!({"all":vec![leaf.clone(); 16]});
    let almost = json!({"all":vec![leaf; 15]});
    let mut groups = vec![full.clone(); 13];
    groups.push(almost);
    // root 1 + (1 + 16 * 17) + (1 + 13 * 17 + 16) = 512.
    json!({"all":[{"all":vec![full; 16]}, {"all":groups}]})
}

#[test]
fn a5_rejects_empty_composites() {
    assert!(parse(json!({"all":[]})).is_none());
    assert!(parse(json!({"any":[]})).is_none());
}

#[test]
fn a5_rejects_empty_status() {
    assert!(parse(json!({"command":"x","status":[]})).is_none());
}

#[test]
fn a5_enforces_node_budget() {
    let leaf = json!({"state":{"pointer":"/ready","exists":true}});
    let mut tree = maximal_predicate(leaf.clone());
    assert!(parse(tree.clone()).is_some());
    tree["all"][1]["all"][13]["all"]
        .as_array_mut()
        .unwrap()
        .push(leaf);
    assert!(parse(tree).is_none());
}

#[test]
fn a5_caps_pointer_bytes() {
    let make = |pointer| json!({"state":{"pointer":pointer,"exists":true}});
    assert!(parse(make(format!("/{}a", "é".repeat(255)))).is_some());
    assert!(parse(make(format!("/{}", "é".repeat(256)))).is_none());
}

#[test]
fn a5_state_equality_compares_numbers_by_value() {
    assert!(state(
        json!({"pointer":"/heading","eq":90}),
        Some(&json!(90.0))
    ));
    assert!(!state(
        json!({"pointer":"/heading","ne":90}),
        Some(&json!(90.0))
    ));
    assert!(!state(
        json!({"pointer":"/heading","eq":[90]}),
        Some(&json!([90.001]))
    ));
    assert!(state(
        json!({"pointer":"/heading","eq":[90]}),
        Some(&json!([90.0]))
    ));
}

#[tokio::test(start_paused = true)]
async fn a5_replays_a_state_that_arrived_and_disappeared_before_poll() {
    let control = control(2, 8);
    let waiter = wait(
        control.clone(),
        json!({"state":{"pointer":"/phase","eq":"fleeting"}}),
        100,
    );
    tokio::pin!(waiter);
    assert_pending(waiter.as_mut()).await;
    control
        .publish_state(1, json!({"phase":"fleeting"}))
        .unwrap();
    control
        .publish_state(1, json!({"phase":"not_ready"}))
        .unwrap();
    let (_, response) = waiter.await;
    assert_eq!(response["result"], "satisfied");
    assert_eq!(response["state"]["phase"], "fleeting");
    assert_eq!(response["state"]["revision"], 2);
}

#[tokio::test(start_paused = true)]
async fn a5_does_not_satisfy_from_a_publication_after_the_deadline() {
    let control = control(2, 8);
    let waiter = wait(
        control.clone(),
        json!({"state":{"pointer":"/phase","eq":"late"}}),
        100,
    );
    tokio::pin!(waiter);
    assert_pending(waiter.as_mut()).await;
    tokio::time::advance(Duration::from_millis(101)).await;
    control.publish_state(1, json!({"phase":"late"})).unwrap();
    let (_, response) = waiter.await;
    assert_eq!(response["result"], "timeout");
    assert_eq!(response["state"]["phase"], "ready");
}

#[tokio::test(start_paused = true)]
async fn a5_publication_overrun_reports_where_replay_stopped() {
    let control = control(2, 8);
    let waiter = wait(
        control.clone(),
        json!({"state":{"pointer":"/phase","eq":"fleeting"}}),
        100,
    );
    tokio::pin!(waiter);
    assert_pending(waiter.as_mut()).await;
    control
        .publish_state(1, json!({"phase":"fleeting"}))
        .unwrap();
    for _ in 0..PUBLICATION_HISTORY {
        control
            .publish_state(1, json!({"phase":"overwritten"}))
            .unwrap();
    }
    let (_, response) = waiter.await;
    assert_eq!(response["result"], "gap");
    assert_eq!(response["gap_after_revision"], 1);
    assert_eq!(response["gap_after"], "session:0");
}

#[tokio::test]
async fn a5_captures_event_boundary_before_reading_the_body() {
    let control = control(2, 8);
    let (started, body_started) = tokio::sync::oneshot::channel();
    let (finish, body) = tokio::sync::oneshot::channel::<String>();
    let request = Request::builder()
        .method(Method::POST)
        .uri("/v2/player/wait")
        .header("content-type", "application/json")
        .header("authorization", "Bearer token")
        .body(Body::from_stream(futures_util::stream::once(async move {
            started.send(()).unwrap();
            body.await
        })))
        .unwrap();
    let pending = tokio::spawn(control.router().oneshot(request));
    body_started.await.unwrap();
    let cursor = control.publish_event(json!({"kind":"during_body"}));
    finish
        .send(json!({"timeout_ms":100,"until":{"event":{"kind":"during_body"}}}).to_string())
        .unwrap();
    let response = pending.await.unwrap().unwrap();
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    let response: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(response["result"], "satisfied");
    assert_eq!(response["matches"][0]["cursor"], cursor);
}

#[tokio::test(start_paused = true)]
async fn a5_caps_concurrent_waits_and_releases_cancelled_slots() {
    let control = control(2, 8);
    let mut waits = (0..16)
        .map(|_| {
            Box::pin(wait(
                control.clone(),
                json!({"event":{"kind":"pending"}}),
                100,
            ))
        })
        .collect::<Vec<_>>();
    for waiter in &mut waits {
        assert_pending(waiter.as_mut()).await;
    }
    assert_eq!(
        wait(control.clone(), json!({"event":{"kind":"last"}}), 100).await,
        (
            StatusCode::TOO_MANY_REQUESTS,
            json!({"error":"wait_limit_reached"})
        )
    );
    waits.pop();
    let last = wait(
        control.clone(),
        json!({"state":{"pointer":"/phase","eq":"ready"}}),
        100,
    )
    .await;
    assert_eq!(last.1["result"], "satisfied");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a5_sixteen_maximal_waits_leave_host_publication_under_five_ms() {
    use std::sync::mpsc;
    let control = control(2, 32_768);
    for _ in 0..32_768 {
        control.publish_event(json!({"kind":"hit","name":"retained"}));
    }
    let (entered, entered_rx) = mpsc::sync_channel(1);
    let (release, release_rx) = mpsc::sync_channel(1);
    let entered = std::sync::Mutex::new(Some((entered, release_rx)));
    let shared = Arc::downgrade(&control.shared);
    *control.shared.wait_probe.lock().unwrap() = Some(Arc::new(move || {
        if shared.upgrade().unwrap().wait_slots.available_permits() != 0 {
            return;
        }
        let channels = entered.lock().unwrap().take();
        if let Some((entered, release)) = channels {
            entered.send(()).unwrap();
            // Fault injection can hold this check inside the journal lock. Always release
            // the waiter eventually so that the publication latency assertion reports it.
            let _ = release.recv_timeout(Duration::from_millis(70));
        }
    }));

    let until = maximal_predicate(json!({
        "event":{"kind":"hit","name":"unmatched"}, "after":"session:0"
    }));
    let mut waits = tokio::task::JoinSet::new();
    for _ in 0..WAIT_LIMIT {
        waits.spawn(wait(control.clone(), until.clone(), 30_000));
    }
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("all waits active during a retained-event scan");
    let start = std::time::Instant::now();
    control
        .publish_state(1, json!({"phase":"host_kept_ticking"}))
        .unwrap();
    let elapsed = start.elapsed();
    println!("publish_state with 16 maximal waits: {elapsed:?}");
    let _ = release.send(());
    waits.shutdown().await;
    assert!(
        elapsed < Duration::from_millis(5),
        "host publication took {elapsed:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a5_replays_receipts_and_state_from_the_same_publication() {
    let control = control(2, 8);
    admit(&control, "walk");
    let waiter = wait(
        control.clone(),
        json!({"all":[
            {"command":"walk","status":["accepted"]},
            {"state":{"pointer":"/phase","eq":"fleeting"}}
        ]}),
        100,
    );
    tokio::pin!(waiter);
    assert_pending(waiter.as_mut()).await;
    control
        .publish_state(1, json!({"phase":"fleeting"}))
        .unwrap();
    settle(&control, "walk");
    let (_, response) = waiter.await;
    assert_eq!(response["result"], "satisfied");
    assert_eq!(response["matches"][0]["command"]["status"], "accepted");
    assert_eq!(response["state"]["phase"], "fleeting");
}

fn raw_wait(body: impl Into<Body>) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/v2/player/wait")
        .header("content-type", "application/json")
        .header("authorization", "Bearer token")
        .body(body.into())
        .unwrap()
}

#[tokio::test]
async fn a5_body_limit_is_exactly_two_mib() {
    let control = control(2, 8);
    let mut body =
        r#"{"timeout_ms":100,"until":{"state":{"pointer":"/phase","eq":"ready"}}}"#.to_owned();
    body.extend(std::iter::repeat_n(' ', 2 * 1024 * 1024 - body.len()));
    for (suffix, expected) in [("", StatusCode::OK), (" ", StatusCode::BAD_REQUEST)] {
        let reply = control
            .router()
            .oneshot(raw_wait(format!("{body}{suffix}")))
            .await
            .unwrap();
        assert_eq!(reply.status(), expected);
    }
}

#[tokio::test]
async fn a5_wait_and_within_require_object_shapes() {
    let control = control(2, 8);
    for body in [
        json!([100, {"state":{"pointer":"/phase","eq":"ready"}}]),
        json!({"timeout_ms":100,"until":{"state":{"pointer":"/point","within":[[3,4],0]}}}),
    ] {
        assert_eq!(
            http(control.clone(), body, true).await,
            (
                StatusCode::BAD_REQUEST,
                json!({"error":"invalid_predicate"})
            )
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a5_drains_only_publications_before_the_deadline() {
    let control = control(2, 8);
    let mut waiter = Box::pin(wait(
        control.clone(),
        json!({"state":{"pointer":"/phase","eq":"fleeting"}}),
        100,
    ));
    assert_pending(waiter.as_mut()).await;
    tokio::time::advance(Duration::from_millis(99)).await;
    control
        .publish_state(1, json!({"phase":"fleeting"}))
        .unwrap();
    tokio::time::advance(Duration::from_millis(2)).await;
    control.publish_state(1, json!({"phase":"late"})).unwrap();
    let (_, reply) = waiter.await;
    assert_eq!(reply["result"], "satisfied");
    assert_eq!(reply["state"]["phase"], "fleeting");
}

#[tokio::test(start_paused = true)]
async fn a5_matched_event_survives_buffer_rollover() {
    let control = control(2, 2);
    let predicate = json!({"all":[
        {"event":{"kind":"hit"}},
        {"state":{"pointer":"/phase","eq":"done"}}
    ]});
    let mut waiter = Box::pin(wait(control.clone(), predicate, 100));
    assert_pending(waiter.as_mut()).await;
    let cursor = control.publish_event(json!({"kind":"hit"}));
    for _ in 0..8 {
        control.publish_event(json!({"kind":"noise"}));
    }
    control.publish_state(1, json!({"phase":"done"})).unwrap();
    let (_, reply) = waiter.await;
    assert_eq!(reply["result"], "satisfied");
    assert_eq!(reply["matches"][0]["cursor"], cursor);
}

#[tokio::test(start_paused = true)]
async fn a5_pending_event_that_keeps_up_survives_buffer_rollover() {
    let control = control(2, 2);
    let mut waiter = Box::pin(wait(control.clone(), json!({"event":{"kind":"hit"}}), 100));
    assert_pending(waiter.as_mut()).await;
    for _ in 0..8 {
        control.publish_event(json!({"kind":"noise"}));
    }
    let cursor = control.publish_event(json!({"kind":"hit"}));
    let (_, reply) = waiter.await;
    assert_eq!(reply["result"], "satisfied");
    assert_eq!(reply["matches"][0]["cursor"], cursor);
}

#[tokio::test(start_paused = true)]
async fn a5_seed_overrun_uses_composite_precedence_and_names_a_lost_event() {
    for (until, result) in [
        (
            json!({"any":[{"state":{"pointer":"/phase","eq":"ready"}},
                       {"event":{"kind":"missing"},"after":"session:0"}]}),
            "satisfied",
        ),
        (
            json!({"event":{"kind":"missing"},"after":"session:0"}),
            "gap",
        ),
    ] {
        let control = control(2, 257);
        for _ in 0..257 {
            control.publish_event(json!({"kind":"retained"}));
        }
        let mut waiter = Box::pin(wait(control.clone(), until, 100));
        assert_pending(waiter.as_mut()).await;
        for _ in 0..257 {
            control.publish_event(json!({"kind":"overwrote"}));
        }
        let (_, reply) = waiter.await;
        assert_eq!(reply["result"], result, "{reply}");
        if result == "gap" {
            assert_eq!(reply["gap_after"], "session:256");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a5_seed_scan_stops_at_the_deadline() {
    let control = control(2, 1024);
    for _ in 0..1023 {
        control.publish_event(json!({"kind":"not_yet"}));
    }
    control.publish_event(json!({"kind":"match"}));
    let mut waiter = Box::pin(wait(
        control,
        json!({"event":{"kind":"match"},"after":"session:0"}),
        10,
    ));
    assert_pending(waiter.as_mut()).await;
    tokio::time::advance(Duration::from_millis(11)).await;
    assert_eq!(waiter.await.1["result"], "timeout");
}

#[tokio::test(start_paused = true)]
async fn a5_coalescing_keeps_transient_relevant_states() {
    let control = control(2, 8);
    let mut waiter = Box::pin(wait(
        control.clone(),
        json!({"state":{"pointer":"/phase","eq":"fleeting"}}),
        100,
    ));
    assert_pending(waiter.as_mut()).await;
    for _ in 0..64 {
        control.publish_event(json!({"kind":"irrelevant"}));
    }
    control
        .publish_state(1, json!({"phase":"fleeting"}))
        .unwrap();
    for _ in 0..64 {
        control.publish_event(json!({"kind":"irrelevant"}));
    }
    control.publish_state(1, json!({"phase":"gone"})).unwrap();
    assert_eq!(waiter.await.1["result"], "satisfied");
    // The initial snapshot and the matching state need evaluation. Noise does not.
    assert_eq!(
        control
            .shared
            .wait_evaluations
            .load(std::sync::atomic::Ordering::Relaxed),
        2
    );
}

#[tokio::test(start_paused = true)]
async fn a5_queue_is_literally_512_frames_and_overflow_does_not_wait_for_readers() {
    for (frames, result) in [(512, "satisfied"), (513, "gap")] {
        let control = control(2, 8);
        let mut waiter = Box::pin(wait(
            control.clone(),
            json!({"state":{"pointer":"/phase","eq":"fleeting"}}),
            100,
        ));
        assert_pending(waiter.as_mut()).await;
        control
            .publish_state(1, json!({"phase":"fleeting"}))
            .unwrap();
        for _ in 1..frames {
            let now = std::time::Instant::now();
            control.publish_state(1, json!({"phase":"gone"})).unwrap();
            assert!(now.elapsed() <= Duration::from_millis(5));
        }
        assert_eq!(waiter.await.1["result"], result);
    }
}

#[tokio::test(start_paused = true)]
async fn a5_replay_observes_receipt_eviction() {
    let control = control(1, 8);
    admit(&control, "old");
    settle(&control, "old");
    let mut waiter = Box::pin(wait(
        control.clone(),
        json!({"all":[
            {"command":"old","terminal":true},
            {"state":{"pointer":"/phase","eq":"done"}}
        ]}),
        100,
    ));
    assert_pending(waiter.as_mut()).await;
    admit(&control, "new");
    settle(&control, "new");
    control.publish_state(1, json!({"phase":"done"})).unwrap();
    assert_eq!(waiter.await.1["result"], "impossible");
}

#[tokio::test(start_paused = true)]
async fn a5_zone_epoch_fence_is_a_publication() {
    let control = control(2, 8);
    let mut waiter = Box::pin(wait(
        control.clone(),
        json!({"state":{"pointer":"/zone_epoch","eq":2}}),
        100,
    ));
    assert_pending(waiter.as_mut()).await;
    control.fence_zone(2).unwrap();
    assert_eq!(waiter.await.1["result"], "satisfied");
}

#[tokio::test]
async fn a5_event_numbers_compare_by_value() {
    let control = control(2, 8);
    control.publish_event(json!({"kind":"amount","amount":90.0}));
    let reply = wait(
        control,
        json!({"event":{"kind":"amount","amount":90},"after":"session:0"}),
        100,
    )
    .await;
    assert_eq!(reply.1["result"], "satisfied");
}

fn large_state(tick: u64) -> Value {
    let entities: Vec<_> = (0..256)
        .map(|id| {
            json!({
                "id":id,"name":format!("a_mob{id:03}"),"npc":true,"dead":false,
                "position":[id as f64 * 1.5,2.0,3.0],"distance":id,"heading":12.5,
                "equipment":[0,0,0,0,0,0,0,0,tick],"hp_pct":100,"level":5,"los":true,
                "los_source":"local_native_static_geometry"
            })
        })
        .collect();
    let items: Vec<_> = (0..80)
        .map(|id| {
            json!({
                "slot":id,"item_id":1000+id,"name":format!("Item {id}"),"charges":1,
                "stack":1,"bag":null,"flags":{"lore":false,"nodrop":false},"price":10
            })
        })
        .collect();
    json!({"phase":"ready","padding":"x".repeat(3800),"tick":tick,"nearby":{"entities":entities},"inventory":{"items":items,"revision":tick}})
}

#[tokio::test(start_paused = true)]
async fn a5_history_bounds_retained_bytes_and_releases_idle_history() {
    let control = control(2, 8);
    let state = large_state(0);
    let size = state.to_string().len();
    for _ in 0..600 {
        control.publish_state(1, state.clone()).unwrap();
    }
    assert_eq!(control.journal().wait_history.bytes, 0);
    assert!(control.journal().wait_history.frames.is_empty());

    let mut waiter = Box::pin(wait(
        control.clone(),
        json!({"state":{"pointer":"/phase","eq":"missing"}}),
        100,
    ));
    assert_pending(waiter.as_mut()).await;
    for _ in 0..90 {
        control.publish_state(1, state.clone()).unwrap();
    }
    {
        let journal = control.journal();
        let history = &journal.wait_history;
        println!("serialized state {size} bytes, idle retained 0 bytes, active retained {} bytes across {} frames",
            history.bytes, history.frames.len());
        assert!((1..=32 * 1024 * 1024).contains(&history.bytes));
        assert!(
            history.frames.len() < 90,
            "the byte limit must bind before the frame limit"
        );
    }
    assert_eq!(waiter.await.1["result"], "gap");
    assert_eq!(control.journal().wait_history.bytes, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[ignore = "timed fixture, run serially by scripts/check-headless-crates"]
async fn a5_stress_parse_does_not_delay_a_queued_state_request() {
    let control = control(2, 8);
    control
        .shared
        .wait_inline
        .store(false, std::sync::atomic::Ordering::Relaxed);
    let body = format!(
        r#"{{"timeout_ms":30000,"until":{{"state":{{"pointer":"/unused","eq":[{}0]}}}}}}"#,
        "0,".repeat(1_000_000),
    );
    assert!(body.len() < 2 * 1024 * 1024);
    tokio::spawn(async move {
        let other_router = control.router();
        let other = Request::builder()
            .uri("/v2/player/state")
            .header("authorization", "Bearer token")
            .body(Body::empty())
            .unwrap();
        let started = std::time::Instant::now();
        let queued_state = tokio::spawn(async move {
            let reply = other_router.oneshot(other).await.unwrap();
            assert_eq!(reply.status(), StatusCode::OK);
            started.elapsed()
        });
        let mut waiter = Box::pin(control.router().oneshot(raw_wait(body)));
        assert_pending(waiter.as_mut()).await;
        let elapsed = queued_state.await.unwrap();
        println!("one worker, queued GET while parsing near 2 MiB: {elapsed:?}");
        assert!(elapsed <= Duration::from_millis(5));
    })
    .await
    .unwrap();
}

async fn probe_tcp_and_host(workers: usize) {
    use std::{
        io::{Read, Write},
        sync::atomic::{AtomicBool, Ordering},
    };
    let control = control(2, 32_768);
    control.shared.wait_inline.store(false, Ordering::Relaxed);
    let state = large_state(0);
    let state_size = state.to_string().len();
    assert!((65_000..=75_000).contains(&state_size), "{state_size}");
    // Construct synthetic game data before measurement. The measured host task publishes
    // the snapshots on its 20 ms interval alongside the event producer.
    let publications: Vec<_> = (0..50).map(large_state).collect();
    control.publish_state(1, state.clone()).unwrap();
    for i in 0..32_768 {
        control.publish_event(json!({"kind":"hit","n":i}));
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = control.router();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut until =
        maximal_predicate(json!({"state":{"pointer":"","eq":{"never_a_whole_state":true}}}));
    until["all"][0]["all"][0]["all"][0] = json!({"state":{"pointer":"","eq":control.state()}});
    // Keep the complete comparison pending even if a snapshot happens to equal the first leaf.
    let usual = Bytes::from(json!({"timeout_ms":30000,"until":until}).to_string());
    until["all"][0]["all"][0]["all"][1] =
        json!({"state":{"pointer":"/unused","eq":vec![0; 965_000]}});
    let large = Bytes::from(json!({"timeout_ms":30000,"until":until}).to_string());
    assert!(
        (1_900_000..=2 * 1024 * 1024).contains(&large.len()),
        "{}",
        large.len()
    );
    let mut waits = tokio::task::JoinSet::new();
    for _ in 0..14 {
        let (router, body) = (control.router(), usual.clone());
        waits.spawn(async move { router.oneshot(raw_wait(body)).await.unwrap() });
    }
    tokio::time::timeout(Duration::from_secs(2), async {
        while control.journal().wait_history.readers != 14 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let (measured, measurements) = oneshot::channel();
    let client = std::thread::spawn(move || {
        let mut latency = Vec::new();
        while !stopping.load(Ordering::Acquire) {
            let start = std::time::Instant::now();
            let mut stream = std::net::TcpStream::connect(addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream.write_all(b"GET /v2/player/commands/nope HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer token\r\nconnection: close\r\n\r\n").unwrap();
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
            let mut interval = tokio::time::interval(Duration::from_millis(20));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut late = Vec::new();
            let mut publish = Vec::new();
            for (tick, state) in publications.into_iter().enumerate() {
                let due = interval.tick().await;
                late.push(Instant::now().saturating_duration_since(due));
                for _ in 0..20 {
                    control.publish_event(json!({"kind":"hit","n":tick}));
                }
                let start = std::time::Instant::now();
                control.publish_state(1, state).unwrap();
                publish.push(start.elapsed());
            }
            (late, publish)
        }
    });
    // Exercise heavy body admission while the same runtime drives the host and cheap requests.
    tokio::time::sleep(Duration::from_millis(30)).await;
    for _ in 0..2 {
        let (router, body) = (control.router(), large.clone());
        waits.spawn(async move { router.oneshot(raw_wait(body)).await.unwrap() });
    }
    let (late, publish) = host.await.unwrap();
    let active = control.journal().wait_history.readers;
    stop.store(true, Ordering::Release);
    let latency = measurements.await.unwrap();
    client.join().unwrap();
    waits.shutdown().await;
    server.abort();

    let bound = Duration::from_millis(5);
    let max = |samples: &[Duration]| *samples.iter().max().unwrap();
    println!("{workers} workers, 16 waits, {state_size} B state, 1000 events/s: TCP max {:?} ({} samples), host late max {:?}, publish_state max {:?}",
        max(&latency), latency.len(), max(&late), max(&publish));
    assert_eq!(active, 16, "requests must be pending under load");
    assert!(latency.len() >= 30);
    assert!(max(&latency) <= bound, "cheap TCP request exceeded 5 ms");
    assert!(max(&late) <= bound, "host tick exceeded 5 ms lateness");
    assert!(max(&publish) <= bound, "publish_state exceeded 5 ms");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[ignore = "timed fixture, run serially by scripts/check-headless-crates"]
async fn a5_stress_tcp_and_host_on_one_worker() {
    probe_tcp_and_host(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "timed fixture, run serially by scripts/check-headless-crates"]
async fn a5_stress_tcp_and_host_on_two_workers() {
    probe_tcp_and_host(2).await;
}

#[test]
fn a5_whole_state_comparison_borrows_the_snapshot() {
    let control = control(2, 8);
    control.publish_state(1, large_state(0)).unwrap();
    let snapshot = StateSnapshot::capture(&control.journal(), control.now_ms());
    let expected = snapshot.view("session").into_value();
    STATE_MATERIALIZATIONS.set(0);
    let view = snapshot.view("session");
    assert!(view.matches("", &StateTest::Eq(expected)));
    assert_eq!(STATE_MATERIALIZATIONS.get(), 0);
}

#[tokio::test(start_paused = true)]
async fn a5_seed_rollover_preserves_leaves_that_can_still_read_their_range() {
    let control = control(2, 300);
    for index in 1..=300 {
        let kind = match index {
            1 => "prefix",
            291 => "suffix",
            _ => "old",
        };
        control.publish_event(json!({"kind":kind}));
    }
    let mut waiter = Box::pin(wait(
        control.clone(),
        json!({"all":[
            {"event":{"kind":"prefix"},"after":"session:0"},
            {"event":{"kind":"suffix"},"after":"session:280"}
        ]}),
        100,
    ));
    assert_pending(waiter.as_mut()).await;
    for _ in 0..270 {
        control.publish_event(json!({"kind":"noise"}));
    }
    let (_, reply) = waiter.await;
    assert_eq!(reply["result"], "satisfied");
    assert_eq!(reply["matches"][0]["cursor"], "session:1");
    assert_eq!(reply["matches"][1]["cursor"], "session:291");
}
