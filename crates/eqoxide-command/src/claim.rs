use std::{sync::{Mutex, atomic::{AtomicBool, AtomicU8, Ordering}}, time::{Duration, Instant}};

pub const DISPATCH_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaimState {
    Unclaimed,
    Claimed,
    Sending,
    Done,
    Cancelled(&'static str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum InventorySend {
    None,
    InProgress,
    Accepted,
}

#[derive(Debug)]
struct Progress {
    state: ClaimState,
    packets: Vec<u64>,
    follow_ups_stopped: bool,
}

/// Shared between the receipt journal and the one mailbox that can execute the command.
#[derive(Debug)]
pub struct ClaimSlot {
    epoch: u64,
    deadline: Instant,
    progress: Mutex<Progress>,
    inventory_send: AtomicU8,
    loot_active: AtomicBool,
}

impl ClaimSlot {
    pub fn new(epoch: u64, accepted: Instant) -> Self {
        Self {
            epoch,
            deadline: accepted + DISPATCH_TIMEOUT,
            progress: Mutex::new(Progress {
                state: ClaimState::Unclaimed,
                packets: Vec::new(),
                follow_ups_stopped: false,
            }),
            inventory_send: AtomicU8::new(InventorySend::None as u8),
            loot_active: AtomicBool::new(false),
        }
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn try_claim(&self, epoch: u64, now: Instant) -> Result<(), &'static str> {
        let mut progress = self.progress.lock().unwrap();
        let rejection = match progress.state {
            ClaimState::Cancelled(reason) => return Err(reason),
            ClaimState::Unclaimed if epoch != self.epoch => "stale_zone_epoch_before_dispatch",
            ClaimState::Unclaimed if now >= self.deadline => "dispatch_timeout",
            ClaimState::Unclaimed => {
                progress.state = ClaimState::Claimed;
                return Ok(());
            }
            _ => return Err("cancelled"),
        };
        progress.state = ClaimState::Cancelled(rejection);
        Err(rejection)
    }

    /// A fence can stop deferred work but cannot take back a network claim.
    pub fn try_cancel(&self, reason: &'static str) -> (ClaimState, Vec<u64>) {
        let mut progress = self.progress.lock().unwrap();
        if progress.state == ClaimState::Unclaimed {
            progress.state = ClaimState::Cancelled(reason);
        }
        progress.follow_ups_stopped = true;
        (progress.state, progress.packets.clone())
    }

    /// Deadline and lifecycle admission only stop an execution that has yet to claim.
    pub fn cancel_unclaimed(&self, reason: &'static str) -> Option<ClaimState> {
        let mut progress = self.progress.lock().unwrap();
        if progress.state != ClaimState::Unclaimed {
            return None;
        }
        progress.state = ClaimState::Cancelled(reason);
        Some(progress.state)
    }

    pub fn progress(&self) -> (ClaimState, Vec<u64>) {
        let progress = self.progress.lock().unwrap();
        (progress.state, progress.packets.clone())
    }

    pub fn permits_follow_up(&self) -> bool {
        let progress = self.progress.lock().unwrap();
        !progress.follow_ups_stopped || progress.state == ClaimState::Claimed
    }

    pub fn follow_ups_stopped(&self) -> bool {
        self.progress.lock().unwrap().follow_ups_stopped
    }

    /// Serialize the first inventory send with a fence. A won send must run through reliable
    /// transport acceptance, without holding a claim lock across socket I/O.
    pub fn begin_inventory_send(&self) -> bool {
        let progress = self.progress.lock().unwrap();
        if progress.follow_ups_stopped || !matches!(progress.state, ClaimState::Claimed | ClaimState::Sending) {
            return false;
        }
        if self.inventory_send() == InventorySend::None {
            self.inventory_send.store(InventorySend::InProgress as u8, Ordering::Release);
        }
        true
    }

    pub fn accept_inventory_send(&self) {
        self.inventory_send.store(InventorySend::Accepted as u8, Ordering::Release);
    }

    pub fn inventory_send(&self) -> InventorySend {
        match self.inventory_send.load(Ordering::Acquire) {
            0 => InventorySend::None,
            1 => InventorySend::InProgress,
            _ => InventorySend::Accepted,
        }
    }

    pub fn loot_active(&self) -> bool {
        self.loot_active.load(Ordering::Acquire)
    }

    pub(crate) fn set_loot_active(&self, active: bool) {
        self.loot_active.store(active, Ordering::Release);
    }

    /// Called after the transport accepted an owned packet.
    pub fn packet(&self, n: u64) {
        let mut progress = self.progress.lock().unwrap();
        if matches!(progress.state, ClaimState::Claimed | ClaimState::Sending) {
            progress.state = ClaimState::Sending;
            progress.packets.push(n);
        }
    }

    pub fn finish(&self) {
        let mut progress = self.progress.lock().unwrap();
        if matches!(progress.state, ClaimState::Claimed | ClaimState::Sending) {
            progress.state = ClaimState::Done;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn claims_send_and_finish_only_once() {
        let now = Instant::now();
        let slot = ClaimSlot::new(5, now);
        assert_eq!(slot.progress(), (ClaimState::Unclaimed, vec![]));
        slot.try_claim(5, now).unwrap();
        assert_eq!(slot.progress().0, ClaimState::Claimed);
        assert!(slot.try_claim(5, now).is_err());
        slot.packet(7);
        assert_eq!(slot.progress(), (ClaimState::Sending, vec![7]));
        slot.packet(8);
        slot.finish();
        slot.packet(9);
        assert_eq!(slot.progress(), (ClaimState::Done, vec![7, 8]));
    }

    #[test]
    fn expired_wrong_zone_and_cancelled_claims_are_final() {
        let now = Instant::now();
        for (epoch, at, cancel, reason) in [
            (5, now + DISPATCH_TIMEOUT, None, "dispatch_timeout"),
            (6, now, None, "stale_zone_epoch_before_dispatch"),
            (5, now, Some("dead"), "dead"),
        ] {
            let slot = ClaimSlot::new(5, now);
            if let Some(reason) = cancel {
                slot.try_cancel(reason);
            }
            assert_eq!(slot.try_claim(epoch, at), Err(reason));
            slot.packet(1);
            assert_eq!(slot.progress(), (ClaimState::Cancelled(reason), vec![]));
            assert_eq!(slot.try_claim(5, now), Err(reason));
        }
    }

    #[test]
    fn cancels_and_claims_have_one_winner() {
        for reason in ["not_ready", "dead", "superseded_by_safety_command", "dispatch_timeout"] {
            let now = Instant::now();
            let slot = Arc::new(ClaimSlot::new(5, now));
            let barrier = Arc::new(Barrier::new(2));
            std::thread::scope(|scope| {
                let network = scope.spawn(|| {
                    barrier.wait();
                    slot.try_claim(5, now)
                });
                barrier.wait();
                let (state, _) = slot.try_cancel(reason);
                match network.join().unwrap() {
                    Ok(()) => assert_eq!(state, ClaimState::Claimed),
                    Err(code) => {
                        assert_eq!(code, reason);
                        assert_eq!(state, ClaimState::Cancelled(reason));
                    }
                }
            });
        }
    }
}
