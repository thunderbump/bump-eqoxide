//! Combat command verbs — the fully-migrated reference for the Wave-2 fan-out (see `mod.rs`).
//!
//! Domain: `/v1/combat/*` targeting, auto-attack, consider, spell cast/memorize/scribe, plus the
//! one `/v1/pet/command` slot (which rides in `ipc::CombatSlots` — see its doc). Every method is a
//! thin typed read/write of a slot in `self.combat`; validation and packet-building stay where they
//! were (the HTTP handler and `ActionLoop::tick`). No behavior change — just one typed surface.

use super::actions::TracedRequest;
use eqoxide_ipc::{AttackOffOutcome, AttackOffSettled, ExplicitAttackOff};

/// Explicit offs sent per network drain at most.
pub const EXPLICIT_OFFS_PER_DRAIN: usize = 8;

/// What the host abandons when it reads explicit-off outcomes.
#[derive(Clone, Copy, Debug)]
pub enum Abandon {
    None,
    OtherZones(u64),
    All,
}

/// Remove the explicit offs accepted in a zone other than `current`.
fn drain_stale(offs: &mut Vec<ExplicitAttackOff>, current: u64) -> Vec<ExplicitAttackOff> {
    let (stale, live) = std::mem::take(offs).into_iter()
        .partition(|off| off.zone_epoch.is_some_and(|epoch| epoch != current));
    *offs = live;
    stale
}

/// See [`CommandState::start_or_renew_attack`].
#[derive(Debug, PartialEq, Eq)]
pub enum AttackStart {
    Renewed(Option<std::sync::Arc<str>>),
    MailboxBusy,
    NoTarget,
    Queued,
    ClaimRefused(&'static str),
}

/// One drained attack request; see [`CommandState::take_attack_request`].
#[derive(Debug)]
pub struct AttackDrain {
    pub on: bool,
    pub implicit_off: bool,
    /// Attribution for an implicit off, or for an on.
    pub command: Option<std::sync::Arc<str>>,
    /// Explicit offs, in request order. Non-empty only when `on` is false.
    pub explicit: Vec<ExplicitAttackOff>,
}
use super::{Action, CommandState};
use eqoxide_ipc::{CastEnd, CastRequest, CommandResult};
use tokio::sync::oneshot;

impl CommandState {
    // ── request_* : the VIEW (UI click-handlers + HTTP handlers) makes these writes ──────────────

    /// Target a spawn (POST /v1/combat/target{,/name}, the Target/Actions windows). The drain
    /// (`take_target`) auto-considers it. Caller validates the id is in-zone first.
    pub fn request_target(&self, spawn_id: u32) -> bool {
        self.enqueue(&self.combat.target, spawn_id, false, Action::CombatTarget)
    }

    /// Toggle auto-attack (POST/DELETE /v1/combat/attack, the Attack button). `on` = engage.
    /// An off here is explicit: it is sent even if the client believes attack is already off. It
    /// carries no packet attribution (packet command IDs are v2 command IDs) and no zone.
    ///
    /// An off is accepted over anything queued: over a queued on it replaces it, and over a queued
    /// off (an implicit one from a halt, or another explicit one) it adds its own explicit entry,
    /// so a v1 `DELETE` is never refused as busy. An on over a queued request is refused, as for
    /// every single-slot mailbox.
    pub fn request_attack(&self, on: bool) -> bool {
        let key = std::sync::Arc::as_ptr(&self.combat.attack) as usize;
        let mut slot = self.combat.attack.lock().unwrap();
        match (*slot, on) {
            (Some(true), false) => {
                // An off replaces a queued on, which is never sent.
                self.actions.replace_with_safety(key, None);
                self.combat.attack_off_explicit.lock().unwrap().push(ExplicitAttackOff {
                    action_id: self.actions.accept_entry(),
                    ..ExplicitAttackOff::default()
                });
                *slot = Some(false);
            }
            (Some(false), false) | (None, false) => {
                self.combat.attack_off_explicit.lock().unwrap().push(ExplicitAttackOff {
                    action_id: self.actions.accept_entry(),
                    ..ExplicitAttackOff::default()
                });
                *slot = Some(false);
            }
            (None, true) => *slot = Some(true),
            (Some(_), _) => return false,
        }
        if on {
            self.actions.accept(key, false, Action::CombatAttack);
        }
        true
    }

    /// Implicit safety off (a halt, lease expiry, sit, camp), last-wins over a queued on. The
    /// network owner sends it only while attack is on; with attack off it is drained and nothing
    /// goes on the wire. An overwritten attack must never lend its ID to the off packet.
    ///
    /// An explicit off satisfies this safety stop if it sends. Otherwise the drain still owes
    /// the implicit stop. A tagged safety stop owns its packet when no explicit off is queued.
    pub fn overwrite_attack_off(&self, command: Option<&str>) {
        let key = std::sync::Arc::as_ptr(&self.combat.attack) as usize;
        let mut slot = self.combat.attack.lock().unwrap();
        *self.combat.attack_off_implicit.lock().unwrap() = true;
        if *slot == Some(false) {
            if command.is_some() && self.combat.attack_off_explicit.lock().unwrap().is_empty() {
                self.actions.set_packet_command(key, command);
            }
            return;
        }
        *slot = Some(false);
        self.actions.replace_with_safety(key, command);
    }

    /// Explicit off (the `attack_off` command), last-wins over a queued on, and always sent while
    /// its zone lasts: it is a script's safety stop and a tester's way to send a redundant off.
    /// Each call is its own packet, attributed to `command`. An off accepted in zone `zone_epoch`
    /// and drained after that zone ended is dropped: the new zone's server starts with attack off.
    pub fn force_attack_off(&self, command: Option<&str>, zone_epoch: Option<u64>) {
        let key = std::sync::Arc::as_ptr(&self.combat.attack) as usize;
        let mut slot = self.combat.attack.lock().unwrap();
        let explicit = ExplicitAttackOff {
            command: command.map(std::sync::Arc::from),
            zone_epoch,
            action_id: self.actions.accept_entry(),
        };
        if zone_epoch.is_some_and(|epoch| self.actions.zone_departed(epoch)) {
            self.settle_attack_offs(vec![explicit], AttackOffOutcome::ZoneEnded);
            return;
        }
        if *slot != Some(false) {
            *slot = Some(false);
            self.actions.replace_with_safety(key, None);
        }
        self.combat.attack_off_explicit.lock().unwrap().push(explicit);
    }

    /// The stream is retiring now, even if the next zone never completes its handshake.
    pub fn depart_attack_zone(&self, epoch: u64) {
        let _slot = self.combat.attack.lock().unwrap();
        self.actions.set_departed_zone(epoch);
        let stale = {
            let mut queued = self.combat.attack_off_explicit.lock().unwrap();
            let (stale, keep) = std::mem::take(&mut *queued).into_iter()
                .partition(|off| off.zone_epoch == Some(epoch));
            *queued = keep;
            stale
        };
        self.settle_attack_offs(stale, AttackOffOutcome::ZoneEnded);
    }

    /// A headless `attack`, decided in one step under the attack slot's lock (design A2.4):
    /// - `Renewed(origin)`: the network owner's last attack request left attack on and nothing is
    ///   queued behind it. Nothing is queued or sent; `origin` is the command that turned attack
    ///   on (`None` for a v1 or UI toggle).
    /// - `MailboxBusy`: a request is already queued (an off about to stop attack, or an on not
    ///   yet taken).
    /// - `NoTarget`: attack would have to start, and `can_start` (a live NPC target in range) is
    ///   false.
    /// - `Queued`: the on is queued, attributed through the caller's tracker context.
    ///
    /// One step, so an on taken by the network owner between a check and an enqueue can never
    /// let a second on through.
    pub fn start_or_renew_attack(&self, can_start: bool) -> AttackStart {
        let key = std::sync::Arc::as_ptr(&self.combat.attack) as usize;
        let mut slot = self.combat.attack.lock().unwrap();
        {
            let wire = self.combat.attack_wire.lock().unwrap();
            if slot.is_none() && wire.on {
                return match self.actions.claim_current() {
                    Ok(()) => AttackStart::Renewed(wire.origin.clone()),
                    Err(reason) => AttackStart::ClaimRefused(reason),
                };
            }
        }
        if slot.is_some() {
            return AttackStart::MailboxBusy;
        }
        if !can_start {
            return AttackStart::NoTarget;
        }
        *slot = Some(true);
        // Awaited: the originating attack stays `sent` until an attributed swing confirms it or
        // attack ends, never `unknown` at the drain.
        self.actions.accept(key, true, Action::CombatAttack);
        AttackStart::Queued
    }

    /// The network owner's zone change: the new zone's server starts with attack off.
    pub fn attack_wire_reset(&self) {
        let _slot = self.combat.attack.lock().unwrap();
        let ended = std::mem::take(&mut *self.combat.attack_wire.lock().unwrap());
        self.end_unconfirmed_attack(ended);
    }

    /// Consider a spawn (POST /v1/combat/consider, the Consider button) — con color/faction reply.
    pub fn request_consider(&self, spawn_id: u32) -> bool {
        self.enqueue(&self.combat.consider, spawn_id, false, Action::CombatConsider)
    }

    /// Cast a memorized gem, a spell id, or an item clicky (POST /v1/combat/cast, the spell-gem /
    /// spellbook windows). The handler builds the [`CastRequest`]; the drain resolves the target.
    pub fn request_cast(&self, req: CastRequest) -> bool {
        self.enqueue(&self.combat.cast, req, false, Action::CombatCast)
    }

    /// Command-with-result cast (A3 Migration 3, #448): queue the SAME cast as `request_cast` but hand
    /// in a `oneshot::Sender<CommandResult<CastEnd>>` the net thread fulfils with the TRUE outcome.
    /// POST /v1/combat/cast awaits the matching receiver under a timeout so it reports the real result
    /// (completed / fizzled / interrupted / refused / unconfirmed) instead of a premature queued 200.
    /// Writes the sibling `cast_await` slot — the fire-and-forget `cast` slot (UI path) is left
    /// untouched. See `crate::command_state::result`.
    pub fn request_cast_await(&self, req: CastRequest, tx: oneshot::Sender<CommandResult<CastEnd>>) -> bool {
        self.enqueue(&self.combat.cast_await, (req, tx), true, Action::CombatCastAwait)
    }

    /// Memorize a known spell (`scribing = 1`) or scribe a scroll (`scribing = 0`) into a book/gem
    /// `slot` (POST /v1/combat/{memorize,scribe}). `from` is the scroll's inventory wire slot for a
    /// scribe (moved to cursor first by the drain), `None` for a memorize. Tuple shape preserved
    /// verbatim from `ipc::MemSpellReq`.
    pub fn request_mem_spell(&self, slot: u32, spell_id: u32, scribing: u32, from: Option<u32>) -> bool {
        self.enqueue(&self.combat.mem_spell, (slot, spell_id, scribing, from), false, Action::CombatMemSpell)
    }

    /// Queue one OP_PetCommands byte (POST /v1/pet/command, the Pet window). See `PET_*` constants.
    pub fn request_pet_command(&self, cmd: u8) -> bool {
        self.enqueue(&self.combat.pet_cmd, cmd, false, Action::CombatPetCmd)
    }

    // ── take_* : the MODEL (`ActionLoop::tick`) drains these once per tick ────────────────────────

    /// Drain a pending target request. `Some(spawn_id)` if one was queued since the last tick.
    pub fn take_target(&self) -> Option<u32> {
        self.dequeue(&self.combat.target)
    }

    pub fn take_target_with_command(&self) -> Option<TracedRequest<u32>> {
        self.dequeue_with_command(&self.combat.target)
    }

    /// Drain a pending auto-attack toggle. `Some(true)` = engage, `Some(false)` = disengage.
    pub fn take_attack(&self) -> Option<bool> {
        self.take_attack_request(None).map(|drain| drain.on)
    }

    pub fn take_attack_with_command(&self) -> Option<TracedRequest<bool>> {
        self.take_attack_request(None).map(|drain| (drain.on, drain.command))
    }

    /// Drain the attack slot: the payload, the implicit packet attribution, and every explicit off
    /// queued with it, all taken under the slot lock so they belong to this payload. With
    /// `zone_epoch`, an explicit off accepted in another zone is not returned: it is settled as
    /// not sent, under the same lock, so the host can publish its receipt.
    pub fn take_attack_request(&self, zone_epoch: Option<u64>) -> Option<AttackDrain> {
        self.take_attack_matching(zone_epoch, false)
    }

    pub fn has_priority_attack_request(&self) -> bool {
        self.combat.attack_off_explicit.lock().unwrap().iter().any(|off| off.command.is_some())
    }

    pub fn take_priority_attack_request(&self, zone_epoch: u64) -> Option<AttackDrain> {
        self.take_attack_matching(Some(zone_epoch), true)
    }

    fn take_attack_matching(&self, zone_epoch: Option<u64>, priority_only: bool) -> Option<AttackDrain> {
        let mut slot = self.combat.attack.lock().unwrap();
        if priority_only && !self.combat.attack_off_explicit.lock().unwrap().iter().any(|off| off.command.is_some()) {
            return None;
        }
        let on = slot.take()?;
        let implicit_off = std::mem::take(&mut *self.combat.attack_off_implicit.lock().unwrap());
        let mut explicit = std::mem::take(&mut *self.combat.attack_off_explicit.lock().unwrap());
        let had_explicit = !explicit.is_empty();
        if let Some(current) = zone_epoch {
            let stale = drain_stale(&mut explicit, current);
            self.settle_attack_offs(stale, AttackOffOutcome::ZoneEnded);
        }
        // A burst of explicit offs goes out a few per network tick, so the transport processes
        // acknowledgements between them; the rest stay queued with the off still in the slot.
        let capped = explicit.len() > EXPLICIT_OFFS_PER_DRAIN;
        if capped {
            let rest = explicit.split_off(EXPLICIT_OFFS_PER_DRAIN);
            *self.combat.attack_off_explicit.lock().unwrap() = rest;
            *slot = Some(on);
        }
        if let Some(epoch) = zone_epoch {
            explicit.retain(|off| {
                let Some(id) = off.action_id else { return true; };
                if let Err(reason) = self.actions.claim_entry(id, epoch, off.command.is_some()) {
                    self.actions.finish(id, "refused", reason);
                    return false;
                }
                true
            });
        }
        if capped {
            if implicit_off || !explicit.is_empty() {
                let ended = std::mem::take(&mut *self.combat.attack_wire.lock().unwrap());
                self.end_unconfirmed_attack(ended);
            }
            return Some(AttackDrain { on, implicit_off, command: None, explicit });
        }
        // A stale zone fence belongs to the request that set it; explicit offs carry their own zone
        // and are sent regardless. Any independent safety stop left by an entirely refused
        // batch is untagged.
        let command = match self.actions.drain(std::sync::Arc::as_ptr(&self.combat.attack) as usize) {
            Ok(command) => command.filter(|_| !had_explicit || !explicit.is_empty()),
            Err(_) if !explicit.is_empty() => None,
            Err(_) => return None,
        };
        // Whatever the network owner then sends, this request decides the state: an on turns
        // attack on, owned by its command; any off leaves it off.
        let mut wire = self.combat.attack_wire.lock().unwrap();
        if (!on && (implicit_off || !explicit.is_empty())) || (on && !wire.on) {
            let ended = std::mem::replace(&mut *wire, eqoxide_ipc::AttackWire {
                on,
                origin: command.clone().filter(|_| on),
                ..Default::default()
            });
            self.end_unconfirmed_attack(ended);
        }
        Some(AttackDrain { on, implicit_off, command, explicit })
    }

    /// Called by the network owner right after it sends an on: bind the originating attack's
    /// target and zone (design A2.4). Only a swing at that target in that zone can confirm it.
    ///
    /// Only the on that turned attack on for `command` binds; a later legacy on (a UI toggle)
    /// never moves an outstanding attack's target.
    pub fn bind_attack_target(
        &self,
        command: Option<&std::sync::Arc<str>>,
        target: Option<u32>,
        target_name: Option<String>,
        target_command: Option<std::sync::Arc<str>>,
        zone_epoch: u64,
    ) {
        let _slot = self.combat.attack.lock().unwrap();
        let mut wire = self.combat.attack_wire.lock().unwrap();
        if wire.on && wire.confirmation.is_none() && wire.target.is_none()
            && command.is_some() && wire.origin.as_ref() == command
        {
            wire.target = target;
            wire.target_name = target_name;
            wire.target_command = target_command;
            wire.zone_epoch = zone_epoch;
        }
    }

    /// The bound target is no longer the one the attack was started at (a retarget, or the
    /// spawn is gone): no later swing can be attributed to the originating attack, so its
    /// evidence window ends.
    pub fn end_attack_window(&self, command: &str) {
        let _slot = self.combat.attack.lock().unwrap();
        let mut wire = self.combat.attack_wire.lock().unwrap();
        if wire.origin.as_deref() == Some(command) && wire.confirmation.is_none() && wire.target.is_some() {
            wire.target = None;
            drop(wire);
            self.actions.finish_command(command, "unconfirmed", "no_server_evidence_within_window");
        }
    }

    /// What the network owner holds for attack now.
    pub fn attack_wire(&self) -> eqoxide_ipc::AttackWire {
        let _slot = self.combat.attack.lock().unwrap();
        self.combat.attack_wire.lock().unwrap().clone()
    }

    /// The first attributed swing confirms the originating attack, once. Returns whether this
    /// call confirmed it; the caller attaches the swing's packet to the command first.
    pub fn confirm_attack(&self, command: &str, target: u32, combat_id: u64, timing: eqoxide_ipc::AttackSwingTiming) -> bool {
        let _slot = self.combat.attack.lock().unwrap();
        let mut wire = self.combat.attack_wire.lock().unwrap();
        if !wire.on || wire.origin.as_deref() != Some(command) || wire.target != Some(target)
            || wire.confirmation.is_some()
        {
            return false;
        }
        let confirmation = eqoxide_ipc::AttackConfirmation {
            command: command.into(), target, combat_id, target_command: wire.target_command.clone(), timing,
        };
        wire.confirmation = Some(confirmation.clone());
        drop(wire);
        self.combat.attack_confirmations.lock().unwrap().push(confirmation);
        self.actions.finish_command(command, "confirmed", "attributed_swing");
        true
    }

    /// Take the confirmation recorded for `command`, whether or not attack has since ended.
    pub fn take_attack_confirmation(&self, command: &str) -> Option<eqoxide_ipc::AttackConfirmation> {
        let mut confirmations = self.combat.attack_confirmations.lock().unwrap();
        let i = confirmations.iter().position(|confirmation| confirmation.command.as_ref() == command)?;
        Some(confirmations.remove(i))
    }

    /// Attack ended (an off taken, or a zone change) before any attributed swing: the originating
    /// attack's evidence window has lapsed. A confirmed attack is already terminal.
    fn end_unconfirmed_attack(&self, ended: eqoxide_ipc::AttackWire) {
        if let (true, Some(origin), None) = (ended.on, ended.origin, ended.confirmation) {
            self.actions.finish_command(&origin, "unconfirmed", "no_server_evidence_within_window");
        }
    }

    pub fn complete_attack_off(&self, off: &ExplicitAttackOff) {
        if let Some(id) = off.action_id {
            self.actions.finish(id, "unconfirmed", "no_server_receipt_in_protocol");
        }
        if let Some(command) = &off.command {
            self.attack_off_sent(command);
        }
    }

    /// Record that the network owner put this explicit off on the wire.
    pub fn attack_off_sent(&self, command: &std::sync::Arc<str>) {
        self.combat.attack_off_settled.lock().unwrap()
            .push(AttackOffSettled { command: command.clone(), outcome: AttackOffOutcome::Sent });
    }

    /// The host's read of explicit-off outcomes, once per tick before its fences. Under the slot
    /// lock, so no drain can send what is settled here as not sent:
    /// - `Abandon::OtherZones(epoch)`: the host has just seen the zone change to `epoch`; every
    ///   explicit off still queued from an earlier zone is settled as `ZoneEnded`.
    /// - `Abandon::All`: the session has ended; every queued explicit off is `SessionEnded`.
    pub fn take_attack_off_settlements(&self, abandon: Abandon) -> Vec<AttackOffSettled> {
        let _slot = self.combat.attack.lock().unwrap();
        let mut queued = self.combat.attack_off_explicit.lock().unwrap();
        match abandon {
            Abandon::None => {}
            Abandon::OtherZones(current) => {
                let stale = drain_stale(&mut queued, current);
                self.settle_attack_offs(stale, AttackOffOutcome::ZoneEnded);
            }
            Abandon::All => {
                let all = std::mem::take(&mut *queued);
                self.settle_attack_offs(all, AttackOffOutcome::SessionEnded);
            }
        }
        drop(queued);
        std::mem::take(&mut *self.combat.attack_off_settled.lock().unwrap())
    }

    fn settle_attack_offs(&self, offs: Vec<ExplicitAttackOff>, outcome: AttackOffOutcome) {
        for off in &offs {
            if let Some(id) = off.action_id {
                let reason = match outcome {
                    AttackOffOutcome::ZoneEnded => "stale_zone_epoch_before_dispatch",
                    _ => "not_ready",
                };
                self.actions.cancel_entry(id, reason);
            }
        }
        let mut settled = self.combat.attack_off_settled.lock().unwrap();
        settled.extend(offs.into_iter().filter_map(|off| off.command).map(|command| AttackOffSettled { command, outcome }));
    }

    /// Drain a pending consider request.
    pub fn take_consider(&self) -> Option<u32> {
        self.dequeue(&self.combat.consider)
    }

    /// Drain a pending cast request.
    pub fn take_cast(&self) -> Option<CastRequest> {
        self.dequeue(&self.combat.cast)
    }

    /// Drain a pending awaited-cast request as `(CastRequest, Sender)` (A3 Migration 3, #448).
    /// `ActionLoop::drain_cast` takes this, sends the cast, and parks the `Sender` in `pending_cast`
    /// until the cast's outcome transition lands (or fires `Refused` immediately if it never started).
    /// Sibling of `take_cast`.
    pub fn take_cast_await(&self) -> Option<(CastRequest, oneshot::Sender<CommandResult<CastEnd>>)> {
        self.dequeue(&self.combat.cast_await)
    }

    /// Drain a pending memorize/scribe request as `(slot, spell_id, scribing, from)`.
    pub fn take_mem_spell(&self) -> Option<(u32, u32, u32, Option<u32>)> {
        self.dequeue(&self.combat.mem_spell)
    }

    /// Drain a pending pet command byte.
    pub fn take_pet_command(&self) -> Option<u8> {
        self.dequeue(&self.combat.pet_cmd)
    }
}

#[cfg(test)]
mod attack_batch_tests {
    use super::*;

    #[test]
    fn attack_wire_is_off_as_soon_as_the_first_off_batch_drains() {
        let command = CommandState::default();
        assert!(command.request_attack(true));
        assert!(command.take_attack_request(Some(0)).unwrap().on);
        for _ in 0..=EXPLICIT_OFFS_PER_DRAIN {
            assert!(command.request_attack(false));
        }
        let batch = command.take_attack_request(Some(0)).unwrap();
        assert_eq!(batch.explicit.len(), EXPLICIT_OFFS_PER_DRAIN);
        assert!(!command.combat.attack_wire.lock().unwrap().on);
        assert_eq!(command.start_or_renew_attack(true), AttackStart::MailboxBusy);
    }
}

#[cfg(test)]
mod tests {
    use super::CommandState;

    /// The core invariant of the facade: a `request_*` write and the matching `take_*` drain touch
    /// the SAME slot, the drain removes it (so a stale command can't fire twice), and a second drain
    /// sees nothing. Proven for every combat verb.
    #[test]
    fn request_then_take_round_trips_each_combat_slot() {
        let cs = CommandState::default();

        // request_target → take_target (once), then empty.
        cs.request_target(42);
        assert_eq!(cs.take_target(), Some(42));
        assert_eq!(cs.take_target(), None, "a drained target must not re-fire");

        cs.request_attack(true);
        assert_eq!(cs.take_attack(), Some(true));
        assert_eq!(cs.take_attack(), None);

        cs.request_consider(7);
        assert_eq!(cs.take_consider(), Some(7));
        assert_eq!(cs.take_consider(), None);

        cs.request_cast(eqoxide_ipc::CastRequest { gem: 3, target_id: Some(9), item_slot: None });
        let cast = cs.take_cast().expect("cast queued");
        assert_eq!((cast.gem, cast.target_id, cast.item_slot), (3, Some(9), None));
        assert!(cs.take_cast().is_none());

        cs.request_mem_spell(2, 202, 1, None);
        assert_eq!(cs.take_mem_spell(), Some((2, 202, 1, None)));
        assert_eq!(cs.take_mem_spell(), None);

        cs.request_pet_command(2);
        assert_eq!(cs.take_pet_command(), Some(2));
        assert_eq!(cs.take_pet_command(), None);
    }

    /// A slot with nothing queued drains to `None` — no phantom command.
    #[test]
    fn take_on_empty_slot_is_none() {
        let cs = CommandState::default();
        assert_eq!(cs.take_target(), None);
        assert_eq!(cs.take_attack(), None);
        assert!(cs.take_cast().is_none())
    }

    /// PR #9 round 2: renewal and enqueue are one decision. An on queued and then taken by the
    /// network owner makes the next attack a renewal; it can never queue a second on.
    #[test]
    fn start_or_renew_never_queues_a_second_on() {
        let cs = CommandState::default();
        assert_eq!(cs.start_or_renew_attack(true), super::AttackStart::Queued);
        assert_eq!(cs.start_or_renew_attack(true), super::AttackStart::MailboxBusy,
            "an on queued and not yet taken: not a renewal, and no second on");
        let drained = cs.take_attack_request(None).unwrap();
        assert!(drained.on);
        assert_eq!(cs.start_or_renew_attack(true), super::AttackStart::Renewed(None),
            "taken: attack is on, so this is a renewal and nothing is queued");
        assert!(cs.take_attack_request(None).is_none(), "no second on in the slot");
        cs.overwrite_attack_off(None);
        assert_eq!(cs.start_or_renew_attack(true), super::AttackStart::MailboxBusy,
            "an off queued: not a renewal");
        cs.take_attack_request(None).unwrap();
        assert_eq!(cs.start_or_renew_attack(false), super::AttackStart::NoTarget,
            "off, and no target to start with");
    }
}
