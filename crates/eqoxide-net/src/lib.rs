//! EQ network client — protocol, transport, login flow, and gameplay loop.
//!
//! Extracted into the `eqoxide-net` workspace crate (#544 Step 2m). This crate is the MVC **Model**:
//! `packet_handler` decodes + APPLIES the RoF2 wire into `GameState` (every position, spawn, HP,
//! zone, inventory the agent sees), and `action_loop` drives the net loop + server reconciliation —
//! it is the sole authoritative writer of the shared world state. It depends only on the lower
//! structural crates (`eqoxide-core`/`ipc`/`command`/`protocol`/`telemetry`) + externals
//! (tokio/des/cbc/byteorder/miniz_oxide/rand/…) — never on the app crate, renderer, gpu, or UI.
//! The single app-side type it needs, `MoveIntent`, it references from `eqoxide-ipc` directly.
//!
//! The app crate re-exports this crate as `eq_net` (`pub use eqoxide_net as eq_net;`) so every
//! existing `crate::eq_net::…` / `eqoxide::eq_net::…` path (main.rs spawns the net thread; app.rs,
//! ui/*, model.rs read published state) keeps resolving unchanged.

mod corpse_loot;
pub mod gameplay;
pub mod item;
pub mod login;
pub mod action_loop;
pub mod packet_handler;
pub mod packet_telemetry;
pub mod transport;
pub mod ucs;

// `wire` (the `WireReader` cursor) and `protocol` (every RoF2 packet decoder/struct/const) were
// extracted into the `eqoxide-protocol` crate (#544 Step 2j) so `packet_telemetry` and
// `http/observe` can reach the decoders without dragging in the whole app crate. Re-exported here
// so every existing `crate::wire::…` / `crate::protocol::…` path keeps resolving
// unchanged.
pub use eqoxide_protocol::{protocol, wire};

pub use login::run_login_flow;
pub use transport::AppPacket;

/// Test-only: mature a real [`eqoxide_core::afloat::AfloatStall`] from outside `eqoxide-core`.
///
/// **Why this exists (#846 round-2 review F1).** The two #846 fixes each clear a PAIR — `player_hold`
/// *and* `player_afloat_stall` — but until this module every fixture in this crate published
/// `(Some(hold), None)`, so every `assert!(…afloat_stall.is_none())` in those tests was already
/// satisfied by `GameState::begin_zone_in`'s own field clear and could not go red. The reviewer
/// demonstrated it with two half-neutering wrap mutations (withdraw/invalidate the hold but leave
/// the stall standing) that were **workspace-GREEN**. That is #778's reach-control lesson applied to
/// an *axis* rather than a branch: the assertion was in the visible window; the fixture never
/// reached it.
///
/// The stall cannot be fabricated — #800/#801 made a premature or invented `AfloatStall`
/// unrepresentable outside its defining module, and `crates/eqoxide-core/tests/afloat_unconstructible.rs`
/// pins that from across a crate boundary. So the only way to get one is the way the render thread
/// gets one: real `Wished` frames at a fixed position until the clock matures. This is that, and it
/// is shared rather than copied into each test module so the `expect` below cannot rot in one place
/// and keep passing in another.
#[cfg(test)]
pub(crate) mod test_afloat {
    use eqoxide_core::afloat::{AfloatFrame, AfloatStall, AfloatStallClock, AFLOAT_STALL_SECS};

    /// Mature a stall at `pos`. `+ 3` frames of slack: the first `Wished` frame opens the window at
    /// `secs = 0.0` and adds no time, and `f32` accumulation can cost another frame or two — the
    /// clock errs toward silence, which is the correct direction for a false-alarm signal.
    pub(crate) fn matured_stall(pos: [f32; 3]) -> AfloatStall {
        const DT: f32 = 0.016;
        let mut clock = AfloatStallClock::default();
        for _ in 0..((AFLOAT_STALL_SECS / DT).ceil() as usize + 3) {
            clock.observe(AfloatFrame::Wished, pos, DT);
        }
        clock.stall().expect(
            "a body pinned at one point under a sustained wish must stall — if this ever returns \
             None the fixtures below go blind on the afloat axis again, which is #846 review F1")
    }
}

#[cfg(feature = "test-fixtures")]
pub mod testkit {
    use crate::{action_loop::ActionLoop, gameplay, transport::EqStream};
    use eqoxide_core::game_state::GameState;

    pub use crate::transport::test_stream_with_peer;

    /// Run the normal command drains in gameplay order without a server handshake.
    pub fn drain_gameplay_commands(
        action_loop: &mut ActionLoop,
        stream: &mut EqStream,
        gs: &mut GameState,
        lifecycle: &gameplay::GameplayLifecycle,
    ) {
        let (priority_attack, _) = gameplay::drain_priority_and_camp(
            action_loop, stream, gs, &lifecycle.camp, &lifecycle.camp_until,
        );
        action_loop.tick_after_priority(stream, gs, priority_attack);
    }

    /// Deliver a traced inbound packet through the gameplay receive path: apply it, then let the
    /// action loop observe it, exactly as `run_gameplay_phase` does.
    pub fn receive_gameplay_packet(
        action_loop: &mut ActionLoop,
        stream: &mut EqStream,
        gs: &mut GameState,
        opcode: u16,
        payload: &[u8],
    ) -> Option<u64> {
        let packet = stream.capture_fixture_packet(opcode, payload);
        gameplay::apply_gameplay_packet(stream, gs, &packet);
        gameplay::observe_gameplay_packet(action_loop, stream, gs, &packet);
        // Shop evidence settles after the inventory and merchant syncs, as in `gameplay_loop`.
        action_loop.sync_inventory(gs);
        action_loop.sync_merchant(gs);
        gameplay::observe_shop_after_sync(action_loop, stream, gs, &packet);
        packet.trace_n
    }

    /// The server ACKs every reliable packet sent so far, as an `OP_ACK` of the latest sequence,
    /// recorded as received at `at`.
    pub fn ack_all_reliable(stream: &mut EqStream, at: std::time::Instant) {
        stream.ack_all_for_fixture(at);
    }

    /// Let the riposte hold pass, then run the tick's attack-evidence step.
    pub fn settle_attack_evidence(action_loop: &mut ActionLoop, stream: &EqStream, gs: &GameState) {
        action_loop.age_attack_candidate(std::time::Duration::from_secs(1));
        action_loop.settle_attack_evidence(stream, gs);
    }

    /// The server OutOfOrder-ACKs every reliable packet sent so far (received, behind a gap),
    /// with any ACK time recorded dated `at`.
    pub fn out_of_order_ack_all(stream: &mut EqStream, at: std::time::Instant) {
        stream.out_of_order_ack_all_for_fixture(at);
    }

    /// An inbound hole is open: a later packet waits in the reorder buffer for a missing one.
    pub fn open_inbound_hole(stream: &mut EqStream) {
        stream.open_inbound_hole_for_fixture();
    }

    /// The pending tagged sell is past its evidence deadline.
    pub fn expire_pending_sell(action_loop: &mut ActionLoop) {
        action_loop.expire_pending_sell_for_fixture();
    }

    /// The transport saw a new run of missing inbound sequences.
    pub fn note_inbound_gap(stream: &mut EqStream) {
        stream.note_inbound_gap_for_fixture();
    }

    /// Age the swing held for a riposte notice past the hold, without settling it.
    pub fn age_attack_candidate(action_loop: &mut ActionLoop) {
        action_loop.age_attack_candidate(std::time::Duration::from_secs(1));
    }

    /// Run the tick's attack-evidence step without letting the riposte hold pass.
    pub fn settle_attack_evidence_now(action_loop: &mut ActionLoop, stream: &EqStream, gs: &GameState) {
        action_loop.settle_attack_evidence(stream, gs);
    }

    /// Deliver a traced shop reply the way `run_gameplay_phase` does: apply it, then let the
    /// action loop settle any awaited merchant open or buy.
    pub fn receive_shop_packet(
        action_loop: &mut ActionLoop,
        stream: &mut EqStream,
        gs: &mut GameState,
        opcode: u16,
        payload: &[u8],
    ) -> Option<u64> {
        let packet = stream.capture_fixture_packet(opcode, payload);
        gameplay::apply_gameplay_packet(stream, gs, &packet);
        action_loop.observe_shop_packet(stream, gs, &packet);
        packet.trace_n
    }

    pub fn try_inventory_send(stream: &mut EqStream, opcode: u16, id: &str) -> bool {
        stream.send_inventory_packets(&[(opcode, &[])], Some(&id.into()))
    }

    pub fn expire_pending_move(action_loop: &mut ActionLoop) {
        action_loop.expire_pending_move_for_fixture();
    }

    pub fn inventory_resync_item(slot: u16, item: u32) -> Vec<u8> {
        let mut blob = crate::item::test_fixtures::fixture();
        blob[26..28].copy_from_slice(&slot.to_le_bytes());
        let body = blob.windows(5).position(|bytes| bytes == b"IT63\0").unwrap() + 6;
        blob[body..body + 4].copy_from_slice(&item.to_le_bytes());
        let mut payload = 0x67u32.to_le_bytes().to_vec();
        payload.extend(blob);
        payload
    }

    #[derive(Default)]
    pub struct LootFixture(crate::corpse_loot::CorpseLoot);

    impl LootFixture {
        pub fn tick(&mut self, stream: &mut EqStream, gs: &mut GameState) {
            gameplay::drain_loot_packets(&mut self.0, stream, gs);
        }

        pub fn receive(&mut self, gs: &mut GameState, opcode: u16, payload: Vec<u8>) {
            let packet = crate::AppPacket { trace_n: None, opcode, payload };
            crate::packet_handler::apply_packet(gs, &packet);
            self.0.observe(gs, &packet, std::time::Instant::now());
        }

        pub fn receive_traced(&mut self, stream: &mut EqStream, gs: &mut GameState, opcode: u16, payload: &[u8]) -> Option<u64> {
            let packet = stream.capture_fixture_packet(opcode, payload);
            gameplay::apply_gameplay_packet(stream, gs, &packet);
            self.0.observe(gs, &packet, std::time::Instant::now());
            packet.trace_n
        }

        pub fn receive_catalog_item(&mut self, gs: &mut GameState) {
            let mut payload = 0x66u32.to_le_bytes().to_vec();
            payload.extend(crate::item::test_fixtures::fixture());
            self.receive(gs, crate::protocol::OP_ITEM_PACKET, payload);
        }
    }
}
