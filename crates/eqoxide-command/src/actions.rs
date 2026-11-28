use std::{collections::{HashMap, HashSet, VecDeque}, future::Future, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}}, time::Duration};

use tokio::time::Instant;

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
}

#[derive(Clone, Default)]
pub struct ActionTracker(Arc<Mutex<State>>);
#[derive(Default)]
struct State {
    next: u64,
    zone_epoch: u64,
    fences: HashMap<usize, (u64, u64)>,
    fifo_fences: HashMap<usize, VecDeque<FifoEntry>>,
    packet_commands: HashMap<usize, Arc<str>>,
    pending: HashMap<u64, Pending>,
    queued: HashMap<usize, Vec<u64>>,
    names: HashMap<usize, Action>,
    drained: HashMap<usize, Vec<u64>>,
    held: HashMap<(Action, u64), Vec<u64>>,
    events: Vec<ActionRecord>,
}
type PacketCommand = Option<Arc<str>>;
pub(crate) type TracedRequest<T> = (T, PacketCommand);

struct FifoEntry {
    fence: Option<(u64, u64)>,
    command: PacketCommand,
}

struct Pending { kind: String, accepted: bool, deadline: Instant, zone_epoch: Option<u64> }
#[derive(Clone, Debug)]
pub struct ActionRecord { pub id: u64, pub kind: String, pub result: String, pub reason: String }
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
        state.pending.insert(id, Pending { kind: kind.into(), accepted: false, deadline: Instant::now() + Duration::from_secs(30), zone_epoch: None });
        ActionContext { tracker: self.clone(), id, accepted: Arc::new(AtomicBool::new(false)), packet_command: None }
    }
    /// Attach caller knowledge to the network mailbox, without changing legacy UI callers.
    pub fn begin_for_zone(&self, kind: &str, zone_epoch: u64) -> ActionContext {
        let context = self.begin(kind);
        self.0.lock().unwrap().pending.get_mut(&context.id).unwrap().zone_epoch = Some(zone_epoch);
        context
    }
    /// Called by the sole network owner before draining any gameplay commands.
    pub fn set_zone_epoch(&self, zone_epoch: u64) { self.0.lock().unwrap().zone_epoch = zone_epoch; }
    pub fn is_accepted(&self, id: u64) -> bool { self.0.lock().unwrap().pending.get(&id).is_some_and(|p| p.accepted) }
    pub fn discard(&self, id: u64) { self.0.lock().unwrap().pending.remove(&id); }
    pub fn finish(&self, id: u64, result: &str, reason: &str) {
        let mut state = self.0.lock().unwrap();
        if let Some(pending) = state.pending.remove(&id) {
            state.held.retain(|_, ids| { ids.retain(|&held| held != id); !ids.is_empty() });
            if pending.accepted { state.events.push(ActionRecord { id, kind: pending.kind, result: result.into(), reason: reason.into() }); }
        }
    }
    pub fn take_events(&self) -> Vec<ActionRecord> { std::mem::take(&mut self.0.lock().unwrap().events) }
    pub fn expire(&self) {
        let ids: Vec<_> = self.0.lock().unwrap().pending.iter().filter(|(_, p)| p.accepted && p.deadline <= Instant::now()).map(|(&id, _)| id).collect();
        for id in ids { self.finish(id, "unconfirmed", "no_server_evidence_within_window"); }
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
        let mut command = None;
        if let Some(context)=context {
            state.names.insert(key,name);
            if let Some(p)=state.pending.get_mut(&context.id) {
                p.accepted=true;p.deadline=Instant::now()+Duration::from_secs(30);
                context.accepted.store(true,Ordering::Release);
                fence=p.zone_epoch.map(|epoch|(epoch,context.id));
                command = context.packet_command;
                if !awaited {state.queued.entry(key).or_default().push(context.id);}
            }
        }
        if fifo {
            state.fifo_fences.entry(key).or_default().push_back(FifoEntry { fence, command });
        } else {
            if let Some(fence) = fence { state.fences.insert(key, fence); }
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
        let mut state = self.0.lock().unwrap();
        state.fences.remove(&key);
        let replaced = state.queued.remove(&key).unwrap_or_default();
        Self::replace_packet_command(&mut state, key, command.map(Arc::from));
        drop(state);
        for id in replaced {
            self.finish(id, "refused", "superseded_by_safety_command");
        }
    }

    pub(crate) fn take_packet_command(&self, key: usize) -> PacketCommand {
        self.0.lock().unwrap().packet_commands.remove(&key)
    }

    /// FIFO metadata has one entry per payload, including unscoped graphical messages.
    pub(crate) fn drain_fifo(&self, key: usize, len: usize) -> Vec<Result<PacketCommand, ()>> {
        let mut state=self.0.lock().unwrap();
        let mut fences=state.fifo_fences.remove(&key).unwrap_or_default();
        let mut stale=HashSet::new();
        let keep=(0..len).map(|_| {
            let Some(entry) = fences.pop_front() else { return Ok(None); };
            match entry.fence {
                Some((epoch, id)) if epoch != state.zone_epoch => {
                    stale.insert(id);
                    Err(())
                }
                _ => Ok(entry.command),
            }
        }).collect();
        if let Some(ids)=state.queued.remove(&key) {
            state.drained.entry(key).or_default().extend(ids.into_iter().filter(|id|!stale.contains(id)));
        }
        drop(state);
        for id in stale {self.finish(id,"refused","stale_zone_epoch_before_dispatch");}
        keep
    }
    pub(crate) fn drain(&self, key: usize) -> Result<PacketCommand, ()> {
        let mut state = self.0.lock().unwrap();
        let command = state.packet_commands.remove(&key);
        if let Some((expected, id)) = state.fences.remove(&key) {
            if expected != state.zone_epoch {
                state.queued.remove(&key);
                drop(state);
                self.finish(id, "refused", "stale_zone_epoch_before_dispatch");
                return Err(());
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
    ) -> Result<Option<TracedRequest<T>>, T> {
        let mut value = slot.lock().unwrap();
        let Some(payload) = value.take() else { return Ok(None); };
        match self.actions.drain(slot as *const _ as usize) {
            Ok(command) => Ok(Some((payload, command))),
            Err(()) => Err(payload),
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
