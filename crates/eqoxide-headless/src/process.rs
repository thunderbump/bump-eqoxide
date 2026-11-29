//! Launcher-facing process records and A6 exit precedence.
use eqoxide_net::{
    gameplay::{GameplayEnd, HeadlessLifecycle, LogoutInitiator, LogoutStart, SessionLoss},
    login::LoginEnd,
};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, Write},
    panic::{self, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    // A6 run-loop precedence, highest first. The startup-only statuses cannot compete.
    NetworkPanic,
    InternalError,
    LoginFailed,
    NeverReady,
    SignalForced,
    LogoutIncomplete,
    Camped,
    SignalLogout,
    SessionLost,
    ProfileError,
    UsageError,
    BindFailed,
}

impl Status {
    pub fn code(self) -> i32 {
        match self {
            Self::Camped | Self::SignalLogout => 0,
            Self::InternalError | Self::NetworkPanic => 1,
            Self::ProfileError | Self::UsageError => 2,
            Self::BindFailed => 3,
            Self::LoginFailed => 4,
            Self::SessionLost => 5,
            Self::LogoutIncomplete | Self::SignalForced => 6,
            Self::NeverReady => 7,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Exit {
    pub status: Status,
    reason: Option<&'static str>,
    command_id: Option<String>,
    observed: Option<&'static str>,
    clock_ms: u64,
}

impl Exit {
    pub fn new(status: Status, reason: Option<&'static str>) -> Self {
        Self { status, reason, command_id: None, observed: None, clock_ms: 0 }
    }

    pub(crate) fn observed(mut self, observed: &'static str) -> Self {
        self.observed = Some(observed);
        self
    }

    fn print(&self) {
        stdout_line(format_args!("EQOXIDE_EXIT {}", serde_json::to_string(self).unwrap()));
    }

    pub(crate) fn consider(exit: &mut Option<Self>, candidate: Self) {
        if exit.as_ref().is_none_or(|current| (candidate.status as u8) < (current.status as u8)) {
            *exit = Some(candidate);
        }
    }

    pub(crate) fn logout_incomplete(start: &LogoutStart) -> Self {
        let reason = match start.initiator {
            LogoutInitiator::Camp => "camp",
            LogoutInitiator::Signal => "signal",
        };
        Self::new(Status::LogoutIncomplete, Some(reason))
    }

    pub(crate) fn from_network(end: LoginEnd, ready_once: bool, logout: Option<&LogoutStart>) -> Self {
        use GameplayEnd::*;
        match end {
            LoginEnd::Failed { zone_entry, .. } => {
                Self::new(Status::LoginFailed, zone_entry.then_some("zone_entry"))
            }
            LoginEnd::Gameplay(Panicked { logout_sent }) => {
                let mut exit = Self::new(Status::NetworkPanic, None);
                if logout_sent {
                    exit = exit.observed("logout_sent");
                }
                exit
            }
            LoginEnd::Gameplay(SessionLost(SessionLoss::ZoneEntry)) if !ready_once => {
                Self::new(Status::LoginFailed, Some("zone_entry"))
            }
            LoginEnd::Gameplay(SessionLost(loss)) => {
                Self::new(Status::SessionLost, Some(loss.reason()))
            }
            LoginEnd::Gameplay(Logout { loss }) => match logout {
                Some(start) => Self::completed_logout(start, loss),
                None => Self::new(Status::InternalError, None),
            },
        }
    }

    fn completed_logout(start: &LogoutStart, loss: Option<SessionLoss>) -> Self {
        let (status, sent) = match start.initiator {
            LogoutInitiator::Camp => (Status::Camped, "camp_timer_completed_logout_sent"),
            LogoutInitiator::Signal => (Status::SignalLogout, "logout_sent"),
        };
        let mut exit = Self::new(status, None).observed(loss.map_or(sent, SessionLoss::reason));
        exit.command_id = start.command_id.as_deref().map(str::to_owned);
        exit
    }
}

pub(crate) const LOGOUT_DEADLINE: Duration = Duration::from_secs(8);

/// Owns the launcher clock and output across the host, network owner, and watchdog.
#[derive(Clone, Default)]
pub struct Process(Arc<Mutex<ProcessState>>);

#[derive(Default)]
struct ProcessState {
    bound: Option<Bound>,
    network_exit: Option<Exit>,
    network_event: Option<String>,
    host_exit: Option<Exit>,
    signal_seen: bool,
    #[cfg(test)]
    panic_in_watch: bool,
}

struct Bound {
    started: Instant,
    ready_timeout: Duration,
    api_port: u16,
    lifecycle: Arc<HeadlessLifecycle>,
}

impl Process {
    fn state(&self) -> MutexGuard<'_, ProcessState> {
        self.0.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Wait for the independent runtime to register signals before loading the profile.
    pub fn start_watchdog(&self) -> io::Result<()> {
        let (registered, registration) = mpsc::sync_channel(0);
        let process = self.clone();
        std::thread::Builder::new().name("headless-watchdog".into()).spawn(move || {
            let setup = tokio::runtime::Builder::new_current_thread().enable_all().build()
                .and_then(|runtime| {
                    let signals = runtime.block_on(async { Signals::new() })?;
                    Ok((runtime, signals))
                });
            match setup {
                Ok((runtime, signals)) => {
                    if registered.send(Ok(())).is_ok()
                        && panic::catch_unwind(AssertUnwindSafe(|| runtime.block_on(process.watch(signals)))).is_err()
                    {
                        process.finish(Exit::new(Status::InternalError, None));
                    }
                }
                Err(error) => { let _ = registered.send(Err(error)); }
            }
        })?;
        registration.recv().map_err(io::Error::other)?
    }

    async fn watch(&self, mut signals: Signals) {
        // Camp initiation is published by the network owner. Check its deadline without
        // depending on the host loop, which can still stall. Zone geometry no longer loads on it
        // (central-6ly1.11 F10), but this stays the backstop for any other stall.
        let mut interval = tokio::time::interval(Duration::from_millis(10));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let signal = tokio::select! {
                biased;
                _ = signals.recv() => true,
                _ = interval.tick() => false,
            };
            let mut state = self.state();
            #[cfg(test)]
            assert!(!state.panic_in_watch, "test watchdog panic");
            if let Some(exit) = state.watchdog_exit(Instant::now(), signal) {
                state.finish(exit);
            }
        }
    }

    pub(crate) fn bound(
        &self,
        started: Instant,
        ready_timeout: Duration,
        api_port: u16,
        lifecycle: Arc<HeadlessLifecycle>,
    ) {
        let mut state = self.state();
        state.bound = Some(Bound { started, ready_timeout, api_port, lifecycle });
        stdout_line(format_args!("API_PORT={api_port}"));
    }

    pub(crate) fn announce_ready(&self, session: &str, epoch: u64) {
        let state = self.state();
        let Some(bound) = &state.bound else { return };
        if state.network_exit.is_some() || state.deadline(Instant::now()).is_some() {
            return;
        }
        Readiness::new(bound.api_port, session, &bound.lifecycle.ready_once)
            .publish(true, epoch, &mut io::stdout().lock());
    }

    pub(crate) fn network_ended(&self, result: Result<LoginEnd, Exit>) {
        let mut state = self.state();
        if state.network_exit.is_some() {
            return;
        }
        state.network_exit = Some(match result {
            Ok(end) => {
                state.network_event = Some(end.event_reason().to_owned());
                let logout = state.bound.as_ref().and_then(|bound| bound.lifecycle.logout());
                Exit::from_network(end, state.is_ready(), logout.as_ref())
            }
            Err(exit) => exit,
        });
    }

    /// Re-read after a frame, since an exit can be queued while the host is blocked.
    pub(crate) fn poll_exit(&self, now: Instant, exit: &mut Option<Exit>) -> Option<String> {
        let state = self.state();
        state.consider_recorded(exit);
        if let Some(deadline) = state.deadline(now) {
            Exit::consider(exit, deadline);
        }
        state.network_event.clone()
    }

    /// Record a host-decided timeout, unless the session is already ending another way: a
    /// recorded network outcome, an emergency logout, or a logout (signal or camp) that has begun.
    /// Returns whether the timeout was recorded.
    ///
    /// The network outcome is checked under the process lock, which `network_ended` takes. The
    /// logout is checked and refused under the lifecycle's logout lock, which every
    /// `begin_logout` takes (`HeadlessLifecycle::refuse_logouts`). So a logout begins either
    /// first, and the timeout does not record, or not at all: once the timeout has recorded, a
    /// later signal or camp starts no logout, and a signal prints this exit at once.
    pub(crate) fn host_timeout(&self, exit: &Exit, lifecycle: &HeadlessLifecycle) -> bool {
        let mut state = self.state();
        if state.network_exit.is_some() || lifecycle.panic_started().is_some() || !lifecycle.refuse_logouts() {
            return false;
        }
        Exit::consider(&mut state.host_exit, exit.clone());
        true
    }

    pub(crate) fn host_ending(&self, exit: &Exit) {
        Exit::consider(&mut self.state().host_exit, exit.clone());
    }

    pub fn finish(&self, exit: Exit) -> ! {
        self.state().finish(exit)
    }
}

impl ProcessState {
    fn is_ready(&self) -> bool {
        self.bound.as_ref().is_some_and(|bound| bound.lifecycle.ready_once.load(Ordering::Acquire))
    }

    fn deadline(&self, now: Instant) -> Option<Exit> {
        if self.network_exit.is_some() {
            return None;
        }
        let bound = self.bound.as_ref()?;
        if let Some(panicked_at) = bound.lifecycle.panic_started() {
            return (now.saturating_duration_since(panicked_at) >= LOGOUT_DEADLINE)
                .then(|| Exit::new(Status::NetworkPanic, None));
        }
        self.ordinary_deadline(now)
    }

    fn ordinary_deadline(&self, now: Instant) -> Option<Exit> {
        let bound = self.bound.as_ref()?;
        if !self.is_ready() && now.saturating_duration_since(bound.started) >= bound.ready_timeout {
            return Some(Exit::new(Status::NeverReady, None));
        }
        let logout = bound.lifecycle.logout()?;
        (now.saturating_duration_since(logout.at) >= LOGOUT_DEADLINE)
            .then(|| Exit::logout_incomplete(&logout))
    }

    fn consider_recorded(&self, exit: &mut Option<Exit>) {
        for recorded in [&self.host_exit, &self.network_exit].into_iter().flatten() {
            Exit::consider(exit, recorded.clone());
        }
    }

    fn watchdog_exit(&mut self, now: Instant, signal: bool) -> Option<Exit> {
        let mut exit = match &self.network_exit {
            // The host can still be blocked after the network finishes. At the watchdog
            // limit, report the outcome already recorded instead of synthesizing a timeout.
            Some(recorded) => self.ordinary_deadline(now).map(|_| recorded.clone()),
            None => self.deadline(now),
        };
        if signal {
            if !self.is_ready() {
                Exit::consider(&mut exit, Exit::new(Status::SignalLogout, None).observed("before_ready"));
            } else if self.signal_seen {
                Exit::consider(&mut exit, Exit::new(Status::SignalForced, None));
            } else if let Some(bound) = &self.bound {
                if !bound.lifecycle.signal_logout(now) {
                    // The host has already ended the session (a map-load timeout): no logout
                    // starts, and its recorded exit prints now.
                    if let Some(host) = &self.host_exit {
                        Exit::consider(&mut exit, host.clone());
                    }
                }
            }
            self.signal_seen = true;
        }
        // A recorded outcome can still compete with a signal under A6 precedence.
        exit.as_ref()?;
        self.consider_recorded(&mut exit);
        exit
    }

    fn finish(&self, candidate: Exit) -> ! {
        let mut exit = Some(candidate);
        self.consider_recorded(&mut exit);
        let mut exit = exit.unwrap();
        if let Some(bound) = &self.bound {
            exit.clock_ms = bound.started.elapsed().as_millis() as u64;
        }
        // The caller holds the shared output lock until process exit. This is the print-once
        // guard for both normal cleanup and the watchdog, and keeps EXIT last on stdout.
        exit.print();
        std::process::exit(exit.status.code());
    }
}

struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

impl Signals {
    fn new() -> io::Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn recv(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
            _ = self.hangup.recv() => {}
        }
    }
}

fn stdout_line(line: std::fmt::Arguments<'_>) {
    write_line(&mut std::io::stdout().lock(), line);
}

fn write_line(writer: &mut impl Write, line: std::fmt::Arguments<'_>) {
    let _ = writeln!(writer, "{line}");
    let _ = writer.flush();
}

pub(crate) struct Readiness<'a> {
    api_port: u16,
    session: &'a str,
    announced: &'a AtomicBool,
}

impl<'a> Readiness<'a> {
    pub(crate) fn new(api_port: u16, session: &'a str, announced: &'a AtomicBool) -> Self {
        Self { api_port, session, announced }
    }

    pub(crate) fn publish(&self, ready: bool, zone_epoch: u64, writer: &mut impl Write) {
        if !ready || self.announced.swap(true, Ordering::AcqRel) {
            return;
        }
        let record = serde_json::json!({"api_port": self.api_port, "session": self.session, "zone_epoch": zone_epoch});
        write_line(writer, format_args!("EQOXIDE_READY {record}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eqoxide_ipc::SessionDropCause;

    fn test_bound(process: &Process, started: Instant, ready: bool) -> Arc<HeadlessLifecycle> {
        let (zone_failures, _) = tokio::sync::mpsc::unbounded_channel();
        let lifecycle = Arc::new(HeadlessLifecycle::new(zone_failures));
        lifecycle.ready_once.store(ready, Ordering::Release);
        process.state().bound = Some(Bound {
            started, ready_timeout: Duration::from_millis(250), api_port: 1,
            lifecycle: lifecycle.clone(),
        });
        lifecycle
    }

    #[test]
    fn post_frame_poll_gives_a_queued_zone_entry_failure_precedence_over_timeout() {
        let process = Process::default();
        let started = Instant::now();
        test_bound(&process, started, false);
        let mut exit = None;
        assert!(process.poll_exit(started, &mut exit).is_none());
        assert!(exit.is_none());

        process.network_ended(Ok(LoginEnd::Failed { zone_entry: true, detail: "fixture".into() }));
        assert_eq!(
            process.poll_exit(started + Duration::from_millis(350), &mut exit).as_deref(),
            Some("fixture"),
        );
        assert_eq!(exit.unwrap(), Exit::new(Status::LoginFailed, Some("zone_entry")));
    }

    #[test]
    fn recorded_network_outcomes_disarm_both_deadlines() {
        for (ready, end, expected) in [
            (true, LoginEnd::Gameplay(GameplayEnd::Logout { loss: None }), Status::SignalLogout),
            (false, LoginEnd::Gameplay(GameplayEnd::SessionLost(SessionLoss::GmKick)), Status::SessionLost),
        ] {
            let process = Process::default();
            let started = Instant::now();
            let lifecycle = test_bound(&process, started, ready);
            if ready {
                lifecycle.signal_logout(started);
            }
            process.network_ended(Ok(end));

            let late = started + LOGOUT_DEADLINE;
            assert!(process.state().deadline(late).is_none());
            assert_eq!(process.state().watchdog_exit(late, false).unwrap().status, expected);
            let mut host_exit = None;
            process.poll_exit(late, &mut host_exit);
            assert_eq!(host_exit.unwrap().status, expected);
        }
    }

    #[test]
    fn watchdog_gives_emergency_logout_its_own_eight_second_bound() {
        for ready in [false, true] {
            let process = Process::default();
            let started = Instant::now();
            let lifecycle = test_bound(&process, started, ready);
            let ordinary_deadline = if ready {
                lifecycle.signal_logout(started);
                started + LOGOUT_DEADLINE
            } else {
                started + Duration::from_millis(250)
            };
            let panicked_at = ordinary_deadline - Duration::from_millis(10);
            lifecycle.begin_panic_cleanup(panicked_at);

            assert!(process.state().watchdog_exit(ordinary_deadline, false).is_none());
            assert!(process.state().watchdog_exit(panicked_at + LOGOUT_DEADLINE - Duration::from_millis(1), false).is_none());
            assert_eq!(
                process.state().watchdog_exit(panicked_at + LOGOUT_DEADLINE, false).unwrap().status,
                Status::NetworkPanic,
            );
        }

        // A running, Ready host can be blocked with neither a camp nor a signal pending.
        let process = Process::default();
        let started = Instant::now();
        let lifecycle = test_bound(&process, started, true);
        lifecycle.begin_panic_cleanup(started);
        assert!(process.state().watchdog_exit(started, false).is_none());
        assert_eq!(
            process.state().watchdog_exit(started + LOGOUT_DEADLINE, false).unwrap().status,
            Status::NetworkPanic,
        );
    }

    #[test]
    fn a_panicked_watchdog_exits_through_the_shared_guard() {
        const CHILD: &str = "EQOXIDE_TEST_WATCHDOG_PANIC";
        if std::env::var_os(CHILD).is_some() {
            let process = Process::default();
            process.state().panic_in_watch = true;
            process.start_watchdog().unwrap();
            std::thread::sleep(Duration::from_secs(1));
            panic!("watchdog panic did not exit the process");
        }

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "process::tests::a_panicked_watchdog_exits_through_the_shared_guard", "--nocapture", "--quiet"])
            .env(CHILD, "1")
            .output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        let mut lines = stdout.lines().filter_map(|line| line.strip_prefix("EQOXIDE_EXIT "));
        let record: serde_json::Value = serde_json::from_str(lines.next().expect("EXIT record")).unwrap();
        assert_eq!(record["status"], "internal_error");
        assert!(lines.next().is_none());
    }

    #[test]
    fn watchdog_checks_the_deadline_from_the_first_signal() {
        let process = Process::default();
        let started = Instant::now();
        let lifecycle = test_bound(&process, started, true);
        let mut state = process.state();

        assert!(state.watchdog_exit(started, true).is_none());
        assert_eq!(lifecycle.logout().unwrap().at, started);
        assert!(state.watchdog_exit(started + LOGOUT_DEADLINE - Duration::from_millis(1), false).is_none());
        assert_eq!(
            state.watchdog_exit(started + LOGOUT_DEADLINE, false).unwrap(),
            Exit::new(Status::LogoutIncomplete, Some("signal")),
        );
    }

    #[test]
    fn watchdog_forces_the_second_signal_unless_network_panic_is_decided() {
        for decided in [false, true] {
            let process = Process::default();
            let now = Instant::now();
            let lifecycle = test_bound(&process, now, true);
            assert!(process.state().watchdog_exit(now, true).is_none());
            lifecycle.begin_panic_cleanup(now);
            if decided {
                process.network_ended(Ok(LoginEnd::Gameplay(GameplayEnd::Panicked { logout_sent: true })));
            }

            let exit = process.state().watchdog_exit(now, true).unwrap();
            assert_eq!(exit.status, if decided { Status::NetworkPanic } else { Status::SignalForced });
        }
    }

    fn map_timeout(status: Status) -> Exit {
        Exit::new(status, Some("map_load_timeout"))
    }

    /// `host_timeout` does not record while a network outcome is recorded or an emergency logout
    /// runs, and records otherwise (review round 2, item 5).
    #[test]
    fn host_timeout_yields_to_a_recorded_network_outcome_or_emergency_logout() {
        let process = Process::default();
        let lifecycle = test_bound(&process, Instant::now(), true);
        process.network_ended(Ok(LoginEnd::Gameplay(GameplayEnd::SessionLost(SessionLoss::GmKick))));
        assert!(!process.host_timeout(&map_timeout(Status::SessionLost), &lifecycle));
        assert!(process.state().host_exit.is_none());

        let process = Process::default();
        let lifecycle = test_bound(&process, Instant::now(), true);
        lifecycle.begin_panic_cleanup(Instant::now());
        assert!(!process.host_timeout(&map_timeout(Status::SessionLost), &lifecycle));
        assert!(process.state().host_exit.is_none());

        let process = Process::default();
        let lifecycle = test_bound(&process, Instant::now(), true);
        assert!(process.host_timeout(&map_timeout(Status::SessionLost), &lifecycle));
        assert_eq!(process.state().host_exit, Some(map_timeout(Status::SessionLost)));
    }

    /// A logout that began first (a signal through the watchdog, or a camp through the network
    /// owner's `begin_logout`) keeps the timeout from recording.
    #[test]
    fn a_begun_logout_keeps_the_host_timeout_from_recording() {
        for camp in [false, true] {
            let process = Process::default();
            let now = Instant::now();
            let lifecycle = test_bound(&process, now, true);
            if camp {
                assert!(lifecycle.camp_logout_for_test(now, Some("camp-1".into())));
            } else {
                assert!(process.state().watchdog_exit(now, true).is_none());
            }
            assert!(lifecycle.logout().is_some());
            assert!(!process.host_timeout(&map_timeout(Status::SessionLost), &lifecycle), "camp={camp}");
            assert!(process.state().host_exit.is_none());
        }
    }

    /// Once the timeout has recorded, no logout begins: a camp's `begin_logout` is refused, and a
    /// signal starts no logout and makes the watchdog report the recorded timeout at once.
    #[test]
    fn a_recorded_host_timeout_refuses_later_logouts() {
        for camp in [false, true] {
            let process = Process::default();
            let now = Instant::now();
            let lifecycle = test_bound(&process, now, true);
            assert!(process.host_timeout(&map_timeout(Status::SessionLost), &lifecycle));
            if camp {
                assert!(!lifecycle.camp_logout_for_test(now, Some("camp-1".into())));
            } else {
                assert_eq!(process.state().watchdog_exit(now, true), Some(map_timeout(Status::SessionLost)));
            }
            assert!(lifecycle.logout().is_none(), "camp={camp}: a logout began after the timeout");
        }
    }

    #[test]
    fn exit_codes_and_names_match_a6() {
        use Status::*;
        for (status, name, code) in [
            (Camped, "camped", 0),
            (SignalLogout, "signal_logout", 0),
            (InternalError, "internal_error", 1),
            (NetworkPanic, "network_panic", 1),
            (ProfileError, "profile_error", 2),
            (UsageError, "usage_error", 2),
            (BindFailed, "bind_failed", 3),
            (LoginFailed, "login_failed", 4),
            (SessionLost, "session_lost", 5),
            (LogoutIncomplete, "logout_incomplete", 6),
            (SignalForced, "signal_forced", 6),
            (NeverReady, "never_ready", 7),
        ] {
            assert_eq!(status.code(), code);
            assert_eq!(serde_json::to_value(status).unwrap(), name);
        }
    }

    #[test]
    fn simultaneous_exits_use_a6_precedence_in_either_order() {
        use Status::*;
        let statuses = [
            NetworkPanic, InternalError, LoginFailed, NeverReady, SignalForced,
            LogoutIncomplete, Camped, SignalLogout, SessionLost,
        ];
        for (i, &higher) in statuses.iter().enumerate() {
            for &lower in &statuses[i + 1..] {
                for (first, second) in [(higher, lower), (lower, higher)] {
                    let mut exit = Some(Exit::new(first, None));
                    Exit::consider(&mut exit, Exit::new(second, None));
                    assert_eq!(exit.unwrap().status, higher);
                }
            }
        }
    }

    #[test]
    fn typed_network_causes_distinguish_zone_failures_and_session_loss() {
        for (cause, reason) in [
            (SessionLoss::GmKick, "gm_kick"),
            (SessionLoss::Transport(SessionDropCause::ServerDisconnect), "server_disconnect"),
            (SessionLoss::Transport(SessionDropCause::OutOfSession), "out_of_session"),
            (SessionLoss::Transport(SessionDropCause::SocketClosed), "socket_closed"),
            (SessionLoss::LinkSilence, "link_silence"),
            (SessionLoss::ZoneEntry, "zone_entry"),
        ] {
            let loss = || LoginEnd::Gameplay(GameplayEnd::SessionLost(cause));
            let exit = Exit::from_network(loss(), true, None);
            assert_eq!(exit, Exit::new(Status::SessionLost, Some(reason)));
            let exit = Exit::from_network(loss(), false, None);
            let expected = if cause == SessionLoss::ZoneEntry { Status::LoginFailed } else { Status::SessionLost };
            assert_eq!(exit, Exit::new(expected, Some(reason)));
        }
        for zone_entry in [false, true] {
            let exit = Exit::from_network(LoginEnd::Failed { zone_entry, detail: "fixture".into() }, false, None);
            assert_eq!(exit, Exit::new(Status::LoginFailed, zone_entry.then_some("zone_entry")));
        }
        let exit = Exit::from_network(LoginEnd::Gameplay(GameplayEnd::Panicked { logout_sent: true }), true, None);
        assert_eq!(exit, Exit::new(Status::NetworkPanic, None).observed("logout_sent"));
    }

    #[test]
    fn logout_outcomes_preserve_the_initiator_and_the_observation() {
        for (initiator, status, reason, id, sent) in [
            (LogoutInitiator::Camp, Status::Camped, "camp", Some("camp-1"), "camp_timer_completed_logout_sent"),
            (LogoutInitiator::Signal, Status::SignalLogout, "signal", None, "logout_sent"),
        ] {
            let start = LogoutStart { initiator, at: Instant::now(), command_id: id.map(Into::into) };
            for (loss, observed) in [(None, sent), (Some(SessionLoss::LinkSilence), "link_silence")] {
                let exit = Exit::from_network(LoginEnd::Gameplay(GameplayEnd::Logout { loss }), true, Some(&start));
                assert_eq!(exit.status, status);
                assert_eq!(exit.observed, Some(observed));
                assert_eq!(exit.command_id.as_deref(), id);
            }
            assert_eq!(Exit::logout_incomplete(&start).reason, Some(reason));
        }
    }

    #[test]
    fn stdout_write_and_flush_errors_are_ignored() {
        struct ClosedPipe;
        impl Write for ClosedPipe {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
        }
        write_line(&mut ClosedPipe, format_args!("API_PORT=12345"));
    }

    #[test]
    fn ready_is_announced_once_at_the_first_open_ready_frame() {
        let mut out = Vec::new();
        let announced = AtomicBool::new(false);
        let readiness = Readiness::new(17123, "fixture", &announced);
        readiness.publish(false, 1, &mut out);
        assert!(!announced.load(Ordering::Acquire));
        readiness.publish(true, 2, &mut out);
        assert!(announced.load(Ordering::Acquire));
        readiness.publish(false, 3, &mut out);
        readiness.publish(true, 3, &mut out);

        let stdout = std::str::from_utf8(&out).unwrap();
        let (line, empty) = stdout.split_once('\n').unwrap();
        assert_eq!(empty, "");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(line.strip_prefix("EQOXIDE_READY ").unwrap()).unwrap(),
            serde_json::json!({"api_port":17123,"session":"fixture","zone_epoch":2}),
        );
    }
}
