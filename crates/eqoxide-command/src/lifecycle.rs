//! Lifecycle command verbs (#459 stragglers).
//!
//! Domain: `/v1/lifecycle/*` (camp/exit + respawn). Slots live in `self.lifecycle`.
//!
//! Gameplay owns camp/respawn draining and the associated timers. Camp attribution is captured
//! under the same lock as the last-wins payload so a later toggle replaces both together.
//!
//! The HTTP handlers, HUD buttons, and `/camp` keyword share these request methods.

use super::{Action, CommandState};
use eqoxide_ipc::{CampCmd, CampReq};
use std::sync::Arc;

impl CommandState {
    /// Start or toggle a camp (POST /v1/lifecycle/exit uses `Start`; POST /v1/lifecycle/camp, the
    /// HUD Camp button, and the `/camp` chat keyword use `Toggle`). See `ipc::CampCmd`.
    pub fn request_camp(&self, cmd: CampCmd) {
        self.request_camp_with_command(cmd, None);
    }

    pub fn request_camp_with_command(&self, cmd: CampCmd, command: Option<&str>) {
        // LAST-WINS (#347): `camp` is a toggle whose LATEST value is the intended one, and
        // POST /v1/lifecycle/exit (`CampCmd::Start`) must be able to override an in-progress camp —
        // it is the only way to tear down a wedged session. Refusing here would strand it.
        let mut slot = self.lifecycle.camp.lock().unwrap();
        let key = Arc::as_ptr(&self.lifecycle.camp) as usize;
        if slot.is_some() {
            self.actions.replace_with_safety(key, None);
        }
        *slot = Some(cmd);
        self.actions.accept(key, true, Action::LifecycleCamp);
        if command.is_some() {
            self.actions.set_packet_command(key, command);
        }
    }

    /// A tagged local toggle can cancel a camp start before the network takes the mailbox.
    pub fn cancel_queued_camp(
        &self,
        toggle: &crate::ClaimSlot,
        epoch: u64,
        now: std::time::Instant,
    ) -> Result<Option<Arc<str>>, &'static str> {
        let mut slot = self.lifecycle.camp.lock().unwrap();
        if *slot != Some(CampCmd::StartInZone(epoch)) {
            return Ok(None);
        }
        let key = Arc::as_ptr(&self.lifecycle.camp) as usize;
        let Some(original) = self.actions.unclaimed_command(key) else { return Ok(None); };
        toggle.try_claim(epoch, now)?;
        self.actions.replace_with_reason(key, None, "cancelled");
        *slot = None;
        toggle.finish();
        Ok(Some(original))
    }

    pub fn drain_camp_with_command(
        &self,
        camp: &CampReq,
        apply: impl FnOnce(CampCmd, Option<Arc<str>>),
    ) {
        let request = self.dequeue_with_command(camp);
        if let Some((cmd, command)) = request {
            apply(cmd, command);
        }
    }

    /// Release a held-dead character back to its bind point (POST /v1/lifecycle/respawn, the HUD
    /// Respawn button). A plain flag, not `Option` — `gameplay::run_gameplay_phase` clears it itself
    /// once the retry-driven respawn completes (see module docs).
    pub fn request_respawn(&self) {
        *self.lifecycle.respawn.lock().unwrap() = true;
    }
}

#[cfg(test)]
mod tests {
    use super::CommandState;
    use eqoxide_ipc::CampCmd;

    #[test]
    fn request_camp_sets_the_slot() {
        let cs = CommandState::default();
        assert!(cs.lifecycle.camp.lock().unwrap().is_none());
        cs.request_camp(CampCmd::Toggle);
        assert_eq!(*cs.lifecycle.camp.lock().unwrap(), Some(CampCmd::Toggle));
        cs.request_camp(CampCmd::Start);
        assert_eq!(*cs.lifecycle.camp.lock().unwrap(), Some(CampCmd::Start));
    }

    #[test]
    fn request_respawn_sets_the_flag() {
        let cs = CommandState::default();
        assert!(!*cs.lifecycle.respawn.lock().unwrap());
        cs.request_respawn();
        assert!(*cs.lifecycle.respawn.lock().unwrap());
    }
}
