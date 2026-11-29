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
    Node::parse(until, 1, 0, "session")
}

fn evaluate(control: &Control, until: Value) -> Value {
    evaluate_wait(control, &parse(until).unwrap(), true).unwrap()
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
        let receipt = &mut journal.entries.get_mut("walk").unwrap().receipt;
        receipt.completion = Some(json!({"result":"arrived"}));
        receipt.completion_pending = Some(false);
    }
    assert_eq!(completed()["result"], "timeout");
    {
        let mut journal = control.journal();
        let receipt = &mut journal.entries.get_mut("walk").unwrap().receipt;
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
        ("all", vec![], "satisfied"),
        ("any", vec![], "impossible"),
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
    let leaf = json!({"state":{"pointer":"/phase","eq":"ready"}});
    let depth_three = json!({"all":vec![leaf; 16]});
    let depth_two = json!({"all":vec![depth_three; 16]});
    let depth_one = json!({"all":vec![depth_two; 16]});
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
    assert!(event.is_finished());
    assert!(completed.is_finished());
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
