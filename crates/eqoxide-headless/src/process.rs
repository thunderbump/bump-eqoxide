//! Launcher-facing process records and A6 exit precedence.
use eqoxide_net::{
    gameplay::{GameplayEnd, LogoutInitiator, LogoutStart, SessionLoss},
    login::LoginEnd,
};
use serde::Serialize;
use std::{
    io::Write,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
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

#[derive(Debug, PartialEq, Eq, Serialize)]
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

    pub(crate) fn at(mut self, started: Instant) -> Self {
        self.clock_ms = started.elapsed().as_millis() as u64;
        self
    }

    pub fn print(&self) {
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
            LoginEnd::Failed { zone_entry, detail } => {
                tracing::error!("{detail}");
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

pub(crate) fn stdout_line(line: std::fmt::Arguments<'_>) {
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
