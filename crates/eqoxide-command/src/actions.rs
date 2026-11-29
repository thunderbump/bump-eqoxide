use std::{collections::{HashMap, VecDeque}, future::Future, sync::{Arc, Mutex, Weak, atomic::{AtomicBool, Ordering}}, time::Duration};

use tokio::time::Instant;
use crate::ClaimSlot;

/// Names one tracked command slot as a typed variant instead of a string.
///
/// [`CommandState::refuse_drained`] is called from `eqoxide-net` and must name the same slot the
/// `enqueue` here filled. With bare strings, a rename on one side silently matched nothing: the
/// action fell through to [`DrainScope`] and reported `unconfirmed` /
/// `no_server_receipt_in_protocol` instead of `refused`, with no error anywhere. A variant
/// makes that divergence a compile failure. The label text is derived from the `group.slot` idents,
/// so it cannot drift from the field path `enqueue` locks.
macro_rules! action_labels {
    ($($variant:ident => $group:ident . $slot:ident),* $(,)?) => {
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        pub enum Action { $($variant,)* }
        impl Action {
            /// The `domain.slot` text. Operator-facing only — correlation uses the variant.
            pub const fn label(self) -> &'static str {
                match self { $(Action::$variant => concat!(stringify!($group), ".", stringify!($slot)),)* }
            }
            #[cfg(test)]
            const ALL: &'static [Action] = &[$(Action::$variant,)*];
        }
    };
}
action_labels! {
    CombatTarget          => combat.target,
    CombatAttack          => combat.attack,
    CombatConsider        => combat.consider,
    CombatCast            => combat.cast,
    CombatCastAwait       => combat.cast_await,
    CombatMemSpell        => combat.mem_spell,
    CombatPetCmd          => combat.pet_cmd,
    MerchantBuy           => merchant.buy,
    MerchantBuyAwait      => merchant.buy_await,
    MerchantSell          => merchant.sell,
    MerchantTrade         => merchant.trade,
    MerchantOpenAwait     => merchant.open_await,
    InventoryMoveReq      => inventory.move_req,
    InteractHail          => interact.hail,
    InteractSay           => interact.say,
    InteractLoot          => interact.loot,
    InteractGive          => interact.give,
    InteractGiveAwait     => interact.give_await,
    InteractDoorClick     => interact.door_click,
    InteractSit           => interact.sit,
    InteractRunMode       => interact.run_mode,
    InteractDialogueClick => interact.dialogue_click,
    InteractReadBook      => interact.read_book,
    QuestAcceptTask       => quest.accept_task,
    QuestCancelTask       => quest.cancel_task,
    GroupInvite           => group.group_invite,
    GroupAccept           => group.group_accept,
    GroupDecline          => group.group_decline,
    GroupLeave            => group.group_leave,
    GroupKick             => group.group_kick,
    GroupMakeLeader       => group.group_make_leader,
    GuildAction           => guild.guild_action,
    TrainerOpenReq        => trainer.trainer_open_req,
    TrainerTrainReq       => trainer.trainer_train_req,
    ChatSend              => chat.chat_send,
    LifecycleCamp         => lifecycle.camp,
    LifecycleRespawn      => lifecycle.respawn,
    LifecycleCrossZone    => lifecycle.cross_zone,
}

#[derive(Clone, Default)]
pub struct ActionTracker(Arc<Mutex<State>>);
#[derive(Default)]
struct State {
    next: u64,
    zone_epoch: u64,
    departed_zone: Option<u64>,
    player_dead: bool,
    fences: HashMap<usize, (u64, u64)>,
    slot_claims: HashMap<usize, ClaimBinding>,
    fifo_fences: HashMap<usize, VecDeque<FifoEntry>>,
    packet_commands: HashMap<usize, Arc<str>>,
    pending: HashMap<u64, Pending>,
    claims: HashMap<Arc<str>, Weak<ClaimSlot>>,
    active_camp: Option<Arc<str>>,
    active_loot: Option<Arc<ClaimSlot>>,
    queued: HashMap<usize, Vec<u64>>,
    names: HashMap<usize, Action>,
    drained: HashMap<usize, Vec<u64>>,
    held: HashMap<(Action, u64), Vec<u64>>,
    events: Vec<ActionRecord>,
}
type PacketCommand = Option<Arc<str>>;
pub(crate) type TracedRequest<T> = (T, PacketCommand);

struct ClaimBinding {
    id: u64,
    slot: Arc<ClaimSlot>,
    allow_dead: bool,
}

impl ClaimBinding {
    fn try_claim(&self, state: &State) -> Result<(), &'static str> {
        if state.player_dead && !self.allow_dead {
            self.slot.try_cancel("dead");
        }
        self.slot.try_claim(state.zone_epoch, std::time::Instant::now())
    }
}

struct FifoEntry {
    fence: Option<(u64, u64)>,
    claim: Option<ClaimBinding>,
    command: PacketCommand,
}

struct Pending { kind: String, accepted: bool, deadline: Instant, zone_epoch: Option<u64>, claim: Option<Arc<ClaimSlot>>, spans_fences: bool, command: PacketCommand }
#[derive(Clone, Debug)]
pub struct ActionRecord { pub id: u64, pub kind: String, pub result: String, pub reason: String, pub related_command: Option<Arc<str>> }
#[derive(Clone)]
pub struct ActionContext {
    tracker: ActionTracker,
    id: u64,
    accepted: Arc<AtomicBool>,
    packet_command: PacketCommand,
}
tokio::task_local! { static CONTEXT: ActionContext; }
impl ActionContext {
    /// Bind the headless ID before enqueue: the net owner can drain before the host sees acceptance.
    pub fn with_packet_command(mut self, id: &str) -> Self {
        self.packet_command = Some(id.into());
        self
    }
    pub fn id(&self) -> u64 { self.id }
    pub fn accepted(&self) -> bool { self.accepted.load(Ordering::Acquire) }
    pub async fn scope<F: Future>(&self, future: F) -> F::Output { CONTEXT.scope(self.clone(), future).await }
}
impl ActionTracker {
    pub fn begin(&self, kind: &str) -> ActionContext {
        let mut state = self.0.lock().unwrap();
        state.next = state.next.checked_add(1).expect("action ID exhausted");
        let id = state.next;
        state.pending.insert(id, Pending { kind: kind.into(), accepted: false, deadline: Instant::now() + Duration::from_secs(30), zone_epoch: None, claim: None, spans_fences: false, command: None });
        ActionContext { tracker: self.clone(), id, accepted: Arc::new(AtomicBool::new(false)), packet_command: None }
    }
    /// Attach caller knowledge to the network mailbox, without changing legacy UI callers.
    pub fn begin_for_zone(&self, kind: &str, zone_epoch: u64) -> ActionContext {
        let context = self.begin(kind);
        self.0.lock().unwrap().pending.get_mut(&context.id).unwrap().zone_epoch = Some(zone_epoch);
        context
    }
    pub fn begin_claim(&self, kind: &str, command: &str, claim: Arc<ClaimSlot>, spans_fences: bool) -> ActionContext {
        let context = self.begin(kind).with_packet_command(command);
        let mut state = self.0.lock().unwrap();
        state.claims.retain(|_, claim| claim.strong_count() > 0);
        state.claims.insert(command.into(), Arc::downgrade(&claim));
        let pending = state.pending.get_mut(&context.id).unwrap();
        pending.claim = Some(claim);
        pending.spans_fences = spans_fences;
        pending.command = context.packet_command.clone();
        context
    }

    pub fn claim_slot(&self, command: &str) -> Option<Arc<ClaimSlot>> {
        self.0.lock().unwrap().claims.get(command).and_then(Weak::upgrade)
    }

    pub fn claim_packet(&self, command: &str, n: u64) {
        if let Some(claim) = self.claim_slot(command) {
            claim.packet(n);
        }
    }

    pub fn set_loot_execution(&self, command: Option<&str>) {
        let mut state = self.0.lock().unwrap();
        let next = command.and_then(|command| state.claims.get(command)).and_then(Weak::upgrade);
        if let Some(next) = &next { next.set_loot_active(true); }
        if let Some(previous) = std::mem::replace(&mut state.active_loot, next) {
            previous.set_loot_active(false);
            previous.finish();
        }
    }

    pub fn fence_loot(&self, reason: &'static str) {
        let active = self.0.lock().unwrap().active_loot.clone();
        if let Some(claim) = active {
            claim.try_cancel(reason);
        }
    }

    fn claim_pending(state: &State, id: u64) -> Result<(), &'static str> {
        if let Some(claim) = state.pending.get(&id).and_then(|p| p.claim.as_ref()) {
            if state.player_dead { claim.try_cancel("dead"); }
            claim.try_claim(state.zone_epoch, std::time::Instant::now())?;
        }
        Ok(())
    }

    pub(crate) fn claim_current(&self) -> Result<(), &'static str> {
        if let Ok(context) = CONTEXT.try_with(Clone::clone) {
            if Arc::ptr_eq(&self.0, &context.tracker.0) {
                Self::claim_pending(&self.0.lock().unwrap(), context.id)?;
            }
        }
        Ok(())
    }

    /// Explicit offs carry their own tracker ID, even when they share the attack mailbox.
    pub(crate) fn accept_entry(&self) -> Option<u64> {
        let context = CONTEXT.try_with(Clone::clone).ok().filter(|c| Arc::ptr_eq(&self.0, &c.tracker.0))?;
        let mut state = self.0.lock().unwrap();
        let pending = state.pending.get_mut(&context.id)?;
        pending.accepted = true;
        pending.deadline = Instant::now() + Duration::from_secs(30);
        context.accepted.store(true, Ordering::Release);
        Some(context.id)
    }

    pub(crate) fn claim_entry(&self, id: u64, epoch: u64, headless: bool) -> Result<(), &'static str> {
        let state = self.0.lock().unwrap();
        if let Some(claim) = state.pending.get(&id).and_then(|p| p.claim.as_ref()) {
            claim.try_claim(epoch, std::time::Instant::now())?;
        } else if headless {
            return Err("cancelled");
        }
        Ok(())
    }

    pub(crate) fn cancel_entry(&self, id: u64, reason: &'static str) {
        let claim = self.0.lock().unwrap().pending.get(&id).and_then(|p| p.claim.clone());
        if let Some(claim) = claim {
            claim.try_cancel(reason);
        }
        self.finish(id, "refused", reason);
    }

    /// Called by the sole network owner before draining any gameplay commands.
    pub fn set_zone_epoch(&self, zone_epoch: u64) { self.0.lock().unwrap().zone_epoch = zone_epoch; }
    pub(crate) fn set_departed_zone(&self, epoch: u64) {
        self.0.lock().unwrap().departed_zone = Some(epoch);
    }

    pub(crate) fn zone_departed(&self, epoch: u64) -> bool {
        self.0.lock().unwrap().departed_zone == Some(epoch)
    }

    pub fn set_player_dead(&self, player_dead: bool) {
        self.0.lock().unwrap().player_dead = player_dead;
    }

    pub fn is_accepted(&self, id: u64) -> bool { self.0.lock().unwrap().pending.get(&id).is_some_and(|p| p.accepted) }
    pub fn discard(&self, id: u64) { self.0.lock().unwrap().pending.remove(&id); }
    pub fn finish(&self, id: u64, result: &str, reason: &str) {
        self.finish_with_related(id, result, reason, None);
    }

    fn finish_with_related(&self, id: u64, result: &str, reason: &str, related_command: Option<Arc<str>>) {
        let mut state = self.0.lock().unwrap();
        if let Some(pending) = state.pending.remove(&id) {
            state.held.retain(|_, ids| { ids.retain(|&held| held != id); !ids.is_empty() });
            if !pending.spans_fences || result == "refused" {
                if let Some(claim) = &pending.claim {
                    if pending.kind != "loot" { claim.finish(); }
                }
            }
            if pending.accepted { state.events.push(ActionRecord { id, kind: pending.kind, result: result.into(), reason: reason.into(), related_command }); }
        }
    }
    pub fn finish_command(&self, command: &str, result: &str, reason: &str) {
        let id = self.0.lock().unwrap().pending.iter().find_map(|(&id, pending)| {
            (pending.command.as_deref() == Some(command)).then_some(id)
        });
        if let Some(id) = id {
            self.finish(id, result, reason);
        }
    }

    /// A tagged request waits for the verdict of its own loot execution after the open sends.
    pub fn park_loot_command(&self) {
        self.take_drained(Action::InteractLoot);
    }

    pub fn camp_started(&self, owner: Option<Arc<str>>) {
        self.0.lock().unwrap().active_camp = owner;
    }

    pub fn camp_cancelled(&self, toggle: Option<&str>) {
        let (owner, original_id, toggle_id) = {
            let mut state = self.0.lock().unwrap();
            let owner = state.active_camp.take();
            let find = |command: Option<&str>| {
                command.and_then(|command| state.pending.iter().find_map(|(&id, pending)| {
                    (pending.command.as_deref() == Some(command)).then_some(id)
                }))
            };
            let original_id = find(owner.as_deref());
            (owner, original_id, find(toggle))
        };
        if let Some(id) = original_id {
            if let Some(claim) = owner.as_ref().and_then(|owner| self.claim_slot(owner)) {
                claim.try_cancel("cancelled");
                claim.finish();
            }
            self.finish(id, "unconfirmed", "cancelled");
        }
        if let Some(id) = toggle_id {
            if let Some(claim) = toggle.and_then(|toggle| self.claim_slot(toggle)) {
                claim.finish();
            }
            self.finish_with_related(id, "applied_local", "camp_cancelled", owner);
        }
    }

    pub fn take_events(&self) -> Vec<ActionRecord> { std::mem::take(&mut self.0.lock().unwrap().events) }
    pub fn expire(&self) {
        let expired: Vec<_> = self.0.lock().unwrap().pending.iter().filter_map(|(&id, pending)| {
            (pending.accepted && !pending.spans_fences)
                .then(|| (id, pending.deadline, pending.claim.clone()))
        }).collect();
        for (id, deadline, claim) in expired {
            if let Some(claim) = claim {
                if std::time::Instant::now() >= claim.deadline()
                    && claim.cancel_unclaimed("dispatch_timeout").is_some()
                {
                    self.finish(id, "refused", "dispatch_timeout");
                    continue;
                }
            }
            if deadline <= Instant::now() {
                self.finish(id, "unconfirmed", "no_server_evidence_within_window");
            }
        }
    }
    pub(crate) fn accept(&self, key: usize, awaited: bool, name: Action) {
        self.accept_mode(key,awaited,name,false);
    }
    pub(crate) fn accept_fifo(&self, key: usize, name: Action) {
        self.accept_mode(key,false,name,true);
    }
    fn accept_mode(&self,key:usize,awaited:bool,name:Action,fifo:bool) {
        let context = CONTEXT.try_with(Clone::clone).ok().filter(|c|Arc::ptr_eq(&self.0,&c.tracker.0));
        let mut state=self.0.lock().unwrap();
        let mut fence=None;
        let mut action_id = None;
        let mut command = None;
        if let Some(context)=context {
            state.names.insert(key,name);
            if let Some(p)=state.pending.get_mut(&context.id) {
                p.accepted=true;p.deadline=Instant::now()+Duration::from_secs(30);
                context.accepted.store(true,Ordering::Release);
                fence=p.zone_epoch.map(|epoch|(epoch,context.id));
                command = context.packet_command;
                action_id = Some(context.id);
                if !awaited {state.queued.entry(key).or_default().push(context.id);}
            }
        }
        let claim = action_id.and_then(|id| {
            let pending = &state.pending[&id];
            pending.claim.clone().map(|slot| ClaimBinding {
                id,
                slot,
                allow_dead: pending.spans_fences || pending.kind == "attack_off",
            })
        });
        if fifo {
            state.fifo_fences.entry(key).or_default().push_back(FifoEntry { fence, command, claim });
        } else {
            if let Some(fence) = fence { state.fences.insert(key, fence); }
            if let Some(binding) = claim {
                state.slot_claims.insert(key, binding);
            }
            Self::replace_packet_command(&mut state, key, command);
        }
    }

    fn replace_packet_command(state: &mut State, key: usize, command: PacketCommand) {
        if let Some(id) = command {
            state.packet_commands.insert(key, id);
        } else {
            state.packet_commands.remove(&key);
        }
    }

    // These run under the corresponding payload lock so last-wins writes replace both together.
    pub(crate) fn set_packet_command(&self, key: usize, command: Option<&str>) {
        Self::replace_packet_command(&mut self.0.lock().unwrap(), key, command.map(Arc::from));
    }

    /// A last-wins safety write replaces the queued payload outright: its attribution becomes
    /// `command`, and whatever it replaced loses its zone fence and is finished as superseded, since
    /// it will never be sent. Without this, a safety off over a queued request from an earlier zone
    /// inherits that request's stale fence and is dropped at the drain.
    pub(crate) fn replace_with_safety(&self, key: usize, command: Option<&str>) {
        self.replace_with_reason(key, command, "superseded_by_safety_command");
    }

    pub(crate) fn replace_with_reason(&self, key: usize, command: Option<&str>, reason: &'static str) {
        let mut state = self.0.lock().unwrap();
        state.fences.remove(&key);
        let mut replaced = state.queued.remove(&key).unwrap_or_default();
        if let Some(binding) = state.slot_claims.remove(&key) {
            binding.slot.try_cancel(reason);
            if !replaced.contains(&binding.id) { replaced.push(binding.id); }
        }
        Self::replace_packet_command(&mut state, key, command.map(Arc::from));
        drop(state);
        for id in replaced {
            self.cancel_entry(id, reason);
        }
    }

    /// FIFO metadata has one entry per payload, including unscoped graphical messages.
    pub(crate) fn drain_fifo(&self, key: usize, len: usize) -> Vec<Result<PacketCommand, ()>> {
        let mut state=self.0.lock().unwrap();
        let mut fences=state.fifo_fences.remove(&key).unwrap_or_default();
        let mut stale=HashMap::new();
        let keep=(0..len).map(|_| {
            let Some(entry) = fences.pop_front() else { return Ok(None); };
            match entry.fence {
                Some((epoch, id)) if epoch != state.zone_epoch => {
                    stale.insert(id, "stale_zone_epoch_before_dispatch");
                    Err(())
                }
                _ => {
                    if let Some(binding) = entry.claim {
                        if let Err(reason) = binding.try_claim(&state) {
                            stale.insert(binding.id, reason);
                            return Err(());
                        }
                    }
                    Ok(entry.command)
                },
            }
        }).collect();
        if let Some(ids)=state.queued.remove(&key) {
            state.drained.entry(key).or_default().extend(ids.into_iter().filter(|id|!stale.contains_key(id)));
        }
        drop(state);
        for (id, reason) in stale {self.finish(id,"refused",reason);}
        keep
    }
    pub(crate) fn unclaimed_command(&self, key: usize) -> PacketCommand {
        let state = self.0.lock().unwrap();
        let binding = state.slot_claims.get(&key)?;
        if binding.slot.progress().0 == crate::ClaimState::Unclaimed {
            state.packet_commands.get(&key).cloned()
        } else {
            None
        }
    }

    pub(crate) fn has_claim(&self, key: usize) -> bool {
        self.0.lock().unwrap().slot_claims.contains_key(&key)
    }

    pub(crate) fn drain(&self, key: usize) -> Result<PacketCommand, &'static str> {
        let mut state = self.0.lock().unwrap();
        let command = state.packet_commands.remove(&key);
        if let Some(binding) = state.slot_claims.remove(&key) {
            if let Err(reason) = binding.try_claim(&state) {
                state.queued.remove(&key);
                drop(state);
                self.finish(binding.id, "refused", reason);
                return Err(reason);
            }
        }
        if let Some((expected, id)) = state.fences.remove(&key) {
            if expected != state.zone_epoch {
                state.queued.remove(&key);
                drop(state);
                self.finish(id, "refused", "stale_zone_epoch_before_dispatch");
                return Err("stale_zone_epoch_before_dispatch");
            }
        }
        if let Some(ids) = state.queued.remove(&key) { state.drained.entry(key).or_default().extend(ids); }
        Ok(command)
    }
    pub fn drain_scope(&self) -> DrainScope { DrainScope(self.clone()) }

    /// Ids drained from `command`'s slot this tick, removed so the drain scope cannot report them.
    fn take_drained(&self, command: Action) -> Vec<u64> {
        let mut state = self.0.lock().unwrap();
        let keys: Vec<_> = state.names.iter().filter(|&(_, &name)| name == command).map(|(&key, _)| key).collect();
        keys.into_iter().flat_map(|key| state.drained.remove(&key).unwrap_or_default()).collect()
    }
    /// Keep `command`'s drained requests open under `key` until the server answers (or the
    /// watchdog reports `no_server_evidence_within_window`). Without this the drain scope reports them `unconfirmed`
    /// the moment the packet is sent.
    pub fn hold_drained(&self, command: Action, key: u64) {
        let ids = self.take_drained(command);
        if !ids.is_empty() { self.0.lock().unwrap().held.entry((command, key)).or_default().extend(ids); }
    }
    /// Report the server's answer for requests held under `(command, key)`. No-op when none are held.
    pub fn settle_held(&self, command: Action, key: u64, result: &str, reason: &str) {
        let ids = self.0.lock().unwrap().held.remove(&(command, key)).unwrap_or_default();
        for id in ids { self.finish(id, result, reason); }
    }

}
pub struct DrainScope(ActionTracker);
impl Drop for DrainScope {
    fn drop(&mut self) {
        let drained = std::mem::take(&mut self.0.0.lock().unwrap().drained);
        for id in drained.into_values().flatten() { self.0.finish(id, "unconfirmed", "no_server_receipt_in_protocol"); }
    }
}
impl crate::CommandState {
    pub fn actions(&self) -> ActionTracker { self.actions.clone() }
    /// Report a local rejection for a command already drained this tick.
    /// `command` names the slot as an [`Action`], so it cannot drift from the `enqueue` that filled it.
    pub fn refuse_drained(&self, command: Action, reason: &str) {
        for id in self.actions.take_drained(command) { self.actions.finish(id, "refused", reason); }
    }
    pub(crate) fn enqueue<T>(&self, slot: &Mutex<Option<T>>, msg: T, awaited: bool, name: Action) -> bool {
        self.enqueue_after(slot, msg, awaited, name, || {})
    }

    pub(crate) fn enqueue_after<T>(
        &self,
        slot: &Mutex<Option<T>>,
        msg: T,
        awaited: bool,
        name: Action,
        before_publish: impl FnOnce(),
    ) -> bool {
        let mut value = slot.lock().unwrap();
        if value.is_some() { return false; }
        before_publish();
        *value = Some(msg);
        self.actions.accept(slot as *const _ as usize, awaited, name);
        true
    }
    pub(crate) fn dequeue<T>(&self, slot: &Mutex<Option<T>>) -> Option<T> {
        self.dequeue_with_command(slot).map(|(value, _)| value)
    }

    pub(crate) fn dequeue_with_command<T>(&self, slot: &Mutex<Option<T>>) -> Option<TracedRequest<T>> {
        self.dequeue_checked_with_command(slot).ok().flatten()
    }

    /// Return a rejected payload to awaited domains so they can answer the caller explicitly.
    pub(crate) fn dequeue_checked_with_command<T>(
        &self,
        slot: &Mutex<Option<T>>,
    ) -> Result<Option<TracedRequest<T>>, (T, &'static str)> {
        let mut value = slot.lock().unwrap();
        let Some(payload) = value.take() else { return Ok(None); };
        match self.actions.drain(slot as *const _ as usize) {
            Ok(command) => Ok(Some((payload, command))),
            Err(reason) => Err((payload, reason)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Action;
    use crate::CommandState;

    /// Duplicate labels would make `refuse_drained` refuse both slots, inventing a refusal for a
    /// command whose precondition was fine.
    #[test]
    fn every_action_label_is_unique() {
        let mut seen = std::collections::HashSet::new();
        for action in Action::ALL {
            assert!(seen.insert(action.label()), "duplicate action label: {}", action.label());
        }
        assert_eq!(seen.len(), Action::ALL.len());
    }

    #[tokio::test]
    async fn accepted_command_survives_refusal_and_new_enqueue_after_drain() {
        let command = CommandState::default();
        let tracker = command.actions();
        let a = tracker.begin("target");
        let b = tracker.begin("target");
        assert!(a.scope(async { command.request_target(1) }).await);
        assert!(!b.scope(async { command.request_target(2) }).await);
        assert!(tracker.is_accepted(a.id()));
        assert!(!tracker.is_accepted(b.id()));
        {
            let _scope = tracker.drain_scope();
            assert_eq!(command.take_target(), Some(1));
            assert!(b.scope(async { command.request_target(2) }).await);
        }
        let events = tracker.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, a.id());
        assert_eq!(events[0].result, "unconfirmed");
        assert!(a.accepted(), "HTTP must still know acceptance after net finishes");
        assert!(tracker.is_accepted(b.id()));
        {
            let _scope = tracker.drain_scope();
            assert_eq!(command.take_target(), Some(2));
        }
        assert_eq!(tracker.take_events()[0].id, b.id());
    }
    #[tokio::test]
    async fn context_is_scoped_to_its_tracker_and_ui_is_untracked() {
        let command = CommandState::default();
        let other = CommandState::default();
        let tracker = command.actions();
        let context = tracker.begin("target");
        context.scope(async { assert!(other.request_target(1)); }).await;
        assert!(!tracker.is_accepted(context.id()));
        command.request_target(3);
        { let _scope = tracker.drain_scope(); command.take_target(); }
        assert!(tracker.take_events().is_empty());
    }
    #[tokio::test]
    async fn awaited_results_exclude_drain_fallback_and_finish_once() {
        let command = CommandState::default();
        let tracker = command.actions();
        let context = tracker.begin("open");
        let (tx, _rx) = tokio::sync::oneshot::channel();
        assert!(context.scope(async { command.request_open_await(1, tx) }).await);
        { let _scope = tracker.drain_scope(); command.take_open_await(); }
        assert!(tracker.take_events().is_empty());
        tracker.finish(context.id(), "confirmed", "server_reply");
        tracker.finish(context.id(), "unconfirmed", "timeout");
        assert_eq!(tracker.take_events().len(), 1);
    }
    #[tokio::test]
    async fn chat_fifo_keeps_every_request_identity() {
        let command = CommandState::default();
        let tracker = command.actions();
        for i in 0..3 {
            let context = tracker.begin("chat");
            context.scope(async { command.request_chat_send(eqoxide_ipc::ChatSend { chan: 5, to: String::new(), text: i.to_string() }); }).await;
        }
        { let _scope = tracker.drain_scope(); assert_eq!(command.take_chat_send().len(), 3); }
        assert_eq!(tracker.take_events().len(), 3);
    }
    #[tokio::test(start_paused = true)]
    async fn watchdog_expires_accepted_commands_once() {
        let command = CommandState::default();
        let tracker = command.actions();
        let context = tracker.begin("target");
        context.scope(async { command.request_target(1); }).await;
        tokio::time::advance(std::time::Duration::from_secs(31)).await;
        tracker.expire();
        let events = tracker.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].reason, "no_server_evidence_within_window");
        assert!(context.accepted());
        { let _scope = tracker.drain_scope(); command.take_target(); }
        tracker.expire();
        assert!(tracker.take_events().is_empty());
    }
    #[tokio::test]
    async fn refusal_names_only_the_drained_command() {
        let command = CommandState::default();
        let tracker = command.actions();
        let context = tracker.begin("target");
        context.scope(async { command.request_target(1); }).await;
        {
            let _scope = tracker.drain_scope();
            command.take_target();
            command.refuse_drained(Action::CombatTarget, "target_missing");
        }
        let events = tracker.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].result, "refused");
        assert_eq!(events[0].reason, "target_missing");
    }

    #[tokio::test(start_paused = true)]
    async fn deadline_starts_at_admission_not_context_creation() {
        let command = CommandState::default();
        let tracker = command.actions();
        let context = tracker.begin("target");
        tokio::time::advance(std::time::Duration::from_secs(31)).await;
        tracker.expire();
        assert!(context.scope(async { command.request_target(1) }).await);
        assert!(context.accepted());
        tracker.expire();
        assert!(tracker.take_events().is_empty());
        tokio::time::advance(std::time::Duration::from_secs(31)).await;
        tracker.expire();
        assert_eq!(tracker.take_events()[0].id, context.id());
    }

    #[tokio::test]
    async fn held_request_is_settled_by_the_server_answer_not_the_drain() {
        let command = CommandState::default();
        let tracker = command.actions();
        let context = tracker.begin("door");
        context.scope(async { command.request_door_click(7); }).await;
        {
            let _scope = tracker.drain_scope();
            command.take_door_click();
            tracker.hold_drained(Action::InteractDoorClick, 7);
        }
        assert!(tracker.take_events().is_empty(), "leaving the drain scope must not report a held request");
        tracker.settle_held(Action::InteractDoorClick, 8, "confirmed", "wrong_key");
        assert!(tracker.take_events().is_empty(), "an answer for another key settles nothing");
        tracker.settle_held(Action::InteractDoorClick, 7, "confirmed", "door_moved");
        let events = tracker.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!((events[0].result.as_str(), events[0].reason.as_str()), ("confirmed", "door_moved"));
        tracker.settle_held(Action::InteractDoorClick, 7, "confirmed", "door_moved");
        assert!(tracker.take_events().is_empty(), "a request is settled once");
    }

    #[tokio::test(start_paused = true)]
    async fn held_request_with_no_answer_expires_as_unconfirmed() {
        let command = CommandState::default();
        let tracker = command.actions();
        let context = tracker.begin("door");
        context.scope(async { command.request_door_click(7); }).await;
        {
            let _scope = tracker.drain_scope();
            command.take_door_click();
            tracker.hold_drained(Action::InteractDoorClick, 7);
        }
        tokio::time::advance(std::time::Duration::from_secs(31)).await;
        tracker.expire();
        let events = tracker.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!((events[0].result.as_str(), events[0].reason.as_str()), ("unconfirmed", "no_server_evidence_within_window"));
        tracker.settle_held(Action::InteractDoorClick, 7, "confirmed", "door_moved");
        assert!(tracker.take_events().is_empty(), "a late answer cannot report a request already expired");
    }

    #[tokio::test]
    async fn holding_an_untracked_drain_holds_nothing() {
        let command = CommandState::default();
        let tracker = command.actions();
        command.request_door_click(7); // the human UI click: no HTTP request behind it
        {
            let _scope = tracker.drain_scope();
            command.take_door_click();
            tracker.hold_drained(Action::InteractDoorClick, 7);
        }
        tracker.settle_held(Action::InteractDoorClick, 7, "confirmed", "door_moved");
        assert!(tracker.take_events().is_empty());
    }

}

#[cfg(test)]
mod zone_fence_tests {
    #[tokio::test]
    async fn stale_target_inventory_chat_and_awaited_buy_do_not_leave_their_mailboxes() {
        let command=crate::CommandState::default();let tracker=command.actions();
        tracker.set_zone_epoch(1);
        let target=tracker.begin_for_zone("target",1);
        assert!(target.scope(async {command.request_target(7)}).await);
        let inventory=tracker.begin_for_zone("inventory",1);
        assert!(inventory.scope(async {command.request_inventory_move(23,24)}).await);
        let chat=tracker.begin_for_zone("tell",1);
        chat.scope(async {command.request_chat_send(eqoxide_ipc::ChatSend{chan:7,to:"Other".into(),text:"hello".into()})}).await;
        let buy=tracker.begin_for_zone("buy",1);let(tx,mut rx)=tokio::sync::oneshot::channel();
        assert!(buy.scope(async {command.request_buy_await(7,1,tx)}).await);
        tracker.set_zone_epoch(2);
        assert!(command.take_target().is_none());assert!(command.take_inventory_move().is_none());
        assert!(command.take_chat_send().is_empty());assert!(command.take_buy_await().is_none());
        assert!(matches!(rx.try_recv(),Ok(eqoxide_ipc::CommandResult::Refused(reason)) if reason=="stale_zone_epoch_before_dispatch"));
        let events=tracker.take_events();assert_eq!(events.len(),4);
        assert!(events.iter().all(|e| e.result=="refused" && e.reason=="stale_zone_epoch_before_dispatch"));
        let current=tracker.begin_for_zone("target",2);
        assert!(current.scope(async {command.request_target(7)}).await);
        assert_eq!(command.take_target(),Some(7));
    }
}

#[cfg(test)]
mod mixed_fifo_epoch_tests {
    #[tokio::test]
    async fn a_new_chat_cannot_authorize_a_departed_zones_message() {
        let command=crate::CommandState::default();let tracker=command.actions();
        for (epoch,text) in [(1,"stale"),(2,"current")] {
            let context=tracker.begin_for_zone("tell",epoch);
            context.scope(async {command.request_chat_send(eqoxide_ipc::ChatSend{chan:7,to:"Other".into(),text:text.into()})}).await;
        }
        tracker.set_zone_epoch(2);
        let messages=command.take_chat_send();assert_eq!(messages.len(),1);assert_eq!(messages[0].text,"current");
        let events=tracker.take_events();assert_eq!(events.len(),1);assert_eq!(events[0].result,"refused");
    }
}

#[cfg(test)]
mod claim_tests {
    use super::*;
    use crate::CommandState;
    use std::time::Instant as WallInstant;

    #[tokio::test]
    async fn watchdog_cancels_an_untaken_headless_request_as_dispatch_timeout() {
        let command = CommandState::default();
        let tracker = command.actions();
        let claim = Arc::new(ClaimSlot::new(0, WallInstant::now() - Duration::from_secs(3)));
        let context = tracker.begin_claim("target", "target", claim, false);
        context.scope(async { assert!(command.request_target(7)); }).await;
        tracker.expire();
        assert!(command.take_target().is_none());
        let events = tracker.take_events();
        assert_eq!(events.len(), 1);
        assert_eq!((events[0].result.as_str(), events[0].reason.as_str()), ("refused", "dispatch_timeout"));
    }
}
