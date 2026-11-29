use super::{tests::{floor, host_with_wiring}, GameplayLifecycle, Host, Status, Wiring};
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use eqoxide_core::game_state::{make_entity, GameState, InvItem, MerchantItem};
use eqoxide_net::{
    action_loop::ActionLoop,
    packet_telemetry::SessionTrace,
    protocol::*,
    testkit::{try_inventory_send, expire_pending_move, inventory_resync_item, ack_all_reliable, age_attack_candidate, expire_pending_sell, note_inbound_gap, open_inbound_hole, out_of_order_ack_all, drain_gameplay_commands, receive_gameplay_packet, settle_attack_evidence, settle_attack_evidence_now, receive_shop_packet, test_stream_with_peer, LootFixture},
    transport::{with_packet_trace, EqStream},
};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tower::ServiceExt;

struct Session {
    host: Host,
    gs: GameState,
    action_loop: ActionLoop,
    stream: EqStream,
    lifecycle: GameplayLifecycle,
    _peer: UdpSocket,
}

impl Session {
    async fn new() -> Self {
        let wiring = Wiring::new("/unused".into());
        let mut host = host_with_wiring(&wiring);
        let mut gs = GameState::new();
        gs.zone_epoch = host.epoch;
        gs.player_id = 1;
        gs.upsert_entity(make_entity(7, "a rat", 0.0, 0.0, 0.0, true));
        gs.target_id = Some(7);
        gs.inventory_received = true;
        gs.inventory.push(InvItem {
            slot: 23, item_id: 11, name: "bone chips".into(), icon: 0, charges: 1,
            idfile: String::new(), click_spell_id: 0, filename: String::new(),
        });
        gs.merchant_open = Some(8);
        gs.merchant_items.push(MerchantItem { merchant_slot: 2, ..Default::default() });
        gs.upsert_entity(make_entity(8, "merchant", 0.0, 0.0, 0.0, true));
        host.update_knowledge(&gs);
        // Started a minute ago, so fixture ACKs can be dated before a swing.
        let trace = SessionTrace::new(Instant::now() - Duration::from_secs(60));
        host.control = host.control.with_packet_trace(trace.clone());
        let position = host.body.as_ref().unwrap().pos;
        host.control.publish_state(
            host.epoch, json!({"phase":"ready","self":{"position":position}}),
        ).unwrap();
        host.published_position = Some(position);
        host.control.set_ready(true);
        let (stream, _, peer, _) = with_packet_trace(trace.clone(), test_stream_with_peer(wiring.health)).await;
        Self {
            host,
            gs,
            action_loop: ActionLoop::new(wiring.slots),
            stream,
            lifecycle: wiring.lifecycle,
            _peer: peer,
        }
    }

    async fn dispatch(&mut self, id: &str, operation: Value) {
        self.admit(id, operation).await;
        let commands = self.host.control.drain_actions();
        assert_eq!(commands.len(), 1);
        for command in commands {
            self.host.dispatch(command, &self.gs, true, Instant::now()).await;
        }
    }

    async fn retry_at(&mut self, now: Instant) {
        for command in self.host.control.drain_actions() {
            self.host.dispatch(command, &self.gs, true, now).await;
        }
    }

    fn assert_accepted(&self, id: &str) {
        let receipt = self.host.control.command(id).unwrap();
        assert_eq!((receipt.status, receipt.reason, receipt.evidence), (Status::Accepted, None, None));
    }

    /// Admit without dispatching, as when the command waits for the next host tick.
    async fn admit(&mut self, id: &str, operation: Value) {
        assert_eq!(self.put(id, operation).await, StatusCode::ACCEPTED, "{id}: {:?}", self.host.control.command(id));
    }

    async fn put(&self, id: &str, operation: Value) -> StatusCode {
        let response = self.host.control.router().oneshot(
            Request::put(format!("/v2/player/commands/{id}"))
                .header("authorization", "Bearer test-credential")
                .header("content-type", "application/json")
                .body(Body::from(json!({
                    "session": "test-session",
                    "zone_epoch": self.host.epoch,
                    "inventory_revision": self.host.inventory_revision,
                    "merchant_revision": self.host.merchant_revision,
                    "operation": operation,
                }).to_string()))
                .unwrap(),
        ).await.unwrap();
        response.status()
    }

    fn assert_outcome(&self, id: &str, status: Status, reason: &str) {
        let receipt = self.host.control.command(id).unwrap();
        assert_eq!(
            (receipt.status, receipt.reason.as_deref()),
            (status, Some(reason)),
            "{id}: {receipt:?}"
        );
    }

    /// Turn attack on the way a UI toggle does, outside the journal, and put it on the wire, so the
    /// network owner knows attack is on. Setting `gs.auto_attack` alone would not tell it.
    fn engage(&mut self) {
        assert!(self.host.command.request_attack(true));
        self.drain();
        assert!(self.gs.auto_attack);
    }

    fn drain(&mut self) {
        drain_gameplay_commands(
            &mut self.action_loop, &mut self.stream, &mut self.gs, &self.lifecycle,
        );
    }

    async fn packets(&self, query: &str) -> Value {
        let response = self.host.control.router().oneshot(
            Request::get(format!("/v2/player/packets?{query}"))
                .header("authorization", "Bearer test-credential")
                .body(Body::empty())
                .unwrap(),
        ).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn assert_packets(&self, id: &str, expected: &[u16]) {
        let trace = self.packets(&format!("command={id}")).await;
        let opcodes: Vec<_> = trace["packets"].as_array().unwrap().iter().map(|packet| {
            assert_eq!(packet["dir"], "out");
            assert_eq!(packet["command_id"], id);
            packet["opcode"].as_u64().unwrap() as u16
        }).collect();
        assert_eq!(opcodes, expected, "{id}: {trace}");
    }
}

#[tokio::test]
async fn dispatch_distinguishes_missing_distant_and_dead_entities() {
    let mut session = Session::new().await;
    let [x, y, z] = session.host.published_position.unwrap();
    session.gs.upsert_entity(make_entity(9, "distant NPC", x + 501.0, y, z, true));
    let mut corpse = make_entity(10, "NPC corpse", x, y, z, true);
    corpse.dead = true;
    session.gs.upsert_entity(corpse);
    for kind in ["target", "merchant_open"] {
        for (entity_id, reason) in [
            (99, "entity_not_received"),
            (9, "entity_out_of_range"),
            (10, "entity_dead"),
        ] {
            let id = format!("{kind}-{entity_id}");
            session.dispatch(&id, json!({"kind":kind,"entity_id":entity_id})).await;
            session.assert_outcome(&id, Status::Refused, reason);
        }
    }
}

#[tokio::test]
async fn dispatch_refuses_non_lootable_entities_and_attack_without_a_live_npc() {
    let mut session = Session::new().await;
    let [x, y, z] = session.host.published_position.unwrap();
    let mut player_corpse = make_entity(11, "player corpse", x, y, z, false);
    player_corpse.dead = true;
    session.gs.upsert_entity(player_corpse);
    for entity_id in [7, 11] {
        let id = format!("loot-{entity_id}");
        session.dispatch(&id, json!({"kind":"loot","entity_id":entity_id})).await;
        session.assert_outcome(&id, Status::Refused, "entity_not_lootable");
    }

    session.gs.target_id = Some(11);
    session.dispatch("attack", json!({"kind":"attack","lease_ms":1000})).await;
    session.assert_outcome("attack", Status::Refused, "no_live_npc_target_in_range");
}

#[tokio::test]
async fn loot_dispatch_distinguishes_missing_and_distant_corpses() {
    let mut session = Session::new().await;
    let [x, y, z] = session.host.published_position.unwrap();
    let mut corpse = make_entity(9, "NPC corpse", x + 21.0, y, z, true);
    corpse.dead = true;
    session.gs.upsert_entity(corpse);

    session.dispatch("loot-missing", json!({"kind":"loot","entity_id":99})).await;
    session.assert_outcome("loot-missing", Status::Refused, "entity_not_received");
    session.dispatch("loot-distant", json!({"kind":"loot","entity_id":9})).await;
    session.assert_outcome("loot-distant", Status::Refused, "entity_out_of_range");
}

#[tokio::test]
async fn dispatch_distinguishes_transaction_preconditions() {
    let mut session = Session::new().await;
    for (id, operation, reason) in [
        ("move-empty", json!({"kind":"inventory_move","from_slot":24,"to_slot":25,"quantity":1}), "item_not_in_slot"),
        ("sell-empty", json!({"kind":"sell","slot":24,"quantity":1}), "item_not_in_slot"),
        ("sell-stack", json!({"kind":"sell","slot":23,"quantity":2}), "quantity_exceeds_stack"),
        ("buy-missing", json!({"kind":"buy","slot":3,"quantity":1}), "catalog_slot_not_received"),
    ] {
        session.dispatch(id, operation).await;
        session.assert_outcome(id, Status::Refused, reason);
    }
    session.gs.merchant_open = None;
    session.dispatch("sell-closed", json!({"kind":"sell","slot":23,"quantity":1})).await;
    session.assert_outcome("sell-closed", Status::Refused, "merchant_closed");
}

#[tokio::test]
async fn invalid_inventory_move_is_refused_before_dispatch() {
    let mut session = Session::new().await;
    // A valid live command makes this a check of admission order as well.
    session.admit("other", json!({"kind":"sit"})).await;
    for (id, from_slot, to_slot, quantity) in [
        ("move-stack", 23, 24, 2),
        ("move-from", 33, 24, 1),
        ("move-to", 23, 33, 1),
    ] {
        let operation = json!({"kind":"inventory_move","from_slot":from_slot,
            "to_slot":to_slot,"quantity":quantity});
        assert_eq!(session.put(id, operation).await, StatusCode::CONFLICT);
        session.assert_outcome(id, Status::Refused, "invalid_operation");
        let receipt = session.host.control.command(id).unwrap();
        assert_eq!(receipt.detail.as_deref(), Some("inventory_move requires quantity 1 and slots in [0,32]"));
    }
    assert_eq!(session.host.control.drain_actions().len(), 1);
}

#[tokio::test]
async fn dispatch_fences_stale_epoch_before_readiness() {
    let mut session = Session::new().await;
    for (id, same_epoch, reason) in [
        ("not-ready", true, "not_ready"),
        ("old-zone", false, "stale_zone_epoch_before_dispatch"),
    ] {
        session.admit(id, json!({"kind":"sit"})).await;
        let command = session.host.control.drain_actions().pop().unwrap();
        if !same_epoch {
            session.host.epoch += 1;
        }
        session.host.dispatch(command, &session.gs, false, Instant::now()).await;
        session.assert_outcome(id, Status::Refused, reason);
    }
}

#[tokio::test]
async fn dispatch_receipts_report_missing_protocol_receipt() {
    let mut session = Session::new().await;
    session.dispatch("target", json!({"kind":"target","entity_id":7})).await;
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("target", Status::Unknown, "no_server_receipt_in_protocol");

    session.dispatch("camp", json!({"kind":"camp"})).await;
    session.assert_accepted("camp");
    session.drain();
    session.host.update_knowledge(&session.gs);
    let camp = session.host.control.command("camp").unwrap();
    assert_eq!(camp.status, Status::Sent, "{camp:?}");
    assert_eq!(camp.evidence.unwrap()["packets"].as_array().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn awaited_buy_times_out_without_server_evidence() {
    let mut session = Session::new().await;
    let started = tokio::time::Instant::now();
    session.dispatch("buy-timeout", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    assert!(started.elapsed() >= Duration::from_secs(8));
    session.assert_outcome("buy-timeout", Status::Unknown, "no_server_evidence_within_window");
}

#[tokio::test(start_paused = true)]
async fn unanswered_merchant_open_and_buy_report_elapsed_network_deadline() {
    let mut open = Session::new().await;
    let mut buy = Session::new().await;
    open.dispatch("open", json!({"kind":"merchant_open","entity_id":8})).await;
    buy.dispatch("buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
    open.drain();
    buy.drain();
    open.assert_packets("open", &[OP_SHOP_REQUEST]).await;
    buy.assert_packets("buy", &[OP_SHOP_REQUEST, OP_SHOP_PLAYER_BUY]).await;

    // The network reaper uses wall time. Keep the host clock paused so its eight-second timeout
    // cannot satisfy these assertions when the network fails to report its six-second reap.
    let started = tokio::time::Instant::now();
    std::thread::sleep(Duration::from_millis(6200));
    open.drain();
    buy.drain();
    let mut outcomes = Vec::new();
    for (session, id) in [(&mut open, "open"), (&mut buy, "buy")] {
        let completion = session.host.completions.1.recv().await.unwrap();
        session.host.apply_completion(completion);
        let receipt = session.host.control.command(id).unwrap();
        outcomes.push((receipt.status, receipt.reason));
    }
    assert_eq!(started.elapsed(), Duration::ZERO);
    assert_eq!(outcomes, vec![
        (Status::Unknown, Some("no_server_evidence_within_window".into())),
        (Status::Unknown, Some("no_server_evidence_within_window".into())),
    ]);
}

#[tokio::test(start_paused = true)]
async fn reaped_merchant_open_reports_tracking_lost() {
    let mut session = Session::new().await;
    let started = tokio::time::Instant::now();
    session.dispatch("open", json!({"kind":"merchant_open","entity_id":8})).await;
    session.drain();
    session.assert_packets("open", &[OP_SHOP_REQUEST]).await;
    session.action_loop.reap_pending_open();
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    assert_eq!(started.elapsed(), Duration::ZERO);
    session.assert_outcome("open", Status::Unknown, "tracking_lost");
}

#[tokio::test(start_paused = true)]
async fn dropped_merchant_open_sender_reports_tracking_lost() {
    let mut session = Session::new().await;
    session.dispatch("open", json!({"kind":"merchant_open","entity_id":8})).await;
    session.drain();
    session.assert_packets("open", &[OP_SHOP_REQUEST]).await;
    drop(session.action_loop);
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    let receipt = session.host.control.command("open").unwrap();
    assert_eq!((receipt.status, receipt.reason.as_deref()), (Status::Unknown, Some("tracking_lost")));
}

#[tokio::test]
async fn target_despawned_before_drain_reports_entity_not_received() {
    let mut session = Session::new().await;
    session.dispatch("target", json!({"kind":"target","entity_id":7})).await;
    session.gs.remove_entity(7);
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("target", Status::Refused, "entity_not_received");
    session.assert_packets("target", &[]).await;
}

#[tokio::test]
async fn stale_network_epoch_refuses_target_without_sending_packets() {
    let mut session = Session::new().await;
    session.dispatch("target", json!({"kind":"target","entity_id":7})).await;
    session.gs.zone_epoch += 1;
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("target", Status::Refused, "stale_zone_epoch_before_dispatch");
    session.assert_packets("target", &[]).await;
}

#[tokio::test]
async fn inventory_item_removed_before_drain_reports_item_not_in_slot() {
    let mut session = Session::new().await;
    session.dispatch("move", json!({"kind":"inventory_move","from_slot":23,"to_slot":24,"quantity":1})).await;
    session.gs.inventory.clear();
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("move", Status::Refused, "item_not_in_slot");
    session.assert_packets("move", &[]).await;
}

/// Removing the generic dispatch tag or either target-drain tag loses a row for this command.
#[tokio::test]
async fn target_owns_target_and_consider_packets() {
    let mut session = Session::new().await;
    session.dispatch("target", json!({"kind":"target","entity_id":7})).await;
    session.drain();
    session.assert_packets("target", &[OP_TARGET_MOUSE, OP_CONSIDER]).await;
}

/// Passing no ID from the attack drain makes the filtered page empty.
#[tokio::test]
async fn attack_owns_auto_attack_packet() {
    let mut session = Session::new().await;
    session.dispatch("attack", json!({"kind":"attack","lease_ms":1000})).await;
    session.drain();
    session.assert_packets("attack", &[OP_AUTO_ATTACK]).await;
}

/// Dropping either the safety-off tag or the sit tag loses one of these two rows.
#[tokio::test]
async fn sit_owns_attack_off_and_appearance_packets() {
    let mut session = Session::new().await;
    session.engage();
    session.dispatch("sit", json!({"kind":"sit"})).await;
    session.drain();
    session.assert_packets("sit", &[OP_AUTO_ATTACK, OP_SPAWN_APPEARANCE]).await;
}

/// A real client's sit sends no attack-off when attack is off; sending one regardless turns this red.
#[tokio::test]
async fn sit_with_attack_off_sends_only_appearance() {
    let mut session = Session::new().await;
    session.dispatch("sit", json!({"kind":"sit"})).await;
    session.drain();
    session.assert_packets("sit", &[OP_SPAWN_APPEARANCE]).await;
}

/// Queuing attack-off before reserving the busy sit slot emits a packet for a refused command.
#[tokio::test]
async fn refused_sit_owns_no_packets() {
    let mut session = Session::new().await;
    session.engage();
    session.gs.sitting = true;
    // Occupy the slot independently of the journal's one-command admission rule.
    assert!(session.host.command.request_sit(false));
    session.dispatch("sit", json!({"kind":"sit"})).await;
    session.assert_accepted("sit");
    session.retry_at(Instant::now() + Duration::from_secs(2)).await;
    session.assert_outcome("sit", Status::Refused, "network_mailbox_busy");
    session.drain();
    session.assert_packets("sit", &[]).await;
    assert!(!session.gs.sitting, "the original stand request should drain");
    assert!(session.gs.auto_attack, "a refused sit must leave the attack mailbox alone");
}

/// Passing no ID to the channel-message send makes the filtered page empty.
#[tokio::test]
async fn say_owns_channel_message_packet() {
    let mut session = Session::new().await;
    session.dispatch("say", json!({"kind":"say","text":"hello"})).await;
    session.drain();
    session.assert_packets("say", &[OP_CHANNEL_MESSAGE]).await;
}

/// Passing no sell ID to either merchant send loses that row from the command page.
#[tokio::test]
async fn sell_owns_shop_request_and_sell_packets() {
    let mut session = Session::new().await;
    session.dispatch("sell", json!({"kind":"sell","slot":23,"quantity":1})).await;
    session.drain();
    session.assert_packets("sell", &[OP_SHOP_REQUEST, OP_SHOP_PLAYER_SELL]).await;
}

/// Removing the awaited-buy dispatch tag or passing None to send_shop_buy loses the pair.
#[tokio::test]
async fn awaited_buy_owns_shop_request_and_buy_packets() {
    let mut session = Session::new().await;
    session.dispatch("buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    session.assert_packets("buy", &[OP_SHOP_REQUEST, OP_SHOP_PLAYER_BUY]).await;
}

/// Dropping the awaited-open tag makes an open disappear from the command page.
#[tokio::test]
async fn awaited_open_owns_shop_request_packet() {
    let mut session = Session::new().await;
    session.dispatch("open", json!({"kind":"merchant_open","entity_id":8})).await;
    session.drain();
    session.assert_packets("open", &[OP_SHOP_REQUEST]).await;
}

/// Passing None to either the camp mailbox write or halt loses camp or attack-off rows.
#[tokio::test]
async fn camp_owns_camp_appearance_and_attack_off_packets() {
    let mut session = Session::new().await;
    session.engage();
    session.dispatch("camp", json!({"kind":"camp"})).await;
    session.drain();
    session.assert_packets("camp", &[OP_CAMP, OP_SPAWN_APPEARANCE, OP_AUTO_ATTACK]).await;
    assert!(!session.gs.auto_attack);
}

/// Camp's attack-off is an implicit side effect: with attack off it puts nothing on the wire.
#[tokio::test]
async fn camp_with_attack_off_sends_no_attack_off() {
    let mut session = Session::new().await;
    session.dispatch("camp", json!({"kind":"camp"})).await;
    session.drain();
    session.assert_packets("camp", &[OP_CAMP, OP_SPAWN_APPEARANCE]).await;
}


/// A stand request must retain its dispatch ID through the shared sit slot.
#[tokio::test]
async fn stand_owns_appearance_packet() {
    let mut session = Session::new().await;
    session.gs.sitting = true;
    session.dispatch("stand", json!({"kind":"stand"})).await;
    session.drain();
    session.assert_packets("stand", &[OP_SPAWN_APPEARANCE]).await;
    assert!(!session.gs.sitting);
}

/// Removing the dispatch tag loses this tell's identity in the FIFO mailbox.
#[tokio::test]
async fn tell_owns_channel_message_packet() {
    let mut session = Session::new().await;
    session.dispatch("tell", json!({"kind":"tell","recipient":"Peer","text":"hello"})).await;
    session.drain();
    session.assert_packets("tell", &[OP_CHANNEL_MESSAGE]).await;
}

/// Dispatch must tag the merchant close even though it reuses the open packet opcode.
#[tokio::test]
async fn merchant_close_owns_shop_request_packet() {
    let mut session = Session::new().await;
    session.dispatch("close", json!({"kind":"merchant_close"})).await;
    session.drain();
    session.assert_packets("close", &[OP_SHOP_REQUEST]).await;
    assert!(session.gs.merchant_open.is_none());
}

/// Passing None to the priority attack-off write loses the command's only trace row.
#[tokio::test]
async fn attack_off_owns_auto_attack_packet() {
    let mut session = Session::new().await;
    session.engage();
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.drain();
    session.assert_packets("off", &[OP_AUTO_ATTACK]).await;
    assert!(!session.gs.auto_attack);
}

/// An explicit `attack_off` is sent even when the client believes attack is already off
/// (coordination: it is the script's safety stop). Routing it through the implicit off turns this red.
#[tokio::test]
async fn explicit_attack_off_is_sent_while_attack_is_off() {
    let mut session = Session::new().await;
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.drain();
    session.assert_packets("off", &[OP_AUTO_ATTACK]).await;
}

/// Removing the dispatch tag from inventory move loses the emitted move packet.
#[tokio::test]
async fn inventory_move_owns_move_item_packet() {
    let mut session = Session::new().await;
    session.dispatch("move", json!({"kind":"inventory_move","from_slot":23,"to_slot":24,"quantity":1})).await;
    session.drain();
    session.assert_packets("move", &[OP_MOVE_ITEM]).await;
}

/// Dropping the ID at normal close loses the third row. A real close ACK must release the
/// command before the next, automatic entry opens the same corpse.
#[tokio::test]
async fn explicit_loot_owns_open_take_and_close() {
    let mut session = Session::new().await;
    let mut corpse = make_entity(9, "a corpse", 0.0, 0.0, 0.0, true);
    corpse.dead = true;
    session.gs.upsert_entity(corpse);
    session.gs.automatic_loot = false;
    session.dispatch("loot-1", json!({"kind":"loot","entity_id":9})).await;
    session.drain();
    session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
    let mut loot = LootFixture::default();
    loot.tick(&mut session.stream, &mut session.gs);

    let mut open = vec![0; 20];
    open[0] = 1;
    loot.receive_traced(&mut session.stream, &mut session.gs, OP_MONEY_ON_CORPSE, &open);
    session.drain();
    session.host.update_knowledge(&session.gs);
    let receipt = session.host.control.command("loot-1").unwrap();
    assert_eq!((receipt.status, receipt.reason), (Status::Confirmed, None));
    assert_eq!(receipt.evidence, Some(json!({
        "kind": "server_action_receipt",
        "action": "loot",
        "detail": "corpse_opened",
        "packets": [1, 2],
    })));

    assert_eq!(session.put("during-loot", json!({"kind":"buy","slot":2,"quantity":1})).await, StatusCode::CONFLICT);
    session.assert_outcome("during-loot", Status::Refused, "busy_inventory");
    assert_transaction_block(&session, Value::Null);
    loot.receive_catalog_item(&mut session.gs);
    loot.tick(&mut session.stream, &mut session.gs);
    let mut item_ack = vec![0; 20];
    item_ack[..4].copy_from_slice(&9u32.to_le_bytes());
    item_ack[4..8].copy_from_slice(&session.gs.player_id.to_le_bytes());
    item_ack[8..10].copy_from_slice(&23u16.to_le_bytes());
    item_ack[12..16].copy_from_slice(&1i32.to_le_bytes());
    loot.receive(&mut session.gs, OP_LOOT_ITEM, item_ack);
    session.gs.loot_last_activity = Some(Instant::now() - Duration::from_secs(3));
    loot.tick(&mut session.stream, &mut session.gs);
    assert!(session.gs.loot_end_requested_at.is_some());
    let trace = session.packets("command=loot-1").await;
    let rows = trace["packets"].as_array().unwrap();
    let opcodes: Vec<_> = rows.iter().map(|row| row["opcode"].as_u64().unwrap() as u16).collect();
    assert_eq!(opcodes, [OP_LOOT_REQUEST, OP_MONEY_ON_CORPSE, OP_LOOT_ITEM, OP_END_LOOT_REQUEST]);
    assert_eq!(session.host.control.command("loot-1").unwrap().evidence.unwrap()["packets"], json!([1, 2]));

    // Exercise the genuine close path. The next queue entry opens the same corpse automatically.
    loot.receive_traced(&mut session.stream, &mut session.gs, OP_LOOT_COMPLETE, &[]);
    assert!(!session.gs.loot_session_active);
    assert!(session.gs.loot_end_requested_at.is_none());
    session.admit("after-loot", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.gs.pending_loot.push_back(9.into());
    session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
    loot.tick(&mut session.stream, &mut session.gs);
    loot.receive(&mut session.gs, OP_MONEY_ON_CORPSE, open);
    loot.receive_catalog_item(&mut session.gs);
    loot.tick(&mut session.stream, &mut session.gs);
    assert_eq!(session.packets("command=loot-1").await["packets"], trace["packets"]);
    let trace = session.packets("opcode=OP_LOOT_REQUEST").await;
    let rows = trace["packets"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["command_id"], Value::Null);
    assert!(session.gs.loot_session_active);
    assert!(session.gs.loot_command_id.is_none());
}

/// Dropping the ID on the defensive close loses the packet triggered by the open timeout.
#[tokio::test]
async fn explicit_loot_owns_defensive_close_after_open_timeout() {
    let mut session = Session::new().await;
    let mut corpse = make_entity(9, "a corpse", 0.0, 0.0, 0.0, true);
    corpse.dead = true;
    session.gs.upsert_entity(corpse);
    session.dispatch("loot-timeout", json!({"kind":"loot","entity_id":9})).await;
    session.drain();
    session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
    let mut loot = LootFixture::default();
    loot.tick(&mut session.stream, &mut session.gs);
    assert!(session.gs.loot_session_active);
    assert!(!session.gs.loot_confirmed);

    session.gs.loot_last_activity = Some(Instant::now() - Duration::from_secs(6));
    loot.tick(&mut session.stream, &mut session.gs);
    assert!(session.gs.loot_defensive_close_at.is_some());
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("loot-timeout", Status::Unknown, "no_server_evidence_within_window");
    session.assert_packets("loot-timeout", &[OP_LOOT_REQUEST, OP_END_LOOT_REQUEST]).await;
}

#[tokio::test]
async fn loot_server_refusal_preserves_reply_as_detail() {
    for (response, detail) in [(5, "too far away"), (255, "refused")] {
        let mut session = Session::new().await;
        let mut corpse = make_entity(9, "NPC corpse", 0.0, 0.0, 0.0, true);
        corpse.dead = true;
        session.gs.upsert_entity(corpse);
        session.dispatch("loot", json!({"kind":"loot","entity_id":9})).await;
        session.drain();
        session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
        let mut loot = LootFixture::default();
        loot.tick(&mut session.stream, &mut session.gs);
        session.assert_packets("loot", &[OP_LOOT_REQUEST]).await;

        let mut payload = vec![0; 20];
        payload[0] = response;
        loot.receive(&mut session.gs, OP_MONEY_ON_CORPSE, payload);
        session.drain();
        session.host.update_knowledge(&session.gs);
        session.assert_outcome("loot", Status::Refused, "server_refused");
        let receipt = session.host.control.command("loot").unwrap();
        assert_eq!(receipt.detail.as_deref(), Some(detail));
    }
}

/// The physics publication, moving sender, and expiry/rest path all carry the move ID.
#[tokio::test]
async fn move_for_owns_moving_and_rest_updates() {
    use eqoxide_core::game_state::PositionSendReason;

    let mut session = Session::new().await;
    let floor = floor();
    session.gs.world.zone_name = "synthetic".into();
    session.host.step(&session.gs, Some(&floor), true, Instant::now(), 0.02);
    session.drain();

    session.dispatch("move", json!({"kind":"move_for","east":1,"north":0,"duration_ms":2000})).await;
    let until = session.host.motion.as_ref().unwrap().until;
    tokio::time::sleep(Duration::from_millis(300)).await;
    session.host.step(&session.gs, Some(&floor), true, Instant::now(), 0.05);
    session.drain();
    let last_send = || session.host.controller_slots.controller_view.lock().unwrap().last_position_send.unwrap();
    assert_eq!(last_send().reason, PositionSendReason::Moving);

    session.host.step(&session.gs, Some(&floor), true, until, 0.02);
    session.drain();
    assert_eq!(
        session.host.controller_slots.controller_view.lock().unwrap().last_position_send.unwrap().reason,
        PositionSendReason::Rest,
    );
    session.assert_packets("move", &[OP_CLIENT_UPDATE, OP_CLIENT_UPDATE]).await;
    // Each row carries the sender's reason, so a reader needs no state sampling to tell them apart.
    let trace = session.packets("command=move").await;
    let reasons: Vec<_> = trace["packets"].as_array().unwrap().iter()
        .map(|row| row["fields"]["reason"].clone()).collect();
    assert_eq!(reasons, [json!("moving"), json!("rest")], "{trace}");
}

/// A stationary active command owns a keepalive, while a correction re-stream stays untagged.
#[tokio::test]
async fn active_motion_owns_keepalive_but_not_correction() {
    use eqoxide_core::game_state::PositionSendReason;

    let mut session = Session::new().await;
    let floor = floor();
    session.gs.world.zone_name = "synthetic".into();
    session.host.step(&session.gs, Some(&floor), true, Instant::now(), 0.02);
    session.drain();
    session.dispatch("wait-move", json!({"kind":"move_for","east":0,"north":0,"duration_ms":2000})).await;
    session.host.step(&session.gs, Some(&floor), true, Instant::now(), 0.02);
    session.drain();
    tokio::time::sleep(Duration::from_millis(1320)).await;
    session.drain();
    assert_eq!(
        session.host.controller_slots.controller_view.lock().unwrap().last_position_send.unwrap().reason,
        PositionSendReason::Keepalive,
    );
    session.gs.player_x += 30.0;
    session.drain();
    let trace = session.packets("opcode=OP_CLIENT_UPDATE").await;
    assert_eq!(trace["packets"].as_array().unwrap().len(), 2);
    assert_eq!(trace["packets"][1]["command_id"], Value::Null);
    let reasons: Vec<_> = trace["packets"].as_array().unwrap().iter()
        .map(|row| row["fields"]["reason"].clone()).collect();
    assert_eq!(reasons, [json!("keepalive"), json!("correction")], "{trace}");
    session.assert_packets("wait-move", &[OP_CLIENT_UPDATE]).await;
}

/// If the network skips steps from two move commands, their joint update has no single owner.
#[tokio::test]
async fn position_window_with_two_commands_is_unattributed() {
    let mut session = Session::new().await;
    let floor = floor();
    session.gs.world.zone_name = "synthetic".into();
    session.host.step(&session.gs, Some(&floor), true, Instant::now(), 0.02);
    session.drain();

    for (id, east, north) in [("east", 1, 0), ("north", 0, 1)] {
        session.dispatch(id, json!({"kind":"move_for","east":east,"north":north,"duration_ms":2000})).await;
        session.host.step(&session.gs, Some(&floor), true, Instant::now(), 0.05);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    session.drain();
    let trace = session.packets("opcode=OP_CLIENT_UPDATE").await;
    assert_eq!(trace["packets"].as_array().unwrap().len(), 1);
    assert_eq!(trace["packets"][0]["command_id"], Value::Null);
}


/// Removing the adoption reset makes the first post-correction send look like mixed provenance.
#[tokio::test]
async fn correction_adoption_discards_late_pre_correction_provenance() {
    let mut session = Session::new().await;
    let floor = floor();
    session.gs.world.zone_name = "synthetic".into();
    session.host.step(&session.gs, Some(&floor), true, Instant::now(), 0.02);
    session.drain();

    session.dispatch("before", json!({"kind":"move_for","east":1,"north":0,"duration_ms":2000})).await;
    session.host.step(&session.gs, Some(&floor), true, Instant::now(), 0.05);
    let slots = session.host.controller_slots.clone();
    let late_publication = std::mem::take(&mut slots.controller_view.lock().unwrap().position_commands);
    assert_eq!(late_publication.command_id().map(|id| id.as_ref()), Some("before"));

    // Replay the race deterministically. The network snapshot missed A's publication, but it
    // is in the shared view by the time B takes the correction.
    session.gs.player_x = 30.0;
    session.drain();
    assert!(slots.pos_correction.lock().unwrap().is_some());
    slots.controller_view.lock().unwrap().position_commands = late_publication;
    session.dispatch("after", json!({"kind":"move_for","east":0,"north":1,"duration_ms":2000})).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    session.host.step(&session.gs, Some(&floor), true, Instant::now(), 0.05);
    session.drain();

    session.assert_packets("before", &[]).await;
    session.assert_packets("after", &[OP_CLIENT_UPDATE]).await;
    let trace = session.packets("opcode=OP_CLIENT_UPDATE").await;
    let rows = trace["packets"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["command_id"], Value::Null);
}


/// Removing the expiry-step ID leaves this rest untagged because there was no moving send.
#[tokio::test]
async fn expiring_turn_owns_rest_without_a_prior_moving_send() {
    use eqoxide_core::game_state::PositionSendReason;

    let mut session = Session::new().await;
    let floor = floor();
    session.gs.world.zone_name = "synthetic".into();
    session.host.step(&session.gs, Some(&floor), true, Instant::now(), 0.02);
    session.drain();

    session.dispatch("turn", json!({"kind":"move_for","east":1,"north":0,"duration_ms":1})).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The lease expired before the next physics step. Its new heading still needs a rest update.
    session.host.step(&session.gs, Some(&floor), true, Instant::now(), 0.02);
    session.drain();

    let view = session.host.controller_slots.controller_view.lock().unwrap();
    assert!(view.active_motion_command.is_none());
    assert_eq!(view.last_position_send.unwrap().reason, PositionSendReason::Rest);
    drop(view);
    session.assert_packets("turn", &[OP_CLIENT_UPDATE]).await;
}


/// Clearing the ending ID on adoption drops the rest tag when the turn expires on that step.
#[tokio::test]
async fn turn_expiring_on_correction_adoption_owns_rest_update() {
    use eqoxide_core::game_state::PositionSendReason;

    let mut session = Session::new().await;
    let floor = floor();
    session.gs.world.zone_name = "synthetic".into();
    session.host.step(&session.gs, Some(&floor), true, Instant::now(), 0.02);
    session.drain();

    session.dispatch("turn", json!({"kind":"move_for","east":1,"north":0,"duration_ms":1})).await;
    session.gs.player_x = 30.0;
    session.drain();
    let slots = session.host.controller_slots.clone();
    assert!(slots.pos_correction.lock().unwrap().is_some());
    assert_eq!(
        slots.controller_view.lock().unwrap().last_position_send.unwrap().reason,
        PositionSendReason::Correction,
    );

    tokio::time::sleep(Duration::from_millis(300)).await;
    session.host.step(&session.gs, Some(&floor), true, Instant::now(), 0.02);
    assert!(session.host.motion.is_none());
    assert!(slots.pos_correction.lock().unwrap().is_none());
    session.drain();
    assert_eq!(
        slots.controller_view.lock().unwrap().last_position_send.unwrap().reason,
        PositionSendReason::Rest,
    );

    session.assert_packets("turn", &[OP_CLIENT_UPDATE]).await;
    let trace = session.packets("opcode=OP_CLIENT_UPDATE").await;
    let rows = trace["packets"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["command_id"], Value::Null);
    assert_eq!(rows[0]["fields"]["heading"], 0);
    assert_eq!(rows[1]["fields"]["heading"], 512);
}

/// A readiness halt between an explicit off and its drain must not take the packet's attribution.
/// Replacing the queued off's command ID on every implicit off turns this red.
#[tokio::test]
async fn a_halt_before_the_drain_keeps_the_explicit_off_attributed() {
    let mut session = Session::new().await;
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.host.halt("not_ready", None);
    session.drain();
    session.assert_packets("off", &[OP_AUTO_ATTACK]).await;
}

/// `sit` after an explicit off, both before one drain: the off stays the explicit command's.
#[tokio::test]
async fn sit_after_an_explicit_off_does_not_take_its_packet() {
    let mut session = Session::new().await;
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.dispatch("sit", json!({"kind":"sit"})).await;
    session.drain();
    session.assert_packets("off", &[OP_AUTO_ATTACK]).await;
    session.assert_packets("sit", &[OP_SPAWN_APPEARANCE]).await;
}

/// An explicit off accepted in the current zone, written over an attack-on queued in the zone
/// before, must not inherit that request's zone fence: the off is sent and attributed, and the
/// attack-on is never sent.
#[tokio::test]
async fn an_explicit_off_over_a_stale_attack_is_still_sent() {
    let mut session = Session::new().await;
    session.dispatch("attack", json!({"kind":"attack","lease_ms":1000})).await;
    session.gs.zone_epoch += 1;
    session.host.command.force_attack_off(Some("off"), Some(session.gs.zone_epoch));
    session.drain();
    session.assert_packets("off", &[OP_AUTO_ATTACK]).await;
    session.assert_packets("attack", &[]).await;
}

/// An explicit off accepted in a zone that ends before the drain is not sent into the next zone,
/// whose server starts with attack off. Dropping the zone check turns this red.
#[tokio::test]
async fn an_explicit_off_from_a_departed_zone_is_not_sent() {
    let mut session = Session::new().await;
    session.engage();
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.gs.zone_epoch += 1;
    session.drain();
    session.assert_packets("off", &[]).await;
    let trace = session.packets("").await;
    assert_eq!(trace["packets"].as_array().unwrap().iter()
        .filter(|row| row["opcode"] == OP_AUTO_ATTACK).count(), 1, "only the engage: {trace}");
    // The network owner took it and dropped it: the receipt says nothing was sent.
    session.host.settle_attack_offs(&session.gs);
    assert_not_sent(&session, "off");
}

fn assert_not_sent(session: &Session, id: &str) {
    let receipt = session.host.control.command(id).unwrap();
    assert_eq!(receipt.status, Status::Refused, "{receipt:?}");
    assert_eq!(receipt.reason.as_deref(), Some("stale_zone_epoch_before_dispatch"));
    assert_eq!(receipt.evidence, Some(json!({"kind":"attack_off_not_sent","packets":[]})));
}

/// The host sees the zone change while the off is still queued: it settles the off as not sent
/// before its zone fence, and no later drain can send it. Fencing first ends it `unknown`.
#[tokio::test]
async fn a_queued_explicit_off_is_refused_when_the_host_sees_the_zone_end() {
    let mut session = Session::new().await;
    session.engage();
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.gs.zone_epoch += 1;
    session.host.settle_attack_offs(&session.gs);
    assert_not_sent(&session, "off");
    session.drain();
    session.assert_packets("off", &[]).await;
}

/// An explicit off stays `accepted` until its packet reaches the transport, then becomes
/// `applied_local` with evidence that it was sent.
#[tokio::test]
async fn an_explicit_off_is_applied_once_sent() {
    let mut session = Session::new().await;
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.host.settle_attack_offs(&session.gs);
    assert_eq!(session.host.control.command("off").unwrap().status, Status::Accepted);
    session.drain();
    session.host.settle_attack_offs(&session.gs);
    let receipt = session.host.control.command("off").unwrap();
    assert_eq!(receipt.status, Status::AppliedLocal);
    assert_eq!(receipt.evidence, Some(json!({"kind":"attack_off_sent","server_confirmed":false,"packets":[1]})));
    let statuses: Vec<_> = session.host.control.events_after_for_test(0).into_iter()
        .filter(|event| event["command"]["id"] == "off")
        .map(|event| event["command"]["status"].clone()).collect();
    assert_eq!(statuses, vec![json!("accepted"), json!("applied_local")]);
    session.assert_packets("off", &[OP_AUTO_ATTACK]).await;
}

/// Two explicit offs accepted before one drain each own one packet. Coalescing them into one
/// last-wins write leaves the first with none.
#[tokio::test]
async fn each_explicit_off_owns_its_own_packet() {
    let mut session = Session::new().await;
    session.dispatch("off1", json!({"kind":"attack_off"})).await;
    session.dispatch("off2", json!({"kind":"attack_off"})).await;
    session.drain();
    session.assert_packets("off1", &[OP_AUTO_ATTACK]).await;
    session.assert_packets("off2", &[OP_AUTO_ATTACK]).await;
}

/// A lease-expiry off (no command) queued before `sit` must not take the sit's attack-off: a
/// command ID claims an implicit off, and no ID never erases one.
#[tokio::test]
async fn sit_claims_a_queued_lease_expiry_off() {
    let mut session = Session::new().await;
    session.engage();
    session.host.command.overwrite_attack_off(None);
    session.dispatch("sit", json!({"kind":"sit"})).await;
    session.host.command.overwrite_attack_off(None);
    session.drain();
    session.assert_packets("sit", &[OP_AUTO_ATTACK, OP_SPAWN_APPEARANCE]).await;
}

/// Draining through `take_attack` must take the explicit offs with the payload, or a stale one
/// would force the next implicit off onto the wire.
#[tokio::test]
async fn take_attack_takes_the_explicit_offs_with_it() {
    let session = Session::new().await;
    assert!(session.host.command.request_attack(false));
    assert_eq!(session.host.command.take_attack(), Some(false));
    session.host.command.overwrite_attack_off(None);
    assert!(session.host.command.take_attack_request(None).unwrap().explicit.is_empty());
}

/// A readiness drop (death) between admission and dispatch must not cancel `attack_off`: it is the
/// safety stop for that moment. Fencing it with the rest refuses it and nothing is sent.
#[tokio::test]
async fn a_readiness_drop_before_dispatch_keeps_attack_off() {
    let mut session = Session::new().await;
    session.engage();
    session.admit("off", json!({"kind":"attack_off"})).await;
    session.host.control.set_ready(false);
    let commands = session.host.control.drain_actions();
    assert_eq!(commands.len(), 1, "attack_off survives the readiness fence");
    for command in commands {
        session.host.dispatch(command, &session.gs, false, Instant::now()).await;
    }
    session.drain();
    session.host.settle_attack_offs(&session.gs);
    session.assert_packets("off", &[OP_AUTO_ATTACK]).await;
    assert_eq!(session.host.control.command("off").unwrap().status, Status::AppliedLocal);
}

/// A dispatched `attack_off` still queued for the network owner is not ended by a readiness drop:
/// its packet follows, and the receipt says so.
#[tokio::test]
async fn a_readiness_drop_after_dispatch_keeps_attack_off() {
    let mut session = Session::new().await;
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.host.control.set_ready(false);
    assert_eq!(session.host.control.command("off").unwrap().status, Status::Accepted);
    session.drain();
    session.host.settle_attack_offs(&session.gs);
    assert_eq!(session.host.control.command("off").unwrap().status, Status::AppliedLocal);
}

/// When the session ends, a queued `attack_off` that no network owner will send ends `refused`,
/// not sent, and nothing stays live.
#[tokio::test]
async fn session_end_refuses_a_queued_attack_off() {
    let mut session = Session::new().await;
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.host.finish_session(&session.gs);
    let receipt = session.host.control.command("off").unwrap();
    assert_eq!((receipt.status, receipt.reason.as_deref()), (Status::Refused, Some("not_ready")));
    assert_eq!(receipt.evidence, Some(json!({"kind":"attack_off_not_sent","packets":[]})));
    session.drain();
    session.assert_packets("off", &[]).await;
}

/// A burst of explicit offs goes out a few per network tick, never all in one, so the transport
/// can take acknowledgements between them. Every off is still sent, in order, under its own ID.
#[tokio::test]
async fn an_explicit_off_burst_is_spread_across_drains() {
    let mut session = Session::new().await;
    let ids: Vec<String> = (0..20).map(|n| format!("off{n}")).collect();
    for id in &ids {
        session.host.command.force_attack_off(Some(id), Some(session.gs.zone_epoch));
    }
    let per = eqoxide_command::EXPLICIT_OFFS_PER_DRAIN;
    let mut sent = Vec::new();
    for _ in 0..3 {
        let before = session.packets("").await["packets"].as_array().unwrap().len();
        session.drain();
        let page = session.packets("").await;
        let rows = page["packets"].as_array().unwrap();
        assert!(rows.len() - before <= per, "at most {per} offs per drain: {page}");
        sent.extend(rows[before..].iter().filter(|r| r["opcode"] == OP_AUTO_ATTACK)
            .map(|r| r["command_id"].as_str().unwrap().to_string()));
    }
    assert_eq!(sent, ids, "every off, in order, under its own ID");
}

fn attack_rows(page: &Value) -> Vec<Value> {
    page["packets"].as_array().unwrap().iter()
        .filter(|row| row["opcode"] == OP_AUTO_ATTACK).cloned().collect()
}

/// With attack on, an explicit off is the one off: the implicit off it subsumes adds no second,
/// unattributed packet.
#[tokio::test]
async fn an_explicit_off_with_attack_on_is_the_only_off() {
    let mut session = Session::new().await;
    session.engage();
    session.host.halt("not_ready", None);
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.drain();
    let rows = attack_rows(&session.packets("").await);
    assert_eq!(rows.len(), 2, "the engage and one off: {rows:?}");
    assert_eq!(rows[1]["command_id"], "off");
}

/// The new zone's server starts with attack off, so state and the HUD must too.
#[tokio::test]
async fn a_zone_change_shows_attack_off() {
    let mut session = Session::new().await;
    session.engage();
    session.gs.zone_epoch += 1;
    session.drain();
    assert!(!session.gs.auto_attack, "attack_on must follow the new zone's server");
}

/// A queued attack-on that a safety off overwrites is never sent, and its receipt says so.
#[tokio::test]
async fn a_queued_attack_overwritten_by_a_halt_is_superseded() {
    let mut session = Session::new().await;
    session.dispatch("attack", json!({"kind":"attack","lease_ms":1000})).await;
    session.host.halt("not_ready", None);
    session.drain();
    session.host.update_knowledge(&session.gs);
    let receipt = session.host.control.command("attack").unwrap();
    assert_eq!((receipt.status, receipt.reason.as_deref()),
        (Status::Refused, Some("superseded_by_safety_command")), "{receipt:?}");
    session.assert_packets("attack", &[]).await;
}

/// A v1 or UI off over a queued implicit off is accepted, not refused as busy, and is sent even
/// though attack is off.
#[tokio::test]
async fn a_v1_off_over_a_queued_halt_is_accepted_and_sent() {
    let mut session = Session::new().await;
    session.host.halt("not_ready", None);
    assert!(session.host.command.request_attack(false), "a v1 off is never refused by a queued off");
    session.drain();
    assert_eq!(attack_rows(&session.packets("").await).len(), 1);
}

async fn put_raw(session: &Session, id: &str, operation: Value) -> StatusCode {
    session.host.control.router().oneshot(
        Request::put(format!("/v2/player/commands/{id}"))
            .header("authorization", "Bearer test-credential")
            .header("content-type", "application/json")
            .body(Body::from(json!({
                "session": "test-session", "zone_epoch": session.host.epoch, "operation": operation,
            }).to_string()))
            .unwrap(),
    ).await.unwrap().status()
}

fn assert_refused_not_sent(session: &Session, id: &str, reason: &str) {
    let receipt = session.host.control.command(id).unwrap();
    assert_eq!((receipt.status, receipt.reason.as_deref()), (Status::Refused, Some(reason)), "{receipt:?}");
    assert_eq!(receipt.evidence, Some(json!({"kind":"attack_off_not_sent","packets":[]})), "{receipt:?}");
}

/// After the session ends, an `attack_off` is refused at admission, not left `accepted` with no
/// network owner to send it.
#[tokio::test]
async fn attack_off_after_session_end_is_refused_at_admission() {
    let mut session = Session::new().await;
    session.host.finish_session(&session.gs);
    put_raw(&session, "late", json!({"kind":"attack_off"})).await;
    assert_refused_not_sent(&session, "late", "not_ready");
    assert!(session.host.control.drain_actions().is_empty());
}

/// An `attack_off` admitted but not yet dispatched when the zone changes is refused by the zone
/// fence, with the same not-sent evidence as one dropped by the network owner.
#[tokio::test]
async fn attack_off_fenced_before_dispatch_says_not_sent() {
    let mut session = Session::new().await;
    session.admit("off", json!({"kind":"attack_off"})).await;
    session.host.control.publish_state(session.host.epoch + 1, json!({})).unwrap();
    assert_refused_not_sent(&session, "off", "stale_zone_epoch_before_dispatch");
}

/// The host has moved to the new zone before the journal publishes it: dispatch refuses the old
/// zone's `attack_off` as not sent.
#[tokio::test]
async fn attack_off_dispatched_after_the_host_changed_zone_says_not_sent() {
    let mut session = Session::new().await;
    session.admit("off", json!({"kind":"attack_off"})).await;
    session.host.epoch += 1;
    for command in session.host.control.drain_actions() {
        session.host.dispatch(command, &session.gs, false, Instant::now()).await;
    }
    assert_refused_not_sent(&session, "off", "stale_zone_epoch_before_dispatch");
    session.drain();
    session.assert_packets("off", &[]).await;
}

/// State published during a zone handshake, before any gameplay drain, already shows attack off.
#[tokio::test]
async fn zone_in_clears_attack_on_before_any_drain() {
    let mut session = Session::new().await;
    session.engage();
    session.gs.begin_zone_in();
    assert!(!session.gs.auto_attack);
}

/// A v1 or UI off reports through the tracker like any v1 request, including over a queued off.
#[tokio::test]
async fn a_v1_off_is_accepted_by_the_tracker() {
    let mut session = Session::new().await;
    let tracker = session.host.command.actions();
    for queued in [false, true] {
        if queued {
            session.host.halt("not_ready", None);
        }
        let context = tracker.begin("v1_attack_off");
        assert!(context.scope(async { session.host.command.request_attack(false) }).await);
        assert!(tracker.is_accepted(context.id()), "queued off before: {queued}");
    }
}

/// A v1 off held over to a later batch must not report processed before its packet is sent.
#[tokio::test]
async fn a_v1_off_in_a_later_batch_reports_only_after_it_is_sent() {
    let mut session = Session::new().await;
    for n in 0..eqoxide_command::EXPLICIT_OFFS_PER_DRAIN {
        session.host.command.force_attack_off(Some(&format!("off{n}")), Some(session.gs.zone_epoch));
    }
    let tracker = session.host.command.actions();
    let context = tracker.begin("v1_attack_off");
    assert!(context.scope(async { session.host.command.request_attack(false) }).await);
    session.drain();
    assert!(tracker.take_events().is_empty(), "the v1 off has not been sent yet");
    assert_eq!(attack_rows(&session.packets("").await).len(), eqoxide_command::EXPLICIT_OFFS_PER_DRAIN);
    session.drain();
    assert_eq!(attack_rows(&session.packets("").await).len(), eqoxide_command::EXPLICIT_OFFS_PER_DRAIN + 1);
}

/// A v1 or UI off over a queued attack-on replaces it: the on is never sent, and the off is.
#[tokio::test]
async fn a_v1_off_over_a_queued_on_replaces_it() {
    let mut session = Session::new().await;
    assert!(session.host.command.request_attack(true));
    assert!(session.host.command.request_attack(false), "an off is never refused as busy");
    session.drain();
    let rows = attack_rows(&session.packets("raw=1").await);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["payload_hex"].as_str().unwrap()[..2].to_string(), "00");
}

/// A v1 off over a v2 attack-on still queued: the on is finished as superseded (never sent), and
/// the off is sent.
#[tokio::test]
async fn a_v1_off_over_a_queued_v2_attack_supersedes_it() {
    let mut session = Session::new().await;
    session.dispatch("attack", json!({"kind":"attack","lease_ms":1000})).await;
    assert!(session.host.command.request_attack(false));
    session.drain();
    session.host.update_knowledge(&session.gs);
    let receipt = session.host.control.command("attack").unwrap();
    assert_eq!((receipt.status, receipt.reason.as_deref()),
        (Status::Refused, Some("superseded_by_safety_command")), "{receipt:?}");
    session.assert_packets("attack", &[]).await;
    assert_eq!(attack_rows(&session.packets("").await).len(), 1, "the off");
}

/// Coordination's lease requirement 1: a renewal while attack is on extends the lease and puts
/// nothing on the wire. Its receipt names the attack that turned attack on.
#[tokio::test]
async fn an_attack_renewal_sends_nothing() {
    let mut session = Session::new().await;
    session.dispatch("attack", json!({"kind":"attack","lease_ms":1000})).await;
    session.drain();
    session.dispatch("renew", json!({"kind":"attack","lease_ms":1000})).await;
    session.drain();
    session.assert_packets("attack", &[OP_AUTO_ATTACK]).await;
    session.assert_packets("renew", &[]).await;
    assert_eq!(attack_rows(&session.packets("").await).len(), 1, "one on, for the off-to-on transition");
    let receipt = session.host.control.command("renew").unwrap();
    assert_eq!(receipt.status, Status::AppliedLocal);
    assert_eq!(receipt.evidence,
        Some(json!({"kind":"lease_extended","extends":"attack","lease_ms":1000})), "{receipt:?}");
}

/// Coordination's lease requirement 2: while attack is on, a renewal is admitted with no target,
/// so a script can hold attack across a target's death. Starting attack still needs one.
#[tokio::test]
async fn an_attack_renewal_needs_no_target_while_on() {
    let mut session = Session::new().await;
    session.dispatch("attack", json!({"kind":"attack","lease_ms":1000})).await;
    session.drain();
    session.gs.target_id = None;
    session.dispatch("renew", json!({"kind":"attack","lease_ms":1000})).await;
    assert_eq!(session.host.control.command("renew").unwrap().status, Status::AppliedLocal);
    session.drain();
    session.assert_packets("renew", &[]).await;

    let mut off = Session::new().await;
    off.gs.target_id = None;
    off.dispatch("start", json!({"kind":"attack","lease_ms":1000})).await;
    assert_eq!(off.host.control.command("start").unwrap().status, Status::Refused,
        "starting attack from off still requires a live NPC target");
}

/// Coordination's lease requirement 3: the lease stays the safety stop. A renewal moves its end,
/// and at that end `OP_AutoAttack 0` is still sent, once.
#[tokio::test]
async fn a_renewed_lease_still_expires_with_attack_off() {
    let mut session = Session::new().await;
    let floor = floor();
    session.gs.world.zone_name = "synthetic".into();
    let start = Instant::now();
    session.dispatch("attack", json!({"kind":"attack","lease_ms":200})).await;
    session.drain();
    let first_end = session.host.attack_until.unwrap();
    session.dispatch("renew", json!({"kind":"attack","lease_ms":5000})).await;
    let renewed_end = session.host.attack_until.unwrap();
    assert!(renewed_end > first_end, "the renewal moves the lease end");
    session.host.step(&session.gs, Some(&floor), true, first_end + Duration::from_millis(1), 0.02);
    session.drain();
    assert_eq!(attack_rows(&session.packets("").await).len(), 1, "no off at the old end");
    session.host.step(&session.gs, Some(&floor), true, renewed_end + Duration::from_millis(1), 0.02);
    session.drain();
    let rows = attack_rows(&session.packets("raw=1").await);
    assert_eq!(rows.len(), 2, "one off at the renewed end: {rows:?}");
    assert_eq!(rows[1]["payload_hex"], "00000000");
    assert!(renewed_end <= start + Duration::from_millis(5100), "5000 ms maximum lease");
}

/// Attack with an off already queued (a halt) is about to be off: a new `attack` is not a renewal,
/// so it does not report a lease on an attack that is being stopped.
#[tokio::test]
async fn an_attack_with_an_off_queued_is_not_a_renewal() {
    for target in [Some(7), None] {
        let mut session = Session::new().await;
        session.dispatch("attack", json!({"kind":"attack","lease_ms":1000})).await;
        session.drain();
        session.host.halt("not_ready", None);
        session.dispatch("again", json!({"kind":"attack","lease_ms":1000})).await;
        session.assert_accepted("again");

        session.drain();
        session.gs.target_id = target;
        session.retry_at(Instant::now()).await;
        if target.is_some() {
            session.assert_accepted("again");
            session.drain();
            session.host.update_knowledge(&session.gs);
            // An originating attack stays `sent` until its first attributed swing.
            assert_eq!(session.host.control.command("again").unwrap().status, Status::Sent);
            session.assert_packets("again", &[OP_AUTO_ATTACK]).await;
        } else {
            session.assert_outcome("again", Status::Refused, "no_live_npc_target_in_range");
            session.assert_packets("again", &[]).await;
        }
    }
}

/// Round-1 review of PR #9: once attack is off at the network owner, a new `attack` starts it
/// again and sends `OP_AutoAttack 1`. The host's lease and a stale snapshot can no longer say "on".
#[tokio::test]
async fn an_attack_after_attack_went_off_starts_it_again() {
    // Lease expiry, its off drained, then a fresh attack with the host still holding the old
    // snapshot.
    let mut session = Session::new().await;
    let floor = floor();
    session.gs.world.zone_name = "synthetic".into();
    session.dispatch("attack", json!({"kind":"attack","lease_ms":200})).await;
    session.drain();
    let stale = session.gs.clone();
    let end = session.host.attack_until.unwrap();
    session.host.step(&session.gs, Some(&floor), true, end + Duration::from_millis(1), 0.02);
    session.drain();
    session.admit("again", json!({"kind":"attack","lease_ms":1000})).await;
    for command in session.host.control.drain_actions() {
        session.host.dispatch(command, &stale, true, Instant::now()).await;
    }
    session.drain();
    session.assert_packets("again", &[OP_AUTO_ATTACK]).await;

    // A v1 or UI off, sent, then an attack.
    let mut v1 = Session::new().await;
    v1.dispatch("attack", json!({"kind":"attack","lease_ms":1000})).await;
    v1.drain();
    assert!(v1.host.command.request_attack(false));
    v1.drain();
    v1.dispatch("again", json!({"kind":"attack","lease_ms":1000})).await;
    v1.drain();
    v1.assert_packets("again", &[OP_AUTO_ATTACK]).await;

    // A v1 off that superseded a queued attack whose on was never sent, then an attack.
    let mut superseded = Session::new().await;
    superseded.dispatch("attack", json!({"kind":"attack","lease_ms":1000})).await;
    assert!(superseded.host.command.request_attack(false));
    superseded.drain();
    superseded.dispatch("again", json!({"kind":"attack","lease_ms":1000})).await;
    superseded.drain();
    superseded.assert_packets("again", &[OP_AUTO_ATTACK]).await;
}

/// A second `attack` behind an on that is queued but not yet sent is not a renewal of it.
#[tokio::test]
async fn an_attack_behind_a_queued_on_is_not_a_renewal() {
    let mut session = Session::new().await;
    session.dispatch("attack", json!({"kind":"attack","lease_ms":1000})).await;
    session.dispatch("second", json!({"kind":"attack","lease_ms":1000})).await;
    session.assert_accepted("second");

    session.drain();
    session.retry_at(Instant::now()).await;
    let receipt = session.host.control.command("second").unwrap();
    assert_eq!(receipt.status, Status::AppliedLocal);
    assert_eq!(receipt.evidence, Some(json!({
        "kind":"lease_extended","extends":"attack","lease_ms":1000
    })));
    session.drain();
    let rows = attack_rows(&session.packets("raw=1").await);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["payload_hex"], "01000000");
    session.assert_packets("second", &[]).await;
}

/// Attack turned on by a v1 or UI toggle has no v2 command: a renewal names `extends: null`, and
/// from then on the lease owns it, so expiry turns it off.
#[tokio::test]
async fn a_renewal_of_a_v1_attack_names_no_origin() {
    let mut session = Session::new().await;
    assert!(session.host.command.request_attack(true));
    session.drain();
    session.gs.target_id = None;
    session.dispatch("renew", json!({"kind":"attack","lease_ms":1000})).await;
    let receipt = session.host.control.command("renew").unwrap();
    assert_eq!(receipt.evidence, Some(json!({"kind":"lease_extended","extends":null,"lease_ms":1000})));
    let end = session.host.attack_until.unwrap();
    let floor = floor();
    session.host.step(&session.gs, Some(&floor), true, end, 0.02);
    session.drain();
    let rows = attack_rows(&session.packets("raw=1").await);
    assert_eq!(rows.last().unwrap()["payload_hex"], "00000000");
    assert_eq!(rows.len(), 2);
}

/// The new zone's server starts with attack off, so the first `attack` there starts attack and
/// sends `OP_AutoAttack 1`; it is not a renewal of the departed zone's attack.
#[tokio::test]
async fn the_first_attack_in_a_new_zone_starts_attack() {
    let mut session = Session::new().await;
    session.dispatch("attack", json!({"kind":"attack","lease_ms":1000})).await;
    session.drain();
    session.gs.zone_epoch += 1;
    session.drain();
    session.host.epoch = session.gs.zone_epoch;
    session.host.control.publish_state(session.host.epoch, json!({})).unwrap();
    session.host.control.set_ready(true);
    session.dispatch("again", json!({"kind":"attack","lease_ms":1000})).await;
    session.drain();
    session.assert_packets("again", &[OP_AUTO_ATTACK]).await;
}

#[tokio::test]
async fn attack_mailbox_busy_is_refused_only_at_deadline() {
    let mut session = Session::new().await;
    assert!(session.host.command.request_attack(true));
    session.dispatch("busy", json!({"kind":"attack","lease_ms":1000})).await;
    session.assert_accepted("busy");
    session.retry_at(Instant::now() + Duration::from_millis(500)).await;
    session.assert_accepted("busy");
    session.retry_at(Instant::now() + Duration::from_secs(2)).await;
    session.assert_outcome("busy", Status::Refused, "network_mailbox_busy");
    session.drain();
    session.assert_packets("busy", &[]).await;
}

#[tokio::test]
async fn dispatch_deadline_cancels_an_undrained_target() {
    let mut session = Session::new().await;
    session.dispatch("late", json!({"kind":"target","entity_id":7})).await;
    session.assert_accepted("late");
    session.host.control.poll_claims(Instant::now() + Duration::from_secs(2));
    session.assert_outcome("late", Status::Refused, "dispatch_timeout");
    session.drain();
    session.assert_packets("late", &[]).await;
}

#[tokio::test]
async fn target_sent_event_and_terminal_receipt_include_owned_packet_rows() {
    let mut session = Session::new().await;
    session.dispatch("target", json!({"kind":"target","entity_id":7})).await;
    session.assert_accepted("target");
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("target", Status::Unknown, "no_server_receipt_in_protocol");

    let trace = session.packets("command=target").await;
    let rows: Vec<_> = trace["packets"].as_array().unwrap().iter().map(|row| row["n"].clone()).collect();
    assert_eq!(rows.len(), 2);
    let receipt = session.host.control.command("target").unwrap();
    assert_eq!(receipt.evidence.unwrap()["packets"], json!(rows));
    let events = session.host.control.events_after_for_test(0);
    let sent = events.iter().find(|event| event["command"]["id"] == "target" && event["command"]["status"] == "sent").unwrap();
    assert_eq!(sent["command"]["evidence"]["packets"], json!([rows[0]]));
}

#[tokio::test]
async fn camp_toggle_settles_both_receipts_and_records_the_standing_packet() {
    let mut session = Session::new().await;
    session.dispatch("camp", json!({"kind":"camp"})).await;
    session.drain();
    session.host.update_knowledge(&session.gs);
    assert_eq!(session.host.control.command("camp").unwrap().status, Status::Sent);

    session.dispatch("toggle", json!({"kind":"say","text":"/camp"})).await;
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("camp", Status::Unknown, "cancelled");
    let original = session.host.control.command("camp").unwrap();
    assert_eq!(original.evidence.unwrap()["packets"], json!([1, 2]));
    let toggle = session.host.control.command("toggle").unwrap();
    assert_eq!(toggle.status, Status::AppliedLocal);
    assert_eq!(toggle.evidence, Some(json!({"kind":"camp_cancelled","cancels":"camp","packets":[3]})));
    session.assert_packets("toggle", &[OP_SPAWN_APPEARANCE]).await;
    assert!(session.lifecycle.camp_until.lock().unwrap().is_none());
}

#[tokio::test]
async fn a_claimed_off_is_unknown_when_finish_session_wins_before_send() {
    let mut session = Session::new().await;
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    let drain = session.host.command.take_attack_request(Some(session.gs.zone_epoch)).unwrap();
    assert_eq!(drain.explicit.len(), 1);
    session.host.finish_session(&session.gs);
    session.assert_outcome("off", Status::Unknown, "not_ready");
    assert_eq!(session.host.control.command("off").unwrap().evidence, None);
    session.assert_packets("off", &[]).await;
}

#[tokio::test]
async fn priority_stop_and_off_cancel_every_unclaimed_command_of_their_kind() {
    let mut session = Session::new().await;
    session.dispatch("on", json!({"kind":"attack","lease_ms":1000})).await;
    session.dispatch("on-retry", json!({"kind":"attack","lease_ms":1000})).await;
    session.admit("off", json!({"kind":"attack_off"})).await;
    for id in ["on", "on-retry"] {
        session.assert_outcome(id, Status::Refused, "superseded_by_safety_command");
    }
    session.retry_at(Instant::now()).await;
    session.drain();
    session.assert_packets("on", &[]).await;
    session.assert_packets("on-retry", &[]).await;
    session.assert_packets("off", &[OP_AUTO_ATTACK]).await;

    session.admit("move", json!({"kind":"move_for","east":1.0,"north":0.0,"duration_ms":100})).await;
    session.admit("stop", json!({"kind":"stop"})).await;
    session.retry_at(Instant::now()).await;
    session.assert_outcome("move", Status::Refused, "superseded_by_safety_command");
    assert!(session.host.motion.is_none());
}

#[tokio::test]
async fn explicit_off_drains_before_an_ordinary_target() {
    let mut session = Session::new().await;
    session.dispatch("target", json!({"kind":"target","entity_id":7})).await;
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.drain();
    let target = session.packets("command=target").await;
    let off = session.packets("command=off").await;
    assert!(off["packets"][0]["n"].as_u64().unwrap() < target["packets"][0]["n"].as_u64().unwrap());
}

#[tokio::test]
async fn death_fences_an_unclaimed_target_and_leaves_off_and_stop_available() {
    let mut session = Session::new().await;
    session.dispatch("target", json!({"kind":"target","entity_id":7})).await;
    session.gs.cur_hp = -100;
    session.gs.max_hp = 100;
    session.host.control.set_dead(true);
    session.assert_outcome("target", Status::Refused, "dead");
    assert_eq!(session.put("say", json!({"kind":"say","text":"here"})).await, StatusCode::CONFLICT);
    session.assert_outcome("say", Status::Refused, "dead");
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.dispatch("stop", json!({"kind":"stop"})).await;
    session.drain();
    session.assert_packets("target", &[]).await;
    session.assert_packets("off", &[OP_AUTO_ATTACK]).await;
    assert_eq!(session.host.control.command("stop").unwrap().status, Status::AppliedLocal);
}

#[tokio::test]
async fn a_v1_off_reports_in_its_own_batch_with_later_offs_still_queued() {
    let mut session = Session::new().await;
    let tracker = session.host.command.actions();
    let first = tracker.begin("v1_attack_off");
    first.scope(async { assert!(session.host.command.request_attack(false)); }).await;
    for _ in 1..eqoxide_command::EXPLICIT_OFFS_PER_DRAIN {
        assert!(session.host.command.request_attack(false));
    }
    let last = tracker.begin("v1_attack_off");
    last.scope(async { assert!(session.host.command.request_attack(false)); }).await;

    session.drain();
    let events = tracker.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, first.id());
    session.drain();
    let events = tracker.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, last.id());
}

#[tokio::test]
async fn superseded_attack_never_emits_a_lease_expiration() {
    let mut session = Session::new().await;
    session.dispatch("attack", json!({"kind":"attack","lease_ms":1000})).await;
    let deadline = session.host.attack_until.unwrap();
    assert!(session.host.command.request_attack(false));
    session.host.step(&session.gs, Some(&floor()), true, deadline, 0.02);
    assert!(session.host.attack_until.is_none());
    assert!(!session.host.control.events_after_for_test(0).iter()
        .any(|event| event["kind"] == "attack_lease_expired"));
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("attack", Status::Refused, "superseded_by_safety_command");
    session.assert_packets("attack", &[]).await;
}

#[tokio::test]
async fn redundant_v1_on_preserves_the_v2_attack_origin() {
    let mut session = Session::new().await;
    session.dispatch("attack", json!({"kind":"attack","lease_ms":1000})).await;
    session.drain();
    assert!(session.host.command.request_attack(true));
    session.drain();
    session.dispatch("renew", json!({"kind":"attack","lease_ms":1000})).await;
    let receipt = session.host.control.command("renew").unwrap();
    assert_eq!(receipt.status, Status::AppliedLocal);
    assert_eq!(receipt.evidence.unwrap()["extends"], "attack");
    session.assert_packets("renew", &[]).await;
}

#[tokio::test]
async fn failed_world_reconnect_leaves_a_zone_end_reason_for_queued_offs() {
    let mut session = Session::new().await;
    session.dispatch("queued", json!({"kind":"attack_off"})).await;

    // The old stream retires and the reconnect fails before there is a new snapshot/epoch.
    session.action_loop.command_state().depart_attack_zone(session.gs.zone_epoch);
    session.dispatch("after-handoff", json!({"kind":"attack_off"})).await;
    session.host.finish_session(&session.gs);
    for id in ["queued", "after-handoff"] {
        session.assert_outcome(id, Status::Refused, "stale_zone_epoch_before_dispatch");
        session.assert_packets(id, &[]).await;
    }
}

#[tokio::test]
async fn an_unclassified_local_target_refusal_is_not_a_server_refusal() {
    let mut session = Session::new().await;
    session.dispatch("target", json!({"kind":"target","entity_id":7})).await;
    session.host.command.actions().set_zone_epoch(session.gs.zone_epoch);
    assert_eq!(session.host.command.take_target(), Some(7));
    session.host.command.refuse_drained(eqoxide_command::Action::CombatTarget, "local_target_check");
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("target", Status::Unknown, "tracking_lost");
    assert_eq!(session.host.control.command("target").unwrap().detail.as_deref(), Some("local_target_check"));
    session.assert_packets("target", &[]).await;
}

#[tokio::test]
async fn a_sit_cancelled_before_claim_cannot_send_its_attack_off() {
    let mut session = Session::new().await;
    session.engage();
    session.dispatch("sit", json!({"kind":"sit"})).await;
    session.host.control.poll_claims(Instant::now() + Duration::from_secs(2));
    session.drain();
    session.assert_outcome("sit", Status::Refused, "dispatch_timeout");
    session.assert_packets("sit", &[]).await;
    assert!(session.gs.auto_attack);
    assert!(!session.gs.sitting);
}

#[tokio::test]
async fn a_mailbox_that_frees_leaves_the_claim_deadline_in_force() {
    let mut session = Session::new().await;
    assert!(session.host.command.request_sit(false));
    session.dispatch("sit", json!({"kind":"sit"})).await;
    session.assert_accepted("sit");
    session.drain();
    session.retry_at(Instant::now()).await;
    session.host.control.poll_claims(Instant::now() + Duration::from_secs(2));
    session.assert_outcome("sit", Status::Refused, "dispatch_timeout");
    session.drain();
    session.assert_packets("sit", &[]).await;
}

#[tokio::test]
async fn a_fenced_loot_execution_closes_without_taking_more_items() {
    let mut session = Session::new().await;
    let mut corpse = make_entity(9, "a corpse", 0.0, 0.0, 0.0, true);
    corpse.dead = true;
    session.gs.upsert_entity(corpse);
    session.gs.automatic_loot = false;
    session.dispatch("loot", json!({"kind":"loot","entity_id":9})).await;
    session.drain();
    session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
    let mut loot = LootFixture::default();
    loot.tick(&mut session.stream, &mut session.gs);
    let mut open = vec![0; 20];
    open[0] = 1;
    loot.receive_traced(&mut session.stream, &mut session.gs, OP_MONEY_ON_CORPSE, &open);
    session.drain();
    session.host.update_knowledge(&session.gs);
    let receipt = session.host.control.command("loot").unwrap();
    assert_eq!(receipt.status, Status::Confirmed);

    session.host.step(&session.gs, None, false, Instant::now(), 0.02);
    loot.receive_catalog_item(&mut session.gs);
    loot.tick(&mut session.stream, &mut session.gs);
    loot.tick(&mut session.stream, &mut session.gs);
    let rows = session.packets("command=loot").await;
    let opcodes: Vec<_> = rows["packets"].as_array().unwrap().iter()
        .map(|row| row["opcode"].as_u64().unwrap() as u16).collect();
    assert_eq!(opcodes, [OP_LOOT_REQUEST, OP_MONEY_ON_CORPSE, OP_END_LOOT_REQUEST]);
    assert_eq!(session.host.control.command("loot").unwrap().evidence, receipt.evidence);
}

#[tokio::test]
async fn review_timed_out_off_leaves_attack_on_without_a_lease() {
    let mut session = Session::new().await;
    session.dispatch("attack", json!({"kind":"attack","lease_ms":5000})).await;
    session.drain();
    session.host.update_knowledge(&session.gs);
    let deadline = session.host.attack_until.unwrap();

    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.host.control.poll_claims(Instant::now() + Duration::from_secs(2));
    session.host.step(&session.gs, Some(&floor()), true, deadline - Duration::from_secs(1), 0.02);
    session.assert_outcome("off", Status::Refused, "dispatch_timeout");
    assert!(session.gs.auto_attack);
    assert_eq!(session.host.attack_until, Some(deadline));
}

#[tokio::test]
async fn review_timed_out_off_swallows_a_halt_off() {
    let mut session = Session::new().await;
    session.engage();
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.host.control.poll_claims(Instant::now() + Duration::from_secs(2));
    session.host.halt("not_ready", None);
    session.drain();
    assert!(!session.gs.auto_attack);
    session.assert_outcome("off", Status::Refused, "dispatch_timeout");
    session.assert_packets("off", &[]).await;
    let packets = session.packets("raw=1").await;
    let rows = attack_rows(&packets);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["payload_hex"], "00000000");
    assert!(rows[1]["command_id"].is_null());
}

#[tokio::test]
async fn priority_off_claims_before_camp() {
    let mut session = Session::new().await;
    session.dispatch("camp", json!({"kind":"camp"})).await;
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.drain();
    let off = session.packets("command=off").await;
    let camp = session.packets("command=camp").await;
    assert!(off["packets"][0]["n"].as_u64().unwrap() < camp["packets"][0]["n"].as_u64().unwrap());
    assert_eq!(camp["packets"][0]["opcode"], OP_CAMP);
}

#[tokio::test]
async fn camp_behind_a_running_legacy_camp_settles_without_sending() {
    let mut session = Session::new().await;
    session.host.command.request_camp(eqoxide_ipc::CampCmd::Start);
    session.drain();
    let initial = *session.lifecycle.camp_until.lock().unwrap();
    session.dispatch("camp", json!({"kind":"camp"})).await;
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("camp", Status::Unknown, "tracking_lost");
    let receipt = session.host.control.command("camp").unwrap();
    assert_eq!(receipt.detail.as_deref(), Some("A camp was already running."));
    assert_eq!(*session.lifecycle.camp_until.lock().unwrap(), initial);
    session.assert_packets("camp", &[]).await;
}

#[tokio::test]
async fn network_owner_refuses_unclaimed_target_when_death_snapshot_has_not_reached_host() {
    let mut session = Session::new().await;
    session.dispatch("target", json!({"kind":"target","entity_id":7})).await;
    session.gs.player_dead = true;
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("target", Status::Refused, "dead");
    session.assert_packets("target", &[]).await;
}

async fn loot_session() -> Session {
    let mut session = Session::new().await;
    let mut corpse = make_entity(9, "a corpse", 0.0, 0.0, 0.0, true);
    corpse.dead = true;
    session.gs.upsert_entity(corpse);
    session.gs.automatic_loot = false;
    session
}

#[tokio::test]
async fn loot_reply_only_settles_the_execution_that_sent_the_open() {
    for legacy in [false, true] {
        let mut session = loot_session().await;
        let mut loot = LootFixture::default();
        if legacy {
            assert!(session.host.command.request_loot(9));
        } else {
            session.dispatch("first", json!({"kind":"loot","entity_id":9})).await;
        }
        session.drain();
        session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
        loot.tick(&mut session.stream, &mut session.gs);
        let mut reply = vec![0; 20];
        reply[0] = 1;
        loot.receive_traced(&mut session.stream, &mut session.gs, OP_MONEY_ON_CORPSE, &reply);
        session.drain();
        session.host.update_knowledge(&session.gs);

        if legacy {
            session.dispatch("next", json!({"kind":"loot","entity_id":9})).await;
            session.drain();
        } else {
            assert_eq!(session.put("too-early", json!({"kind":"loot","entity_id":9})).await, StatusCode::CONFLICT);
        }
        reply[0] = 6;
        loot.receive_traced(&mut session.stream, &mut session.gs, OP_MONEY_ON_CORPSE, &reply);
        session.drain();
        session.host.update_knowledge(&session.gs);
        if legacy {
            session.assert_accepted("next");
            session.assert_packets("next", &[]).await;
        }

        // Close the first execution, then verify the queued request still gets its own verdict.
        session.gs.loot_last_activity = Some(Instant::now() - Duration::from_secs(3));
        loot.tick(&mut session.stream, &mut session.gs);
        loot.receive_traced(&mut session.stream, &mut session.gs, OP_LOOT_COMPLETE, &[]);
        if !legacy {
            session.dispatch("next", json!({"kind":"loot","entity_id":9})).await;
            session.drain();
        }
        session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
        loot.tick(&mut session.stream, &mut session.gs);
        loot.receive_traced(&mut session.stream, &mut session.gs, OP_MONEY_ON_CORPSE, &reply);
        session.drain();
        session.host.update_knowledge(&session.gs);
        assert_eq!(session.host.control.command("next").unwrap().status, Status::Sent);
        reply[0] = 1;
        loot.receive_traced(&mut session.stream, &mut session.gs, OP_MONEY_ON_CORPSE, &reply);
        session.drain();
        session.host.update_knowledge(&session.gs);
        assert_eq!(session.host.control.command("next").unwrap().status, Status::Confirmed);
    }
}

#[tokio::test]
async fn network_death_stops_loot_takes_but_sends_the_cleanup_close() {
    let mut session = loot_session().await;
    let mut loot = LootFixture::default();
    session.dispatch("loot", json!({"kind":"loot","entity_id":9})).await;
    session.drain();
    session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
    loot.tick(&mut session.stream, &mut session.gs);
    let mut reply = vec![0; 20];
    reply[0] = 1;
    loot.receive_traced(&mut session.stream, &mut session.gs, OP_MONEY_ON_CORPSE, &reply);
    loot.receive_catalog_item(&mut session.gs);
    session.gs.player_dead = true;
    loot.tick(&mut session.stream, &mut session.gs);
    let trace = session.packets("command=loot").await;
    let rows: Vec<_> = trace["packets"].as_array().unwrap().iter()
        .map(|row| row["opcode"].as_u64().unwrap() as u16).collect();
    assert_eq!(rows, [OP_LOOT_REQUEST, OP_MONEY_ON_CORPSE, OP_END_LOOT_REQUEST]);
}

#[tokio::test]
async fn review2_timed_out_off_does_not_send_until_lease_expiry() {
    let mut session = Session::new().await;
    session.dispatch("attack", json!({"kind":"attack","lease_ms":5000})).await;
    session.drain();
    session.host.update_knowledge(&session.gs);
    let deadline = session.host.attack_until.unwrap();

    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.host.control.poll_claims(Instant::now() + Duration::from_secs(2));
    session.drain();
    session.assert_outcome("off", Status::Refused, "dispatch_timeout");
    assert!(session.gs.auto_attack);
    assert_eq!(
        session.host.command.start_or_renew_attack(false),
        eqoxide_command::AttackStart::Renewed(Some("attack".into())),
    );
    session.assert_packets("off", &[]).await;
    assert_eq!(attack_rows(&session.packets("raw=1").await).len(), 1);

    session.host.step(&session.gs, Some(&floor()), true, deadline, 0.02);
    session.drain();
    session.drain();
    assert!(!session.gs.auto_attack);
    let packets = session.packets("raw=1").await;
    let rows = attack_rows(&packets);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["payload_hex"], "00000000");
    assert!(rows[1]["command_id"].is_null());
}

#[tokio::test]
async fn network_death_cancels_claimed_loot_before_its_open() {
    let mut session = loot_session().await;
    let mut loot = LootFixture::default();
    session.dispatch("loot", json!({"kind":"loot","entity_id":9})).await;
    session.drain();
    assert_eq!(session.gs.pending_loot.len(), 1);
    session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));

    session.gs.player_dead = true;
    loot.tick(&mut session.stream, &mut session.gs);
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("loot", Status::Unknown, "dead");
    assert!(session.gs.pending_loot.is_empty());
    session.assert_packets("loot", &[]).await;

    session.gs.player_dead = false;
    loot.tick(&mut session.stream, &mut session.gs);
    session.assert_packets("loot", &[]).await;
}

#[tokio::test]
async fn camp_toggle_cancels_a_queued_start_without_sending() {
    let mut session = Session::new().await;
    session.dispatch("camp", json!({"kind":"camp"})).await;
    session.assert_accepted("camp");

    session.dispatch("toggle", json!({"kind":"say","text":"/camp"})).await;
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("camp", Status::Refused, "cancelled");
    let toggle = session.host.control.command("toggle").unwrap();
    assert_eq!(toggle.status, Status::AppliedLocal);
    assert_eq!(toggle.evidence, Some(json!({"kind":"camp_cancelled","cancels":"camp","packets":[]})));
    assert!(session.lifecycle.camp_until.lock().unwrap().is_none());
    session.assert_packets("camp", &[]).await;
    session.assert_packets("toggle", &[]).await;
}

/// An RoF2 `CombatDamage_Struct`: target@0, source@2, type@4, spellid@5, damage@9.
fn damage_packet(target: u16, source: u16, kind: u8, spell: u32, amount: i32) -> Vec<u8> {
    let mut payload = vec![0u8; 23];
    payload[0..2].copy_from_slice(&target.to_le_bytes());
    payload[2..4].copy_from_slice(&source.to_le_bytes());
    payload[4] = kind;
    payload[5..9].copy_from_slice(&spell.to_le_bytes());
    payload[9..13].copy_from_slice(&amount.to_le_bytes());
    payload
}
const MELEE: u32 = 0xFFFF;
const SLASH: u8 = 1;

impl Session {
    /// Start attack through `target` then `attack`, drained, then ACK the on `acked_ago` before now.
    async fn attack_started_acked(&mut self, acked_ago: Duration) -> u64 {
        self.dispatch("tgt", json!({"kind":"target","entity_id":7})).await;
        self.drain();
        self.host.update_knowledge(&self.gs);
        self.dispatch("attack", json!({"kind":"attack","lease_ms":5000})).await;
        self.drain();
        self.host.update_knowledge(&self.gs);
        let receipt = self.host.control.command("attack").unwrap();
        assert_eq!(receipt.status, Status::Sent, "{receipt:?}");
        let on_row = receipt.evidence.as_ref().unwrap()["packets"][0].as_u64().unwrap();
        ack_all_reliable(&mut self.stream, Instant::now() - acked_ago);
        on_row
    }

    async fn attack_started(&mut self) -> u64 {
        self.attack_started_acked(Duration::from_secs(1)).await
    }

    fn hit(&mut self, target: u16, source: u16, kind: u8, spell: u32, amount: i32) -> u64 {
        receive_gameplay_packet(&mut self.action_loop, &mut self.stream, &mut self.gs, OP_DAMAGE,
            &damage_packet(target, source, kind, spell, amount)).unwrap()
    }

    fn swing(&mut self, target: u16, source: u16, spell: u32, amount: i32) -> u64 {
        self.hit(target, source, SLASH, spell, amount)
    }

    /// Let the riposte hold pass, run the network tick's evidence step, and publish.
    fn settle(&mut self) {
        settle_attack_evidence(&mut self.action_loop, &self.stream, &self.gs);
        self.host.update_knowledge(&self.gs);
    }

    fn attack_status(&self) -> Status {
        self.host.control.command("attack").unwrap().status
    }
}

/// Design A2.4 / B2 `attack`: the first `OP_Damage` from self at the target bound when the on was
/// sent, a weapon swing, at least 400 ms after the on was ACKed, confirms the attack that turned
/// attack on once no riposte notice follows it. Its evidence names the target and the `target`
/// command, and lists the on and the swing.
#[tokio::test]
async fn an_attack_is_confirmed_by_its_first_attributed_swing() {
    let mut session = Session::new().await;
    let on_row = session.attack_started().await;
    let swing_row = session.swing(7, 1, MELEE, 5);
    let combat_id = session.gs.combat_records.back().unwrap().id;
    settle_attack_evidence_now(&mut session.action_loop, &session.stream, &session.gs);
    session.host.update_knowledge(&session.gs);
    assert_eq!(session.attack_status(), Status::Sent, "held for a riposte notice first");
    session.swing(7, 1, MELEE, 6);         // a second swing does not replace the first
    // The network tick settles it once the hold passes.
    age_attack_candidate(&mut session.action_loop);
    session.drain();
    session.host.update_knowledge(&session.gs);
    let receipt = session.host.control.command("attack").unwrap();
    assert_eq!(receipt.status, Status::Confirmed, "{receipt:?}");
    let evidence = receipt.evidence.unwrap();
    assert_eq!(evidence["kind"], "attributed_swing");
    assert_eq!(evidence["target_entity"], 7);
    assert_eq!(evidence["target_command"], "tgt");
    assert_eq!(evidence["combat_id"], combat_id);
    assert_eq!(evidence["packets"], json!([on_row, swing_row]));
    // What a consumer needs to judge it: the ACK was dated 1 s before the swing, and no loss.
    let ack_to_swing = evidence["ack_to_swing_ms"].as_u64().unwrap();
    assert!((1000..1500).contains(&ack_to_swing), "{evidence}");
    assert_eq!(evidence["loss_since_on"], json!({"inbound_gaps": 0, "resent": 0}));
    // The target command itself proves nothing on its own: it stays `sent` → `unknown`.
    assert_ne!(session.host.control.command("tgt").unwrap().status, Status::Confirmed);
}

/// Nothing but an attributable swing confirms: not before the on is ACKed, not a spell, not
/// another target or source, not a damage shield, archery or a special attack. A miss is a
/// swing, and every weapon damage type counts.
#[tokio::test]
async fn only_an_attributable_swing_confirms_an_attack() {
    for kind in [0u8, 1, 4, 36] {
        let mut session = Session::new().await;
        session.dispatch("tgt", json!({"kind":"target","entity_id":7})).await;
        session.drain();
        session.host.update_knowledge(&session.gs);
        session.dispatch("attack", json!({"kind":"attack","lease_ms":5000})).await;
        session.drain();
        session.swing(7, 1, MELEE, 5);     // before the on is ACKed
        session.settle();
        assert_eq!(session.attack_status(), Status::Sent, "before the ack");
        ack_all_reliable(&mut session.stream, Instant::now() - Duration::from_secs(1));

        session.swing(7, 1, 13, 40);       // a spell from self at the target
        session.swing(9, 1, MELEE, 5);     // a swing at another entity
        session.swing(1, 7, MELEE, 5);     // the target hitting self
        session.swing(7, 5, MELEE, 5);     // someone else hitting the target
        session.hit(7, 1, 246, MELEE, 3);  // self's damage shield
        session.hit(7, 1, 7, MELEE, 9);    // archery
        session.hit(7, 1, 30, MELEE, 9);   // a kick
        session.hit(7, 1, 2, MELEE, 9);    // not a weapon type
        session.hit(7, 1, kind, MELEE, -9); // an unknown result
        session.hit(7, 1, 0, 0, -4);       // a spell damage shield's feedback reads as a dodge
        session.hit(7, 1, kind, MELEE, -1); // an avoided swing is not counted either
        session.settle();
        assert_eq!(session.attack_status(), Status::Sent, "type {kind}");

        session.hit(7, 1, kind, MELEE, 0); // a miss by self at the target is a swing
        session.settle();
        assert_eq!(session.attack_status(), Status::Confirmed, "type {kind}");
    }
}

/// The server ACKs on receipt but may roll a swing of the previous attack before it handles the
/// on, so a swing within `Combat:MinHastedDelay` (400 ms) of the ACK is not attributed.
#[tokio::test]
async fn a_swing_too_soon_after_the_on_is_acked_is_not_attributed() {
    let mut session = Session::new().await;
    session.attack_started_acked(Duration::from_millis(100)).await;
    session.swing(7, 1, MELEE, 5);
    session.settle();
    assert_eq!(session.attack_status(), Status::Sent);
}

/// Native sends a riposte counter-hit before the target's `DMG_RIPOSTED` notice. The notice
/// discards the held counter-hit; a later swing still confirms.
#[tokio::test]
async fn a_riposte_counter_hit_is_not_attributed() {
    let mut session = Session::new().await;
    session.attack_started().await;
    session.swing(7, 1, MELEE, 5);         // the counter-hit...
    session.swing(1, 7, MELEE, -3);        // ...then the notice that self riposted the target
    session.settle();
    assert_eq!(session.attack_status(), Status::Sent);
    let swing_row = session.swing(7, 1, MELEE, 5);
    session.settle();
    let receipt = session.host.control.command("attack").unwrap();
    assert_eq!(receipt.status, Status::Confirmed, "{receipt:?}");
    assert_eq!(receipt.evidence.unwrap()["packets"][1], swing_row);
}

/// An OutOfOrder ACK says the on arrived behind a gap, not that the server handled it: only the
/// cumulative ACK starts the clock.
#[tokio::test]
async fn an_out_of_order_ack_does_not_time_a_swing() {
    let mut session = Session::new().await;
    session.dispatch("tgt", json!({"kind":"target","entity_id":7})).await;
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.dispatch("attack", json!({"kind":"attack","lease_ms":5000})).await;
    session.drain();
    out_of_order_ack_all(&mut session.stream, Instant::now() - Duration::from_secs(1));
    session.swing(7, 1, MELEE, 5);
    session.settle();
    assert_eq!(session.attack_status(), Status::Sent);
    ack_all_reliable(&mut session.stream, Instant::now() - Duration::from_secs(1));
    session.swing(7, 1, MELEE, 5);
    session.settle();
    assert_eq!(session.attack_status(), Status::Confirmed);
}

/// A packet delivered across an inbound gap may be a retransmitted swing from before the on, and
/// a gap after a held swing may hide its riposte notice: neither confirms.
#[tokio::test]
async fn an_inbound_gap_disqualifies_swings() {
    let mut session = Session::new().await;
    session.attack_started().await;
    note_inbound_gap(&mut session.stream);
    session.swing(7, 1, MELEE, 5);
    session.settle();
    assert_eq!(session.attack_status(), Status::Sent, "a gap since the on");

    let mut session = Session::new().await;
    session.attack_started().await;
    session.swing(7, 1, MELEE, 5);
    note_inbound_gap(&mut session.stream);
    session.settle();
    assert_eq!(session.attack_status(), Status::Sent, "a gap while the swing was held");

    // A hole already open when the on goes out: its filler adds no new gap, but may be a resent
    // swing of the previous attack.
    let mut session = Session::new().await;
    open_inbound_hole(&mut session.stream);
    session.attack_started().await;
    session.swing(7, 1, MELEE, 5);
    session.settle();
    assert_eq!(session.attack_status(), Status::Sent, "a hole open at the on");
}

/// A deletion is seen when its packet arrives: a same-named spawn reusing the ID before the
/// next tick is not the attack's target.
#[tokio::test]
async fn a_deleted_target_ends_the_window_before_the_id_is_reused() {
    let mut session = Session::new().await;
    session.attack_started().await;
    receive_gameplay_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_DELETE_SPAWN, &7u32.to_le_bytes());
    session.gs.upsert_entity(make_entity(7, "a rat", 0.0, 0.0, 0.0, true));
    session.gs.target_id = Some(7);
    session.swing(7, 1, MELEE, 5);
    session.settle();
    session.assert_outcome("attack", Status::Unknown, "no_server_evidence_within_window");
}

/// A held swing does not confirm once the target changed before the tick.
#[tokio::test]
async fn a_held_swing_does_not_confirm_after_a_retarget() {
    let mut session = Session::new().await;
    session.gs.upsert_entity(make_entity(9, "a bat", 0.0, 0.0, 0.0, true));
    session.attack_started().await;
    session.swing(7, 1, MELEE, 5);
    session.gs.target_id = Some(9);
    session.settle();
    session.assert_outcome("attack", Status::Unknown, "no_server_evidence_within_window");
}

/// A legacy on while the attack still waits for its swing could be the one the server acted on.
#[tokio::test]
async fn a_legacy_on_before_the_swing_ends_the_window() {
    let mut session = Session::new().await;
    session.attack_started().await;
    assert!(session.host.command.request_attack(true));
    session.drain();
    session.swing(7, 1, MELEE, 5);
    session.settle();
    session.assert_outcome("attack", Status::Unknown, "no_server_evidence_within_window");
}

/// The evidence names the `target` command only if the target it set is still the target when
/// the on is sent: a UI or automatic retarget in between names none.
#[tokio::test]
async fn an_attack_names_only_the_target_command_that_set_its_target() {
    let mut session = Session::new().await;
    session.gs.upsert_entity(make_entity(9, "a bat", 0.0, 0.0, 0.0, true));
    session.dispatch("tgt", json!({"kind":"target","entity_id":7})).await;
    session.drain();
    session.gs.target_id = Some(9);
    session.host.update_knowledge(&session.gs);
    session.dispatch("attack", json!({"kind":"attack","lease_ms":5000})).await;
    session.drain();
    ack_all_reliable(&mut session.stream, Instant::now() - Duration::from_secs(1));
    session.swing(9, 1, MELEE, 5);
    session.settle();
    let receipt = session.host.control.command("attack").unwrap();
    assert_eq!(receipt.status, Status::Confirmed, "{receipt:?}");
    let evidence = receipt.evidence.unwrap();
    assert_eq!((evidence["target_entity"].clone(), evidence["target_command"].clone()), (json!(9), Value::Null));
}

/// A spell's damage can look like a weapon swing, so no swing counts near a cast: one sent since
/// shortly before the on, or one that just ended.
#[tokio::test]
async fn a_swing_near_a_cast_is_not_attributed() {
    let mut session = Session::new().await;
    session.attack_started().await;
    session.gs.spell_cast_sent_at = Some(Instant::now());
    session.swing(7, 1, MELEE, 5);
    session.settle();
    assert_eq!(session.attack_status(), Status::Sent, "a cast sent after the on");

    let mut session = Session::new().await;
    session.attack_started().await;
    session.gs.ended_cast_spell = Some((13, Instant::now()));
    session.swing(7, 1, MELEE, 5);
    session.settle();
    assert_eq!(session.attack_status(), Status::Sent, "a cast that just ended");

    let mut session = Session::new().await;
    session.attack_started().await;
    session.gs.casting = Some(eqoxide_core::game_state::CastState {
        spell_id: 13, started: Instant::now() - Duration::from_secs(5), cast_ms: 10_000,
    });
    session.swing(7, 1, MELEE, 5);
    session.settle();
    assert_eq!(session.attack_status(), Status::Sent, "a cast in progress");

    let mut session = Session::new().await;
    session.gs.spell_cast_sent_at = Some(Instant::now() - Duration::from_secs(5));
    session.attack_started().await;
    session.swing(7, 1, MELEE, 5);
    session.settle();
    assert_eq!(session.attack_status(), Status::Confirmed, "a cast long before the on");
}

/// A swing in another zone than the on's is not the attack's.
#[tokio::test]
async fn a_swing_in_another_zone_is_not_attributed() {
    let mut session = Session::new().await;
    session.attack_started().await;
    session.gs.zone_epoch += 1;
    session.swing(7, 1, MELEE, 5);
    settle_attack_evidence_now(&mut session.action_loop, &session.stream, &session.gs);
    session.gs.zone_epoch -= 1;
    session.settle();
    assert_eq!(session.attack_status(), Status::Sent);
}

/// A retarget ends the originating attack's evidence window: it ends `unknown` /
/// `no_server_evidence_within_window`, a swing at the new target confirms nothing, and a later
/// legacy on does not rebind a target to it.
#[tokio::test]
async fn a_retarget_ends_the_attack_evidence_window() {
    let mut session = Session::new().await;
    session.gs.upsert_entity(make_entity(9, "a bat", 0.0, 0.0, 0.0, true));
    session.attack_started().await;
    session.dispatch("retarget", json!({"kind":"target","entity_id":9})).await;
    session.drain();
    session.settle();
    session.assert_outcome("attack", Status::Unknown, "no_server_evidence_within_window");
    assert!(session.host.command.request_attack(true));
    session.drain();
    assert_eq!(session.host.command.attack_wire().target, None, "a legacy on binds nothing");
    session.swing(9, 1, MELEE, 5);
    session.settle();
    session.assert_outcome("attack", Status::Unknown, "no_server_evidence_within_window");
}

/// The bound spawn ID reused by another spawn is not the target the attack started at.
#[tokio::test]
async fn a_reused_spawn_id_ends_the_attack_evidence_window() {
    let mut session = Session::new().await;
    session.attack_started().await;
    session.gs.remove_entity(7);
    session.gs.upsert_entity(make_entity(7, "a bat", 0.0, 0.0, 0.0, true));
    session.gs.target_id = Some(7);
    session.settle();
    session.assert_outcome("attack", Status::Unknown, "no_server_evidence_within_window");
}

/// The confirmation travels with the event: attack turned off before the host next reads it
/// still leaves the full evidence.
#[tokio::test]
async fn an_attack_confirmed_then_turned_off_keeps_its_evidence() {
    let mut session = Session::new().await;
    session.attack_started().await;
    session.swing(7, 1, MELEE, 5);
    settle_attack_evidence(&mut session.action_loop, &session.stream, &session.gs);
    assert!(session.host.command.request_attack(false));
    session.drain();
    session.host.update_knowledge(&session.gs);
    let receipt = session.host.control.command("attack").unwrap();
    assert_eq!(receipt.status, Status::Confirmed, "{receipt:?}");
    let evidence = receipt.evidence.unwrap();
    assert_eq!((evidence["target_entity"].clone(), evidence["target_command"].clone()), (json!(7), json!("tgt")));
}

/// Attack ends at lease expiry with no attributed swing: the evidence window lapsed, and the
/// attack ends `unknown` with `no_server_evidence_within_window`. A later swing changes nothing.
#[tokio::test]
async fn an_attack_that_ends_without_a_swing_is_unknown() {
    let mut session = Session::new().await;
    let floor = floor();
    session.gs.world.zone_name = "synthetic".into();
    session.attack_started().await;
    let end = session.host.attack_until.unwrap();
    session.host.step(&session.gs, Some(&floor), true, end + Duration::from_millis(1), 0.02);
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("attack", Status::Unknown, "no_server_evidence_within_window");
    session.swing(7, 1, MELEE, 5);
    session.settle();
    session.assert_outcome("attack", Status::Unknown, "no_server_evidence_within_window");
}

/// A swing held when attack ends is dropped with it.
#[tokio::test]
async fn a_held_swing_is_dropped_when_attack_ends() {
    let mut session = Session::new().await;
    session.attack_started().await;
    session.swing(7, 1, MELEE, 5);
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.drain();
    session.settle();
    session.assert_outcome("attack", Status::Unknown, "superseded_by_safety_command");
}

/// An explicit `attack_off` before any swing ends the claimed attack `unknown` /
/// `superseded_by_safety_command` (A2.3: a cancel that loses to a claim is `unknown`).
#[tokio::test]
async fn an_attack_off_before_any_swing_supersedes_the_attack() {
    let mut session = Session::new().await;
    session.attack_started().await;
    session.dispatch("off", json!({"kind":"attack_off"})).await;
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("attack", Status::Unknown, "superseded_by_safety_command");
}

/// A renewal never takes the confirmation: only the attack that turned attack on is confirmed,
/// and the renewal stays `applied_local` / `lease_extended`.
#[tokio::test]
async fn a_renewal_is_never_confirmed_by_a_swing() {
    let mut session = Session::new().await;
    session.attack_started().await;
    session.dispatch("renew", json!({"kind":"attack","lease_ms":5000})).await;
    session.swing(7, 1, MELEE, 5);
    session.settle();
    assert_eq!(session.attack_status(), Status::Confirmed);
    let renew = session.host.control.command("renew").unwrap();
    assert_eq!((renew.status, renew.evidence.unwrap()["kind"].clone()),
        (Status::AppliedLocal, json!("lease_extended")));
}

/// Coordination, P3: a tagged buy whose echo key (merchant, slot) matches a recent UI buy cannot
/// be attributed, since the echo carries no token. It ends `unknown` / `attribution_ambiguous`,
/// never `confirmed`, and the echo is not listed as its evidence.
#[tokio::test]
async fn a_buy_echo_shared_with_a_ui_buy_is_ambiguous() {
    let mut session = Session::new().await;
    assert!(session.host.command.request_merchant_buy(8, 2));
    session.dispatch("buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    let mut echo = vec![0u8; 32];
    echo[0..4].copy_from_slice(&8u32.to_le_bytes());
    echo[8..12].copy_from_slice(&2u32.to_le_bytes());
    let echo_row = receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_PLAYER_BUY, &echo).unwrap();
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    session.assert_outcome("buy", Status::Unknown, "attribution_ambiguous");
    let packets = session.host.control.command("buy").unwrap().evidence
        .and_then(|e| e["packets"].as_array().cloned()).unwrap_or_default();
    assert!(!packets.contains(&json!(echo_row)), "the shared echo is not the tagged buy's evidence");
}

/// Without a UI buy of the same key, the echo is the tagged buy's own and confirms it.
#[tokio::test]
async fn a_buy_echo_with_no_ui_buy_confirms() {
    let mut session = Session::new().await;
    session.dispatch("buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    let mut echo = vec![0u8; 32];
    echo[0..4].copy_from_slice(&8u32.to_le_bytes());
    echo[8..12].copy_from_slice(&2u32.to_le_bytes());
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_PLAYER_BUY, &echo);
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    assert_eq!(session.host.control.command("buy").unwrap().status, Status::Confirmed);
}

/// A legacy open that times out, then its defensive close: answered when `close_acked`, else
/// timed out too. Returns the fixture for the next session.
async fn legacy_open_timed_out(session: &mut Session, close_acked: bool) -> LootFixture {
    let mut loot = LootFixture::default();
    assert!(session.host.command.request_loot(9));
    session.drain();
    session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
    loot.tick(&mut session.stream, &mut session.gs);
    session.gs.loot_last_activity = Some(Instant::now() - Duration::from_secs(6));
    loot.tick(&mut session.stream, &mut session.gs);
    session.drain();
    if close_acked {
        loot.receive(&mut session.gs, OP_LOOT_COMPLETE, vec![]);
    } else {
        session.gs.loot_defensive_close_at = Some(Instant::now() - Duration::from_secs(6));
        loot.tick(&mut session.stream, &mut session.gs);
    }
    session.drain();
    loot
}

/// Queue the tagged loot `next` on corpse 9, opened, and deliver a reply with `response`.
async fn tagged_loot_reply(session: &mut Session, loot: &mut LootFixture, response: u8) -> Option<u64> {
    session.dispatch("next", json!({"kind":"loot","entity_id":9})).await;
    session.drain();
    session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
    loot.tick(&mut session.stream, &mut session.gs);
    let mut reply = vec![0; 20];
    reply[0] = response;
    let row = loot.receive_traced(&mut session.stream, &mut session.gs, OP_MONEY_ON_CORPSE, &reply);
    session.drain();
    session.host.update_knowledge(&session.gs);
    row
}

/// Coordination, P1: a legacy loot open that timed out, with its defensive close unacked too,
/// may still have its reply in flight, and a reply carries no corpse ID. A tagged loot opened in
/// that window ends `unknown` / `attribution_ambiguous` on a reply, never `confirmed`, and the
/// reply is not listed as its evidence.
#[tokio::test]
async fn a_loot_opened_after_a_timed_out_legacy_open_is_ambiguous() {
    let mut session = loot_session().await;
    let mut loot = legacy_open_timed_out(&mut session, false).await;
    session.dispatch("next", json!({"kind":"loot","entity_id":9})).await;
    session.drain();
    session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
    loot.tick(&mut session.stream, &mut session.gs);
    let mut reply = [0; 20];
    reply[0] = 1;
    let row = loot.receive_traced(&mut session.stream, &mut session.gs, OP_MONEY_ON_CORPSE, &reply);
    assert!(!session.gs.loot_confirmed);
    loot.receive_catalog_item(&mut session.gs);
    loot.tick(&mut session.stream, &mut session.gs);
    session.assert_packets("next", &[OP_LOOT_REQUEST, OP_END_LOOT_REQUEST]).await;
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("next", Status::Unknown, "attribution_ambiguous");
    let packets = session.host.control.command("next").unwrap().evidence
        .and_then(|e| e["packets"].as_array().cloned()).unwrap_or_default();
    assert!(!packets.contains(&json!(row.unwrap())), "the reply is not the tagged loot's evidence");
    loot.receive_traced(&mut session.stream, &mut session.gs, OP_LOOT_COMPLETE, &[]);
    assert!(!session.gs.loot_session_active);
    assert_transaction_block(&session, json!({"command":"next","reason":"attribution_ambiguous"}));
}

/// A refusal in that window could be the legacy open's late refusal just the same.
#[tokio::test]
async fn a_loot_refused_after_a_timed_out_legacy_open_is_ambiguous() {
    let mut session = loot_session().await;
    let mut loot = legacy_open_timed_out(&mut session, false).await;
    tagged_loot_reply(&mut session, &mut loot, 0).await;
    session.assert_outcome("next", Status::Unknown, "attribution_ambiguous");
}

/// Once the defensive close is acked, the server has already sent any reply to the legacy open,
/// so the next tagged loot's reply is its own.
#[tokio::test]
async fn a_loot_opened_after_an_acked_defensive_close_confirms() {
    let mut session = loot_session().await;
    let mut loot = legacy_open_timed_out(&mut session, true).await;
    tagged_loot_reply(&mut session, &mut loot, 1).await;
    assert_eq!(session.host.control.command("next").unwrap().status, Status::Confirmed);
}

/// Design A2.1: a timed-out v2 open's late reply is as indistinguishable as a legacy one's, so a
/// v2 open whose defensive close also times out opens the window too.
#[tokio::test]
async fn a_timed_out_tagged_open_also_opens_the_window() {
    let mut session = loot_session().await;
    let mut loot = legacy_open_timed_out(&mut session, true).await;
    session.dispatch("first", json!({"kind":"loot","entity_id":9})).await;
    session.drain();
    session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
    loot.tick(&mut session.stream, &mut session.gs);
    session.gs.loot_last_activity = Some(Instant::now() - Duration::from_secs(6));
    loot.tick(&mut session.stream, &mut session.gs);
    session.drain();
    session.gs.loot_defensive_close_at = Some(Instant::now() - Duration::from_secs(6));
    loot.tick(&mut session.stream, &mut session.gs);
    session.drain();
    session.host.update_knowledge(&session.gs);
    let first = session.host.control.command("first").unwrap();
    assert!(first.terminal && first.status == Status::Unknown, "{first:?}");
    assert!(session.gs.loot_reply_ambiguous());
    session.assert_packets("first", &[OP_LOOT_REQUEST, OP_END_LOOT_REQUEST]).await;
    assert_eq!(session.put("next", json!({"kind":"loot","entity_id":9})).await, StatusCode::CONFLICT);
    session.assert_outcome("next", Status::Refused, "busy_inventory");
}

/// An acked legacy close clears the unanswered open for good: a later session whose own close
/// times out (a confirmed open, then no `OP_LootComplete`) opens no window either.
#[tokio::test]
async fn a_close_timeout_after_an_acked_legacy_close_leaves_no_window() {
    let mut session = loot_session().await;
    let mut loot = legacy_open_timed_out(&mut session, true).await;
    tagged_loot_reply(&mut session, &mut loot, 1).await;
    assert_eq!(session.host.control.command("next").unwrap().status, Status::Confirmed);
    session.gs.loot_last_activity = Some(Instant::now() - Duration::from_secs(6));
    loot.tick(&mut session.stream, &mut session.gs);
    session.drain();
    assert!(session.gs.loot_end_requested_at.is_some(), "the close went out");
    session.gs.loot_end_requested_at = Some(Instant::now() - Duration::from_secs(6));
    loot.tick(&mut session.stream, &mut session.gs);
    assert!(session.gs.loot_defensive_close_at.is_some(), "the close timed out");
    session.gs.loot_defensive_close_at = Some(Instant::now() - Duration::from_secs(6));
    loot.tick(&mut session.stream, &mut session.gs);
    session.drain();
    assert!(!session.gs.loot_reply_ambiguous());
}

/// Ambiguity is judged when the reply arrives: the window closing before the settlement does not
/// make the reply attributable.
#[tokio::test]
async fn a_loot_reply_judged_ambiguous_stays_ambiguous() {
    let mut session = loot_session().await;
    let mut loot = legacy_open_timed_out(&mut session, false).await;
    session.dispatch("next", json!({"kind":"loot","entity_id":9})).await;
    session.drain();
    session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
    loot.tick(&mut session.stream, &mut session.gs);
    let mut reply = vec![0; 20];
    reply[0] = 1;
    loot.receive_traced(&mut session.stream, &mut session.gs, OP_MONEY_ON_CORPSE, &reply);
    session.gs.loot_reply_unattributed = false;
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("next", Status::Unknown, "attribution_ambiguous");
}

/// A legacy open's late reply that lands during its defensive close answers it: nothing is left
/// in flight, so a timed-out close opens no window.
#[tokio::test]
async fn a_legacy_reply_during_the_defensive_close_leaves_no_window() {
    let mut session = loot_session().await;
    let mut loot = LootFixture::default();
    assert!(session.host.command.request_loot(9));
    session.drain();
    session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
    loot.tick(&mut session.stream, &mut session.gs);
    session.gs.loot_last_activity = Some(Instant::now() - Duration::from_secs(6));
    loot.tick(&mut session.stream, &mut session.gs);
    session.drain();
    let mut refusal = vec![0; 20];
    refusal[0] = 0;
    loot.receive_traced(&mut session.stream, &mut session.gs, OP_MONEY_ON_CORPSE, &refusal);
    session.gs.loot_defensive_close_at = Some(Instant::now() - Duration::from_secs(6));
    loot.tick(&mut session.stream, &mut session.gs);
    session.drain();
    assert!(!session.gs.loot_reply_ambiguous());
    tagged_loot_reply(&mut session, &mut loot, 1).await;
    assert_eq!(session.host.control.command("next").unwrap().status, Status::Confirmed);
}

fn buy_echo() -> Vec<u8> {
    let mut echo = vec![0u8; 32];
    echo[0..4].copy_from_slice(&8u32.to_le_bytes());
    echo[8..12].copy_from_slice(&2u32.to_le_bytes());
    echo
}

/// A shop end has no fields: with a UI buy unanswered, it could be that buy's refusal.
#[tokio::test]
async fn a_shop_end_with_a_ui_buy_unanswered_is_ambiguous() {
    let mut session = Session::new().await;
    assert!(session.host.command.request_merchant_buy(8, 5));
    session.dispatch("buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_END_CONFIRM, &[]);
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    session.assert_outcome("buy", Status::Unknown, "attribution_ambiguous");
}

/// Past the memory bound for unanswered UI buys, a forgotten one could still be echoed: a tagged
/// buy is ambiguous until the zone changes.
#[tokio::test]
async fn a_tagged_buy_after_the_ui_buy_memory_overflows_is_ambiguous() {
    let mut session = Session::new().await;
    for slot in 0..33 {
        assert!(session.host.command.request_merchant_buy(8, 100 + slot));
        session.drain();
    }
    session.dispatch("buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_PLAYER_BUY, &buy_echo());
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    session.assert_outcome("buy", Status::Unknown, "attribution_ambiguous");
}

/// A UI buy in the departed zone cannot be answered in this one.
#[tokio::test]
async fn a_zone_change_forgets_ui_buys() {
    let mut session = Session::new().await;
    assert!(session.host.command.request_merchant_buy(8, 2));
    session.drain();
    session.gs.world.zone_name = "elsewhere".into();
    session.action_loop.sync_zone_points(&session.gs);
    session.dispatch("buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_PLAYER_BUY, &buy_echo());
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    assert_eq!(session.host.control.command("buy").unwrap().status, Status::Confirmed);
}

/// P3: once a UI buy's echo has arrived with no awaited buy parked, that UI buy is answered, and
/// a later tagged buy of the same key is attributed its own echo.
#[tokio::test]
async fn a_buy_after_the_ui_buy_was_answered_confirms() {
    let mut session = Session::new().await;
    assert!(session.host.command.request_merchant_buy(8, 2));
    session.drain();
    let mut echo = vec![0u8; 32];
    echo[0..4].copy_from_slice(&8u32.to_le_bytes());
    echo[8..12].copy_from_slice(&2u32.to_le_bytes());
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_PLAYER_BUY, &echo);
    session.dispatch("buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_PLAYER_BUY, &echo);
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    assert_eq!(session.host.control.command("buy").unwrap().status, Status::Confirmed);
}

fn receive_sell_echo(session: &mut Session, merchant: u32, slot: i16) -> u64 {
    let (quantity, price) = if slot >= 0 { (1, 10) } else { (0, 0) };
    receive_sell_echo_shaped(session, merchant, slot, quantity, price)
}

fn receive_sell_echo_shaped(session: &mut Session, merchant: u32, slot: i16, quantity: u32, price: u32) -> u64 {
    let mut echo = [0; 20];
    echo[..4].copy_from_slice(&merchant.to_le_bytes());
    echo[4..6].copy_from_slice(&slot.to_le_bytes());
    echo[6..10].fill(255); // top-level slot, no augment
    echo[12..16].copy_from_slice(&quantity.to_le_bytes());
    echo[16..20].copy_from_slice(&price.to_le_bytes());
    receive_gameplay_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_PLAYER_SELL, &echo).unwrap()
}

async fn send_sell(session: &mut Session, id: &str, slot: i16) {
    session.dispatch(id, json!({"kind":"sell","slot":slot,"quantity":1})).await;
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.host.control.poll_claims(Instant::now());
    let receipt = session.host.control.command(id).unwrap();
    assert_eq!(receipt.status, Status::Sent, "{receipt:?}");
}

fn send_ui_sell(session: &mut Session, slot: u32) {
    assert!(session.host.command.request_merchant_sell(8, slot, 1));
    session.drain();
}

fn assert_transaction_block(session: &Session, expected: Value) {
    session.host.publish_state(json!({})).unwrap();
    let state = session.host.control.state();
    assert_eq!(state["transactions_blocked_until_relog"], !expected.is_null());
    assert_eq!(state.get("transactions_blocked_by"), Some(&expected));
}

#[tokio::test]
async fn sell_confirms_only_on_the_matching_echo() {
    let mut session = Session::new().await;
    send_sell(&mut session, "sell", 23).await;
    receive_sell_echo(&mut session, 9, 23);
    receive_sell_echo(&mut session, 8, 24);
    session.host.update_knowledge(&session.gs);
    assert_eq!(session.host.control.command("sell").unwrap().status, Status::Sent);

    let matching = receive_sell_echo(&mut session, 8, 23);
    session.host.update_knowledge(&session.gs);
    let receipt = session.host.control.command("sell").unwrap();
    assert_eq!((receipt.status, receipt.reason), (Status::Confirmed, None));
    assert_eq!(receipt.evidence.unwrap(), json!({
        "kind":"server_action_receipt","action":"sell","detail":"merchant_sold","packets":[1, 2, matching]
    }));
}

#[tokio::test]
async fn sell_echo_shared_with_ui_sell_is_ambiguous() {
    let mut session = Session::new().await;
    send_ui_sell(&mut session, 23);
    send_sell(&mut session, "sell", 23).await;
    receive_sell_echo(&mut session, 8, 23);
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("sell", Status::Unknown, "attribution_ambiguous");
}

#[tokio::test]
async fn sell_ambiguous_echo_is_excluded_from_evidence() {
    let mut session = Session::new().await;
    send_ui_sell(&mut session, 23);
    send_sell(&mut session, "sell", 23).await;
    let echo = receive_sell_echo(&mut session, 8, 23);
    session.host.update_knowledge(&session.gs);
    let receipt = session.host.control.command("sell").unwrap();
    assert_eq!(receipt.evidence.unwrap()["packets"], json!([3, 4]), "unattributed echo {echo}");
    session.assert_packets("sell", &[OP_SHOP_REQUEST, OP_SHOP_PLAYER_SELL]).await;
}

#[tokio::test]
async fn sell_shop_end_with_unanswered_ui_sell_is_ambiguous() {
    let mut session = Session::new().await;
    send_ui_sell(&mut session, 24);
    send_sell(&mut session, "sell", 23).await;
    receive_gameplay_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_END_CONFIRM, &[]);
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("sell", Status::Unknown, "attribution_ambiguous");
}

#[tokio::test]
async fn sell_shop_end_without_ui_sell_leaves_tracking_lost() {
    let mut session = Session::new().await;
    send_sell(&mut session, "sell", 23).await;
    receive_gameplay_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_END_CONFIRM, &[]);
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("sell", Status::Unknown, "tracking_lost");
}

#[tokio::test]
async fn sell_ui_overflow_makes_even_a_different_key_ambiguous() {
    for count in [32, 33] {
        let mut session = Session::new().await;
        for _ in 0..count {
            send_ui_sell(&mut session, 24);
        }
        send_sell(&mut session, "sell", 23).await;
        receive_sell_echo(&mut session, 8, 23);
        session.host.update_knowledge(&session.gs);
        if count == 32 {
            assert_eq!(session.host.control.command("sell").unwrap().status, Status::Confirmed);
        } else {
            session.assert_outcome("sell", Status::Unknown, "attribution_ambiguous");
        }
    }
}

#[tokio::test]
async fn sell_zone_epoch_clears_ui_queue_and_overflow() {
    for count in [1, 33] {
        let mut session = Session::new().await;
        for _ in 0..count {
            send_ui_sell(&mut session, 23);
        }
        session.gs.zone_epoch += 1;
        session.host.epoch = session.gs.zone_epoch;
        session.host.publish_state(json!({})).unwrap();
        send_sell(&mut session, "sell", 23).await;
        receive_sell_echo(&mut session, 8, 23);
        session.host.update_knowledge(&session.gs);
        assert_eq!(session.host.control.command("sell").unwrap().status, Status::Confirmed);
    }
}

#[tokio::test]
async fn sell_answered_ui_echo_leaves_no_conflict() {
    let mut session = Session::new().await;
    send_ui_sell(&mut session, 23);
    let unsold = session.gs.inventory.clone();
    receive_sell_echo(&mut session, 8, 23);
    session.gs.inventory = unsold;
    send_sell(&mut session, "sell", 23).await;
    receive_sell_echo(&mut session, 8, 23);
    session.host.update_knowledge(&session.gs);
    assert_eq!(session.host.control.command("sell").unwrap().status, Status::Confirmed);
}

#[tokio::test]
async fn sell_slotless_veto_is_refused_only_when_attributable() {
    for ui in [false, true] {
        let mut session = Session::new().await;
        if ui {
            send_ui_sell(&mut session, 24);
        }
        send_sell(&mut session, "sell", 23).await;
        let echo = receive_sell_echo(&mut session, 8, -1);
        session.host.update_knowledge(&session.gs);
        assert!(session.gs.inventory.iter().any(|item| item.slot == 23));
        if ui {
            session.assert_outcome("sell", Status::Unknown, "attribution_ambiguous");
        } else {
            session.assert_outcome("sell", Status::Refused, "sell_vetoed");
            let receipt = session.host.control.command("sell").unwrap();
            assert_eq!(receipt.evidence.unwrap()["packets"], json!([1, 2, echo]));
            assert_transaction_block(&session, Value::Null);
        }
    }
}

/// A slotless veto answers one UI sell of the merchant but not which: with two unanswered, a
/// later v2 sell of either slot stays ambiguous after one veto, and is attributable once two
/// vetoes have answered both.
#[tokio::test]
async fn sell_vetoes_answer_ui_sells_only_when_they_cover_all_of_them() {
    for vetoes in [1, 2] {
        let mut session = Session::new().await;
        send_ui_sell(&mut session, 23);
        send_ui_sell(&mut session, 24);
        for _ in 0..vetoes {
            receive_sell_echo(&mut session, 8, -1);
        }
        send_sell(&mut session, "sell", 23).await;
        receive_sell_echo(&mut session, 8, 23);
        session.host.update_knowledge(&session.gs);
        if vetoes == 1 {
            session.assert_outcome("sell", Status::Unknown, "attribution_ambiguous");
        } else {
            assert_eq!(session.host.control.command("sell").unwrap().status, Status::Confirmed);
        }
    }
}

/// A slotless echo that is not native's veto shape (quantity and price zero) is no verdict.
#[tokio::test]
async fn sell_slotless_echo_with_a_price_is_not_a_veto() {
    for (quantity, price) in [(1, 10), (1, 0), (0, 10)] {
        let mut session = Session::new().await;
        send_sell(&mut session, "sell", 23).await;
        receive_sell_echo_shaped(&mut session, 8, -1, quantity, price);
        session.host.update_knowledge(&session.gs);
        assert_eq!(session.host.control.command("sell").unwrap().status, Status::Sent, "{quantity} {price}");
    }
}

/// A tagged sell that ends `unknown` without its own echo (an ambiguous veto, a shop end) keeps
/// its key unanswered: its late echo cannot confirm the next sell of that key.
#[tokio::test]
async fn an_unanswered_tagged_sell_cannot_lend_its_echo_to_the_next() {
    for case in ["veto", "shop_end"] {
        let mut session = Session::new().await;
        if case == "veto" {
            send_ui_sell(&mut session, 24);
        }
        send_sell(&mut session, "first", 23).await;
        if case == "veto" {
            receive_sell_echo(&mut session, 8, -1);
        } else {
            receive_gameplay_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
                OP_SHOP_END_CONFIRM, &[]);
            session.gs.merchant_open = Some(8);
        }
        session.host.update_knowledge(&session.gs);
        assert_eq!(session.host.control.command("first").unwrap().status, Status::Unknown, "{case}");
        session.host.control.clear_inventory_block_for_test(); // relog stand-in: admit the next sell
        send_sell(&mut session, "next", 23).await;
        receive_sell_echo(&mut session, 8, 23);
        session.host.update_knowledge(&session.gs);
        session.assert_outcome("next", Status::Unknown, "attribution_ambiguous");
    }
}

/// A sale a counted veto answered does not count toward the overflow bound.
#[tokio::test]
async fn sell_vetoed_ui_sales_do_not_trip_the_overflow() {
    let mut session = Session::new().await;
    for _ in 0..32 {
        send_ui_sell(&mut session, 24);
    }
    for _ in 0..31 {
        receive_sell_echo(&mut session, 8, -1);
    }
    send_ui_sell(&mut session, 25);
    send_sell(&mut session, "sell", 23).await;
    receive_sell_echo(&mut session, 8, 23);
    session.host.update_knowledge(&session.gs);
    assert_eq!(session.host.control.command("sell").unwrap().status, Status::Confirmed);
}

/// A shop end past the deadline does not overwrite the timeout, and the expired key is kept.
#[tokio::test]
async fn sell_shop_end_after_the_deadline_keeps_the_timeout() {
    let mut session = Session::new().await;
    send_sell(&mut session, "late", 23).await;
    expire_pending_sell(&mut session.action_loop);
    receive_gameplay_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_END_CONFIRM, &[]);
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("late", Status::Unknown, "no_server_evidence_within_window");
    session.host.control.clear_inventory_block_for_test(); // relog stand-in: admit the next sell
    session.gs.merchant_open = Some(8); // the shop end closed the window; reopen it
    session.host.update_knowledge(&session.gs);
    send_sell(&mut session, "next", 23).await;
    receive_sell_echo(&mut session, 8, 23);
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("next", Status::Unknown, "attribution_ambiguous");
}

/// An echo after the evidence deadline is never the sell's, even before the sweep runs; and the
/// expired sell's key stays unanswered, so its late echo cannot confirm the next sell.
#[tokio::test]
async fn sell_echo_after_the_deadline_is_not_attributed() {
    let mut session = Session::new().await;
    send_sell(&mut session, "late", 23).await;
    expire_pending_sell(&mut session.action_loop);
    receive_sell_echo(&mut session, 8, 23);
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("late", Status::Unknown, "no_server_evidence_within_window");

    let mut session = Session::new().await;
    send_sell(&mut session, "late", 23).await;
    expire_pending_sell(&mut session.action_loop);
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("late", Status::Unknown, "no_server_evidence_within_window");
    // The late echo of that sell arrives while the next sell of the same key waits.
    session.host.control.clear_inventory_block_for_test(); // relog stand-in: admit the next sell
    send_sell(&mut session, "next", 23).await;
    receive_sell_echo(&mut session, 8, 23);
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("next", Status::Unknown, "attribution_ambiguous");
}

/// The overflow outlives the queue: after it drains, a shop end is still ambiguous.
#[tokio::test]
async fn sell_shop_end_after_a_drained_overflow_is_ambiguous() {
    let mut session = Session::new().await;
    for slot in 0..33 {
        send_ui_sell(&mut session, 100 + slot);
    }
    for slot in 1..33 {
        receive_sell_echo(&mut session, 8, 100 + slot as i16);
    }
    send_sell(&mut session, "sell", 23).await;
    receive_gameplay_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_END_CONFIRM, &[]);
    session.host.update_knowledge(&session.gs);
    session.assert_outcome("sell", Status::Unknown, "attribution_ambiguous");
}

/// The block's cause reaches `GET /v2/player/state`, not only the in-process snapshot.
#[tokio::test]
async fn the_state_route_names_the_blocking_transaction() {
    let mut session = Session::new().await;
    send_sell(&mut session, "pending-sell", 23).await;
    session.host.control.set_ready(false);
    session.assert_packets("pending-sell", &[OP_SHOP_REQUEST, OP_SHOP_PLAYER_SELL]).await;
    session.host.publish_state(json!({"phase":"ready"})).unwrap();
    let response = session.host.control.router().oneshot(
        Request::get("/v2/player/state")
            .header("authorization", "Bearer test-credential")
            .body(Body::empty())
            .unwrap(),
    ).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let state: Value = serde_json::from_slice(&body).unwrap();
    let state = state.get("state").unwrap_or(&state);
    assert_eq!(state["transactions_blocked_until_relog"], true, "{state}");
    assert_eq!(state["transactions_blocked_by"], json!({"command":"pending-sell","reason":"not_ready"}), "{state}");
}

#[tokio::test]
async fn sell_transaction_block_reports_pending_and_unknown_reason() {
    let mut session = Session::new().await;
    assert_transaction_block(&session, Value::Null);
    send_ui_sell(&mut session, 23);
    send_sell(&mut session, "blocked-sell", 23).await;
    assert_transaction_block(&session, Value::Null);
    receive_sell_echo(&mut session, 8, 23);
    session.host.update_knowledge(&session.gs);
    assert_transaction_block(&session, json!({"command":"blocked-sell","reason":"attribution_ambiguous"}));
}

async fn confirm_v2_loot(session: &mut Session, loot: &mut LootFixture, corpse_id: u32) {
    let mut corpse = make_entity(corpse_id, "a corpse", 0.0, 0.0, 0.0, true);
    corpse.dead = true;
    session.gs.upsert_entity(corpse);
    let id = format!("loot-{corpse_id}");
    session.dispatch(&id, json!({"kind":"loot","entity_id":corpse_id})).await;
    session.drain();
    session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
    loot.tick(&mut session.stream, &mut session.gs);
    let mut open = [0; 20];
    open[0] = 1;
    loot.receive_traced(&mut session.stream, &mut session.gs, OP_MONEY_ON_CORPSE, &open);
    session.drain();
    session.host.update_knowledge(&session.gs);
    assert_eq!(session.host.control.command(&id).unwrap().status, Status::Confirmed);
    // Trigger the normal idle close, then deliver its ACK without an evidence timeout.
    session.gs.loot_last_activity = Some(Instant::now() - Duration::from_secs(3));
    loot.tick(&mut session.stream, &mut session.gs);
    assert!(session.gs.loot_end_requested_at.is_some());
    loot.receive_traced(&mut session.stream, &mut session.gs, OP_LOOT_COMPLETE, &[]);
    assert!(!session.gs.loot_session_active);
    assert_transaction_block(session, Value::Null);
}

fn receive_merchant_tabs(session: &mut Session, tabs: Option<u32>) {
    receive_merchant_tabs_for(session, 8, tabs);
}

fn receive_merchant_tabs_for(session: &mut Session, merchant: u32, tabs: Option<u32>) {
    let mut reply = [0; 24];
    reply[..4].copy_from_slice(&merchant.to_le_bytes());
    reply[8..12].copy_from_slice(&1u32.to_le_bytes());
    let len = if let Some(tabs) = tabs {
        reply[16..20].copy_from_slice(&tabs.to_le_bytes());
        reply.len()
    } else {
        12
    };
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_REQUEST, &reply[..len]);
    session.gs.merchant_items.push(MerchantItem { merchant_slot: 2, ..Default::default() });
    session.host.update_knowledge(&session.gs);
}

#[tokio::test]
async fn shop_end_buy_refusal_requires_known_nonparcel_window_and_no_other_request() {
    for (tabs, outstanding, expected) in [
        (Some(1), "none", "server_refused"),
        (Some(5), "none", "attribution_ambiguous"),
        (None, "none", "attribution_ambiguous"),
        (Some(8), "none", "attribution_ambiguous"),
        (Some(1), "shop-open", "server_refused"),
        (Some(1), "ui-buy", "attribution_ambiguous"),
        (Some(1), "ui-sell", "server_refused"),
        (Some(1), "shop-end", "attribution_ambiguous"),
        (Some(1), "nonempty", "attribution_ambiguous"),
        (Some(1), "prepare-closed", "server_refused"),
        (Some(1), "different-merchant", "attribution_ambiguous"),
        (Some(5), "ui-buy", "attribution_ambiguous"),
        (Some(5), "shop-end", "attribution_ambiguous"),
    ] {
        let mut session = Session::new().await;
        receive_merchant_tabs(&mut session, tabs);
        session.dispatch("buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
        if outstanding == "shop-open" {
            assert!(session.host.command.request_merchant_trade(eqoxide_ipc::TradeCmd::Open(9)));
        } else if outstanding == "ui-buy" {
            assert!(session.host.command.request_merchant_buy(8, 3));
        } else if outstanding == "ui-sell" {
            assert!(session.host.command.request_merchant_sell(8, 24, 1));
        } else if outstanding == "shop-end" {
            session.stream.send_app_packet(OP_SHOP_END, &[]);
        }
        session.drain();
        if outstanding == "prepare-closed" {
            let mut reply = [0; 24];
            reply[..4].copy_from_slice(&8u32.to_le_bytes());
            receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
                OP_SHOP_REQUEST, &reply);
        } else {
            receive_merchant_tabs(&mut session, tabs);
        }
        if matches!(outstanding, "ui-buy" | "ui-sell") {
            receive_merchant_tabs(&mut session, tabs);
        }
        if outstanding == "different-merchant" {
            receive_merchant_tabs_for(&mut session, 9, Some(1));
        }
        let payload: &[u8] = if outstanding == "nonempty" { &[1] } else { &[] };
        receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
            OP_SHOP_END_CONFIRM, payload);
        let completion = session.host.completions.1.recv().await.unwrap();
        session.host.apply_completion(completion);
        session.assert_packets("buy", &[OP_SHOP_REQUEST, OP_SHOP_PLAYER_BUY]).await;
        if expected == "server_refused" {
            session.assert_outcome("buy", Status::Refused, expected);
            assert_transaction_block(&session, Value::Null);
        } else {
            session.assert_outcome("buy", Status::Unknown, expected);
            let blocked = if tabs == Some(1) || matches!(outstanding, "ui-buy" | "shop-end") {
                json!({"command":"buy","reason":expected})
            } else {
                Value::Null
            };
            assert_transaction_block(&session, blocked);
        }
    }
}

fn receive_move_resync(session: &mut Session) {
    for (slot, item) in [(23, 22292), (23, 11), (24, 22292)] {
        let payload = inventory_resync_item(slot, item);
        receive_gameplay_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
            OP_ITEM_PACKET, &payload);
    }
    let mut delete = [0xff; 28];
    delete[..2].fill(0);
    delete[4..6].copy_from_slice(&24u16.to_le_bytes());
    receive_gameplay_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_DELETE_ITEM, &delete);
    session.host.update_knowledge(&session.gs);
}

fn move_item(from_slot: u16, to_slot: u16) -> Value {
    json!({"kind":"inventory_move","from_slot":from_slot,"to_slot":to_slot,"quantity":1})
}

#[tokio::test]
async fn move_resync_refuses_with_authoritative_slot_packets() {
    let mut session = Session::new().await;
    session.dispatch("move", move_item(23, 24)).await;
    session.drain();
    receive_move_resync(&mut session);
    session.assert_outcome("move", Status::Refused, "server_refused");
    let receipt = session.host.control.command("move").unwrap();
    assert_eq!(receipt.evidence.unwrap()["packets"], json!([1, 2, 3, 4, 5]));
    assert!(session.gs.inventory.iter().any(|item| item.slot == 23 && item.item_id == 11));
    assert!(!session.gs.inventory.iter().any(|item| item.slot == 24));
    assert_transaction_block(&session, Value::Null);
}

async fn settle_silent_move(session: &mut Session, id: &str) {
    expire_pending_move(&mut session.action_loop);
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_outcome(id, Status::Unknown, "no_server_receipt_in_protocol");
    session.assert_packets(id, &[OP_MOVE_ITEM]).await;
    assert_transaction_block(session, Value::Null);
}

#[tokio::test]
async fn late_move_resync_cannot_refuse_a_later_move_on_the_same_slots() {
    let mut session = Session::new().await;
    session.dispatch("old", move_item(23, 24)).await;
    session.drain();
    settle_silent_move(&mut session, "old").await;
    session.dispatch("next", move_item(24, 23)).await;
    session.drain();
    receive_move_resync(&mut session);
    assert!(!session.host.control.command("next").unwrap().terminal);
    settle_silent_move(&mut session, "next").await;
}

#[tokio::test]
async fn renewal_passes_a_live_target_without_another_attack_packet() {
    let mut session = Session::new().await;
    session.engage();
    session.admit("target", json!({"kind":"target","entity_id":7})).await;
    session.admit("renew", json!({"kind":"attack","lease_ms":1000})).await;
    let mut commands = session.host.control.drain_actions();
    let renew = commands.pop().unwrap();
    session.host.dispatch(renew, &session.gs, true, Instant::now()).await;
    let receipt = session.host.control.command("renew").unwrap();
    assert_eq!(receipt.status, Status::AppliedLocal);
    assert_eq!(receipt.evidence.unwrap()["kind"], "lease_extended");
    session.assert_packets("renew", &[]).await;
}

#[tokio::test]
async fn an_unsent_claim_fenced_to_unknown_never_blocks_or_sends() {
    for reason in ["dead", "not_ready", "zone_epoch_changed"] {
        let mut session = Session::new().await;
        let mut corpse = make_entity(9, "corpse", 0.0, 0.0, 0.0, true);
        corpse.dead = true;
        session.gs.upsert_entity(corpse);
        session.dispatch("queued-loot", json!({"kind":"loot","entity_id":9})).await;
        session.drain(); // Claimed by the drain, but the delayed open is still waiting.
        assert_eq!(session.gs.pending_loot.len(), 1);
        match reason {
            "dead" => session.host.control.set_dead(true),
            "not_ready" => session.host.control.set_ready(false),
            _ => {
                session.host.control.fence_zone(2).unwrap();
                session.host.epoch = 2;
            }
        }
        session.assert_outcome("queued-loot", Status::Unknown, reason);
        session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
        LootFixture::default().tick(&mut session.stream, &mut session.gs);
        session.assert_packets("queued-loot", &[]).await;
        assert_transaction_block(&session, Value::Null);
    }
}

async fn confirm_v2_buy(session: &mut Session, id: &str) {
    confirm_v2_buy_with_tabs(session, id, 1).await;
}

async fn confirm_v2_buy_with_tabs(session: &mut Session, id: &str, tabs: u32) {
    session.dispatch(id, json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    receive_merchant_tabs(session, Some(tabs));
    let mut echo = [0; 32];
    echo[..4].copy_from_slice(&8u32.to_le_bytes());
    echo[8..12].copy_from_slice(&2u32.to_le_bytes());
    receive_gameplay_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_PLAYER_BUY, &echo);
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    assert_eq!(session.host.control.command(id).unwrap().status, Status::Confirmed);
    assert_transaction_block(session, Value::Null);
}

async fn confirm_v2_sell(session: &mut Session, id: &str, slot: i16) {
    send_sell(session, id, slot).await;
    receive_merchant_tabs(session, Some(1));
    assert_transaction_block(session, Value::Null);
    receive_sell_echo(session, 8, slot);
    session.host.update_knowledge(&session.gs);
    assert_eq!(session.host.control.command(id).unwrap().status, Status::Confirmed);
    assert!(!session.gs.inventory.iter().any(|item| item.slot == i32::from(slot)));
    assert_transaction_block(session, Value::Null);
}

#[tokio::test]
async fn v2_only_loots_buys_and_sells_keep_transactions_open() {
    let mut session = Session::new().await;
    session.gs.automatic_loot = false;
    session.gs.inventory.push(InvItem {
        slot: 24, item_id: 12, name: "rat fur".into(), icon: 0, charges: 1,
        idfile: String::new(), click_spell_id: 0, filename: String::new(),
    });
    let mut loot = LootFixture::default();
    confirm_v2_loot(&mut session, &mut loot, 9).await;
    confirm_v2_loot(&mut session, &mut loot, 10).await;
    session.dispatch("move-out", move_item(23, 25)).await;
    session.drain();
    settle_silent_move(&mut session, "move-out").await;
    session.dispatch("move-back", move_item(25, 23)).await;
    session.drain();
    settle_silent_move(&mut session, "move-back").await;
    receive_merchant_tabs(&mut session, Some(1));
    session.dispatch("already-sold", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    receive_merchant_tabs(&mut session, Some(1));
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_END_CONFIRM, &[]);
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    session.assert_outcome("already-sold", Status::Refused, "server_refused");
    session.assert_packets("already-sold", &[OP_SHOP_REQUEST, OP_SHOP_PLAYER_BUY]).await;
    assert_transaction_block(&session, Value::Null);

    session.gs.player_dead_since = Some(Instant::now());
    session.host.control.set_dead(true);
    session.drain();
    assert_transaction_block(&session, Value::Null);
    session.gs.player_dead_since = None;
    session.host.control.set_dead(false);
    session.gs.begin_zone_in();
    session.gs.zone_epoch += 1;
    session.host.epoch = session.gs.zone_epoch;
    session.host.control.fence_zone(session.host.epoch).unwrap();
    session.drain();
    assert_transaction_block(&session, Value::Null);
    receive_merchant_tabs(&mut session, Some(1));

    confirm_v2_buy(&mut session, "buy-1").await;
    confirm_v2_buy(&mut session, "buy-2").await;
    confirm_v2_sell(&mut session, "sell-1", 23).await;
    confirm_v2_loot(&mut session, &mut loot, 11).await;
    confirm_v2_buy(&mut session, "buy-3").await;
    confirm_v2_sell(&mut session, "sell-2", 24).await;
    parcel_buy_with_empty_shop_end(&mut session, Some(5)).await;
    retry_parcel_buy(&mut session, "later").await;
    let item = inventory_resync_item(25, 24001);
    receive_gameplay_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_ITEM_PACKET, &item);
    assert!(session.gs.inventory.iter().any(|item| item.slot == 25 && item.item_id == 24001));
    confirm_v2_loot(&mut session, &mut loot, 12).await;
}

#[tokio::test]
async fn r2_local_awaited_shop_collisions_report_busy_without_packets() {
    for kind in ["buy", "merchant_open"] {
        let mut session = Session::new().await;
        if kind == "buy" {
            let (tx, _rx) = tokio::sync::oneshot::channel();
            assert!(session.host.command.request_buy_await(8, 2, tx));
            session.drain();
            session.dispatch("next", json!({"kind":"buy","slot":2,"quantity":1})).await;
        } else {
            let (tx, _rx) = tokio::sync::oneshot::channel();
            assert!(session.host.command.request_open_await(8, tx));
            session.drain();
            session.dispatch("next", json!({"kind":"merchant_open","entity_id":8})).await;
        }
        session.drain();
        let completion = session.host.completions.1.recv().await.unwrap();
        session.host.apply_completion(completion);
        let reason = if kind == "buy" { "busy_inventory" } else { "busy_merchant" };
        session.assert_outcome("next", Status::Refused, reason);
        session.assert_packets("next", &[]).await;
        assert_transaction_block(&session, Value::Null);
    }
}

#[tokio::test]
async fn queued_loot_without_evidence_cannot_open_after_its_unknown_receipt() {
    let mut session = loot_session().await;
    session.dispatch("loot", json!({"kind":"loot","entity_id":9})).await;
    session.drain();
    // Settle the same timeout result as the tracker watchdog before the queued open runs.
    session.host.control.publish_outcome("loot", Status::Unknown,
        Some("no_server_evidence_within_window".into()), None).unwrap();
    session.gs.loot_queued_at = Some(Instant::now() - Duration::from_secs(1));
    LootFixture::default().tick(&mut session.stream, &mut session.gs);
    session.assert_packets("loot", &[]).await;
    assert_transaction_block(&session, Value::Null);
    session.admit("move", move_item(23, 24)).await;
}

#[tokio::test]
async fn sent_move_fences_do_not_require_relog() {
    for reason in ["not_ready", "dead", "zone_epoch_changed"] {
        let mut session = Session::new().await;
        session.dispatch("move", move_item(23, 24)).await;
        session.drain();
        match reason {
            "dead" => session.host.control.set_dead(true),
            "not_ready" => session.host.control.set_ready(false),
            _ => {
                session.host.control.fence_zone(2).unwrap();
                session.host.epoch = 2;
            }
        }
        session.assert_outcome("move", Status::Unknown, reason);
        session.assert_packets("move", &[OP_MOVE_ITEM]).await;
        assert_transaction_block(&session, Value::Null);
    }
}

#[tokio::test]
async fn claimed_but_unsent_inventory_outcomes_have_no_packet_or_relog_block() {
    let cases = [
        (json!({"kind":"buy","slot":2,"quantity":1}), OP_SHOP_PLAYER_BUY,
            &["dead", "zone_epoch_changed", "not_ready", "tracking_lost", "no_server_evidence_within_window"][..]),
        (json!({"kind":"sell","slot":23,"quantity":1}), OP_SHOP_PLAYER_SELL,
            &["dead", "zone_epoch_changed", "not_ready"][..]),
        (move_item(23, 24), OP_MOVE_ITEM, &["dead", "zone_epoch_changed", "not_ready"][..]),
    ];
    for (operation, opcode, reasons) in cases {
        for &reason in reasons {
            let mut session = Session::new().await;
            session.drain(); // Bind the same action tracker as the gameplay stream.
            session.admit("held", operation.clone()).await;
            let action = session.host.control.drain_actions().pop().unwrap();
            let tracker = session.host.command.actions();
            let _context = tracker.begin_claim("held", "held", action.claim.clone(), false);
            action.claim.try_claim(session.host.epoch, Instant::now()).unwrap();
            match reason {
                "dead" => session.host.control.set_dead(true),
                "not_ready" => session.host.control.set_ready(false),
                "zone_epoch_changed" => {
                    session.host.control.fence_zone(2).unwrap();
                    session.host.epoch = 2;
                }
                _ => {
                    session.host.control.publish_outcome("held", Status::Unknown,
                        Some(reason.into()), None).unwrap();
                }
            }
            assert!(!try_inventory_send(&mut session.stream, opcode, "held"), "{operation} {reason}");
            session.assert_outcome("held", Status::Unknown, reason);
            session.assert_packets("held", &[]).await;
            assert_transaction_block(&session, Value::Null);
            session.host.control.set_dead(false);
            session.host.control.set_ready(true);
            session.admit("next", move_item(23, 24)).await;
        }
    }
}

#[tokio::test]
async fn an_unattributable_shop_end_does_not_answer_our_close() {
    let mut session = Session::new().await;
    receive_merchant_tabs(&mut session, Some(5));
    session.stream.send_app_packet(OP_SHOP_END, &[]);
    // A parcel prune can produce this first shop end while our own reply is still in flight.
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_END_CONFIRM, &[]);
    receive_merchant_tabs(&mut session, Some(1));
    session.dispatch("buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_END_CONFIRM, &[]);
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    session.assert_outcome("buy", Status::Unknown, "attribution_ambiguous");
    session.assert_packets("buy", &[OP_SHOP_REQUEST, OP_SHOP_PLAYER_BUY]).await;
}

async fn parcel_buy_with_empty_shop_end(session: &mut Session, tabs: Option<u32>) {
    session.gs.upsert_entity(make_entity(8, "merchant", 0.0, 0.0, 0.0, true));
    session.dispatch("open-parcel", json!({"kind":"merchant_open","entity_id":8})).await;
    session.assert_accepted("open-parcel");
    session.drain();
    receive_merchant_tabs(session, tabs);
    let open = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(open);
    assert_eq!(session.host.control.command("open-parcel").unwrap().status, Status::Confirmed);
    session.dispatch("parcel-buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_END_CONFIRM, &[]);
    let outcome = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(outcome);
    session.assert_outcome("parcel-buy", Status::Unknown, "attribution_ambiguous");
    session.assert_packets("parcel-buy", &[OP_SHOP_REQUEST, OP_SHOP_PLAYER_BUY]).await;
}

fn receive_parcel_buy_echo(session: &mut Session) -> u64 {
    let mut echo = [0; 32];
    echo[..4].copy_from_slice(&8u32.to_le_bytes());
    echo[8..12].copy_from_slice(&2u32.to_le_bytes());
    echo[16..20].copy_from_slice(&1u32.to_le_bytes());
    echo[24..28].copy_from_slice(&10u32.to_le_bytes());
    receive_gameplay_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_PLAYER_BUY, &echo).unwrap()
}

#[tokio::test]
async fn parcel_shop_end_is_unknown_without_relog_for_parcel_and_unknown_tabs() {
    for tabs in [Some(5), None] {
        let mut session = Session::new().await;
        parcel_buy_with_empty_shop_end(&mut session, tabs).await;
        assert_transaction_block(&session, Value::Null);
        session.dispatch("next", move_item(23, 24)).await;
        session.drain();
        settle_silent_move(&mut session, "next").await;
    }
}

#[tokio::test]
async fn late_parcel_echo_updates_inventory_without_revising_the_receipt() {
    let mut session = Session::new().await;
    session.gs.coin = [0, 0, 0, 100];
    parcel_buy_with_empty_shop_end(&mut session, Some(5)).await;
    let frozen = session.host.control.command("parcel-buy").unwrap();
    let revision = session.host.inventory_revision;

    receive_parcel_buy_echo(&mut session);
    let item = inventory_resync_item(24, 24001);
    receive_gameplay_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_ITEM_PACKET, &item);
    session.host.update_knowledge(&session.gs);

    assert!(session.gs.inventory.iter().any(|item| item.slot == 24 && item.item_id == 24001));
    assert_eq!(session.gs.coin, [0, 0, 9, 0]);
    assert!(session.host.inventory_revision > revision);
    assert_eq!(session.host.control.command("parcel-buy").unwrap(), frozen);
    assert_transaction_block(&session, Value::Null);
}

#[tokio::test]
async fn late_parcel_echo_never_confirms_a_later_same_key_buy() {
    let mut session = Session::new().await;
    parcel_buy_with_empty_shop_end(&mut session, Some(5)).await;
    retry_parcel_buy(&mut session, "later").await;
    // The first shared echo answered the old purchase or its retry. The remaining
    // unidentified key must still guard a second retry.
    retry_parcel_buy(&mut session, "later-again").await;
    receive_parcel_buy_echo(&mut session);
    assert_transaction_block(&session, Value::Null);
    receive_merchant_tabs(&mut session, Some(5));
    confirm_v2_buy_with_tabs(&mut session, "after-uncontested-echo", 5).await;
}

async fn retry_parcel_buy(session: &mut Session, id: &str) {
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_END_CONFIRM, &[]);
    receive_merchant_tabs(session, Some(5));
    session.dispatch(id, json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    receive_merchant_tabs(session, Some(5));
    receive_parcel_buy_echo(session);
    let outcome = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(outcome);
    session.assert_outcome(id, Status::Unknown, "attribution_ambiguous");
    session.assert_packets(id, &[OP_SHOP_REQUEST, OP_SHOP_PLAYER_BUY]).await;
    assert_transaction_block(session, Value::Null);
}


async fn open_shop_and_await(session: &mut Session, id: &str, merchant: u16, tabs: Option<u32>) {
    session.gs.upsert_entity(make_entity(u32::from(merchant), "merchant", 0.0, 0.0, 0.0, true));
    session.dispatch(id, json!({"kind":"merchant_open","entity_id":merchant})).await;
    session.drain();
    receive_merchant_tabs_for(session, merchant.into(), tabs);
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
}

#[tokio::test]
async fn parcel_engagement_survives_regular_open_and_close_until_shop_end() {
    for initial_tabs in [Some(5), None] {
        for intervening_end in [false, true] {
            let mut session = Session::new().await;
            open_shop_and_await(&mut session, "parcel", 9, initial_tabs).await;
            open_shop_and_await(&mut session, "regular", 8, Some(1)).await;
            assert_eq!(session.host.control.command("regular").unwrap().status, Status::Confirmed);
            session.dispatch("close", json!({"kind":"merchant_close"})).await;
            session.drain();
            session.assert_packets("close", &[OP_SHOP_REQUEST]).await;
            receive_merchant_tabs(&mut session, Some(1)); // Native reopens the regular merchant.
            session.host.update_knowledge(&session.gs);
            if intervening_end {
                receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
                    OP_SHOP_END_CONFIRM, &[]);
                open_shop_and_await(&mut session, "regular-again", 8, Some(1)).await;
            }
            session.dispatch("buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
            session.drain();
            receive_merchant_tabs(&mut session, Some(1));
            receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
                OP_SHOP_END_CONFIRM, &[]);
            let completion = session.host.completions.1.recv().await.unwrap();
            session.host.apply_completion(completion);
            if intervening_end {
                session.assert_outcome("buy", Status::Refused, "server_refused");
            } else {
                session.assert_outcome("buy", Status::Unknown, "attribution_ambiguous");
            }
            assert_transaction_block(&session, Value::Null);
        }
    }
}

#[tokio::test]
async fn merchant_open_does_not_own_an_unanswered_closes_echo() {
    let mut session = Session::new().await;
    session.dispatch("close", json!({"kind":"merchant_close"})).await;
    session.drain();
    session.host.update_knowledge(&session.gs);
    session.assert_packets("close", &[OP_SHOP_REQUEST]).await;

    open_shop_and_await(&mut session, "open", 8, Some(1)).await;
    session.assert_outcome("open", Status::Unknown, "attribution_ambiguous");
    session.assert_packets("open", &[OP_SHOP_REQUEST]).await;
    receive_merchant_tabs(&mut session, Some(1)); // The outstanding reply answers one more key.
    open_shop_and_await(&mut session, "open-after-answers", 8, Some(1)).await;
    assert_eq!(session.host.control.command("open-after-answers").unwrap().status, Status::Confirmed);
    assert_transaction_block(&session, Value::Null);
}

#[tokio::test]
async fn parcel_retry_key_clears_on_zone_change() {
    let mut session = Session::new().await;
    parcel_buy_with_empty_shop_end(&mut session, Some(5)).await;
    session.gs.zone_epoch += 1;
    session.host.epoch = session.gs.zone_epoch;
    session.host.control.fence_zone(session.host.epoch).unwrap();
    session.drain();
    receive_merchant_tabs(&mut session, Some(5));
    confirm_v2_buy_with_tabs(&mut session, "after-zone", 5).await;
}

#[tokio::test]
async fn move_resync_can_be_attributed_again_in_a_new_zone() {
    let mut session = Session::new().await;
    session.dispatch("old", move_item(23, 24)).await;
    session.drain();
    settle_silent_move(&mut session, "old").await;
    session.gs.zone_epoch += 1;
    session.host.epoch = session.gs.zone_epoch;
    session.host.control.fence_zone(session.host.epoch).unwrap();
    session.drain();
    session.dispatch("new-zone-move", move_item(24, 23)).await;
    session.drain();
    receive_move_resync(&mut session);
    session.assert_outcome("new-zone-move", Status::Refused, "server_refused");
}

#[tokio::test]
async fn answered_open_and_buy_prepare_allow_a_normal_buy_refusal() {
    let mut session = Session::new().await;
    open_shop_and_await(&mut session, "open", 8, Some(1)).await;
    assert_eq!(session.host.control.command("open").unwrap().status, Status::Confirmed);
    session.dispatch("buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    receive_merchant_tabs(&mut session, Some(1));
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_END_CONFIRM, &[]);
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    session.assert_outcome("buy", Status::Refused, "server_refused");
    assert_transaction_block(&session, Value::Null);
    open_shop_and_await(&mut session, "next-open", 8, Some(1)).await;
    assert_eq!(session.host.control.command("next-open").unwrap().status, Status::Confirmed);
}

#[tokio::test]
async fn stale_same_merchant_requests_do_not_block_a_buy_refusal() {
    let mut session = Session::new().await;
    open_shop_and_await(&mut session, "initial-open", 8, Some(1)).await;
    for (close, reopen) in [("close-1", "reopen-1"), ("close-2", "reopen-2")] {
        session.dispatch(close, json!({"kind":"merchant_close"})).await;
        session.drain();
        session.assert_packets(close, &[OP_SHOP_REQUEST]).await;
        session.host.update_knowledge(&session.gs);
        // Native drops the out-of-range close silently. The next in-range open has one reply.
        open_shop_and_await(&mut session, reopen, 8, Some(1)).await;
        session.assert_outcome(reopen, Status::Unknown, "attribution_ambiguous");
        session.assert_packets(reopen, &[OP_SHOP_REQUEST]).await;
    }
    assert_transaction_block(&session, Value::Null);

    session.dispatch("buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    receive_merchant_tabs(&mut session, Some(1));
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_END_CONFIRM, &[]);
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    session.assert_outcome("buy", Status::Refused, "server_refused");
    session.assert_packets("buy", &[OP_SHOP_REQUEST, OP_SHOP_PLAYER_BUY]).await;
    assert_transaction_block(&session, Value::Null);
}

#[tokio::test]
async fn zone_in_clears_parcel_engagement_before_regular_buy() {
    let mut session = Session::new().await;
    open_shop_and_await(&mut session, "parcel", 9, Some(5)).await;
    session.gs.begin_zone_in();
    session.gs.zone_epoch += 1;
    session.host.epoch = session.gs.zone_epoch;
    session.host.control.fence_zone(session.host.epoch).unwrap();
    session.drain();
    open_shop_and_await(&mut session, "regular", 8, Some(1)).await;
    session.dispatch("buy", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    receive_merchant_tabs(&mut session, Some(1));
    receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
        OP_SHOP_END_CONFIRM, &[]);
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    session.assert_outcome("buy", Status::Refused, "server_refused");
    assert_transaction_block(&session, Value::Null);
}

/// A kept parcel key's buy could only have succeeded through the prune, whatever the current
/// engagement: a retry at a regular reopen (engagement cleared by the shop end) whose echo is
/// shared only with that key is the exception and does not block (round-3 finding). Only an
/// unanswered UI/v1 buy can still explain the echo, and then the retry blocks.
#[tokio::test]
async fn parcel_retry_exception_holds_after_engagement_clears() {
    let mut session = Session::new().await;
    parcel_buy_with_empty_shop_end(&mut session, Some(5)).await;
    receive_merchant_tabs(&mut session, Some(1));
    session.dispatch("retry", json!({"kind":"buy","slot":2,"quantity":1})).await;
    session.drain();
    receive_merchant_tabs(&mut session, Some(1));
    receive_parcel_buy_echo(&mut session);
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    session.assert_outcome("retry", Status::Unknown, "attribution_ambiguous");
    session.assert_packets("retry", &[OP_SHOP_REQUEST, OP_SHOP_PLAYER_BUY]).await;
    assert_transaction_block(&session, Value::Null);
}

#[tokio::test]
async fn parcel_retry_exception_requires_no_unanswered_legacy_buy() {
    for (tabs, ui_slot) in [(5, Some(2)), (5, Some(3)), (1, Some(2))] {
        let mut session = Session::new().await;
        parcel_buy_with_empty_shop_end(&mut session, Some(5)).await;
        receive_merchant_tabs(&mut session, Some(tabs));
        session.dispatch("retry", json!({"kind":"buy","slot":2,"quantity":1})).await;
        if let Some(slot) = ui_slot {
            assert!(session.host.command.request_merchant_buy(8, slot));
        }
        session.drain();
        receive_merchant_tabs(&mut session, Some(tabs));
        if ui_slot.is_some() {
            receive_merchant_tabs(&mut session, Some(tabs));
        }
        receive_parcel_buy_echo(&mut session);
        let completion = session.host.completions.1.recv().await.unwrap();
        session.host.apply_completion(completion);
        session.assert_outcome("retry", Status::Unknown, "attribution_ambiguous");
        session.assert_packets("retry", &[OP_SHOP_REQUEST, OP_SHOP_PLAYER_BUY]).await;
        assert_transaction_block(&session, json!({"command":"retry","reason":"attribution_ambiguous"}));
    }
}

#[tokio::test]
async fn many_parcel_refusals_keep_exact_keys_and_do_not_affect_a_fresh_slot() {
    let mut session = Session::new().await;
    for slot in 3..=35 {
        receive_merchant_tabs(&mut session, Some(5));
        session.gs.merchant_items.push(MerchantItem { merchant_slot: slot, ..Default::default() });
        session.host.update_knowledge(&session.gs);
        let id = format!("parcel-{slot}");
        session.dispatch(&id, json!({"kind":"buy","slot":slot,"quantity":1})).await;
        session.drain();
        receive_merchant_tabs(&mut session, Some(5));
        receive_shop_packet(&mut session.action_loop, &mut session.stream, &mut session.gs,
            OP_SHOP_END_CONFIRM, &[]);
        let completion = session.host.completions.1.recv().await.unwrap();
        session.host.apply_completion(completion);
        session.assert_outcome(&id, Status::Unknown, "attribution_ambiguous");
        assert_transaction_block(&session, Value::Null);
    }
    receive_merchant_tabs(&mut session, Some(5));
    confirm_v2_buy_with_tabs(&mut session, "fresh-slot", 5).await;
}

#[tokio::test]
async fn merchant_open_does_not_own_a_later_overlapping_requests_echo() {
    let mut session = Session::new().await;
    session.dispatch("open", json!({"kind":"merchant_open","entity_id":8})).await;
    session.drain();
    assert!(session.host.command.request_merchant_trade(eqoxide_ipc::TradeCmd::Open(8)));
    session.drain();
    receive_merchant_tabs(&mut session, Some(1));
    let completion = session.host.completions.1.recv().await.unwrap();
    session.host.apply_completion(completion);
    session.assert_outcome("open", Status::Unknown, "attribution_ambiguous");
    session.assert_packets("open", &[OP_SHOP_REQUEST]).await;
}

#[tokio::test]
async fn overlapping_scribe_or_give_resync_does_not_refuse_a_v2_move() {
    for scribe in [false, true] {
        let mut session = Session::new().await;
        session.dispatch("move", move_item(23, 24)).await;
        session.drain();
        if scribe {
            assert!(session.host.command.request_mem_spell(2, 202, 0, Some(23)));
        } else {
            tokio::time::sleep(Duration::from_millis(175)).await; // Give drains on the 150 ms cadence.
            assert!(session.host.command.request_give(8, 23));
        }
        session.drain();
        receive_move_resync(&mut session);
        assert!(!session.host.control.command("move").unwrap().terminal, "scribe={scribe}");
        settle_silent_move(&mut session, "move").await;
    }
}


#[tokio::test]
async fn v1_move_using_the_same_slots_vetoes_v2_resync_attribution() {
    assert_legacy_move_vetoes_resync(24, 23).await;
}

#[tokio::test]
async fn v1_bag_move_vetoes_resync_for_v2_move_of_the_parents() {
    assert_legacy_move_vetoes_resync(252, 262).await;
}

async fn assert_legacy_move_vetoes_resync(from: u32, to: u32) {
    let mut session = Session::new().await;
    session.dispatch("move", move_item(23, 24)).await;
    session.drain();
    if from == 252 {
        session.gs.inventory.push(InvItem { slot: 252, item_id: 12, ..Default::default() });
    }
    assert!(session.host.command.request_inventory_move(from, to));
    session.drain();
    let trace = session.packets("").await;
    let moves = trace["packets"].as_array().unwrap().iter().filter(|p| {
        p["dir"] == "out" && p["opcode"].as_u64() == Some(u64::from(OP_MOVE_ITEM))
    }).count();
    assert_eq!(moves, 2, "{trace}");

    receive_move_resync(&mut session);
    assert!(!session.host.control.command("move").unwrap().terminal);
    settle_silent_move(&mut session, "move").await;
}
