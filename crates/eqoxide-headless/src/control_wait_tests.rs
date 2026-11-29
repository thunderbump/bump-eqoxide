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
}

fn parse(until: Value) -> Option<Node> {
    Node::parse(until, 1, 0, "session", &mut { MAX_NODES })
}

fn evaluate(control: &Control, until: Value) -> Value {
    let mut node = parse(until).unwrap();
    let (snapshot, _, commands) = initial_snapshot(control, &node);
    // Unit fixtures never have enough events to require an async yield within the scanner.
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(seed_events(control, &mut node, &snapshot))
        .unwrap();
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
    let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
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
    let mut waits = (0..WAIT_LIMIT)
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
