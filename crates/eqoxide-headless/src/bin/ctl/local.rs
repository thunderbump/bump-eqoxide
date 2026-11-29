use std::{
    fs::{self, DirBuilder, File, OpenOptions, Permissions},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use eqoxide_headless::{process::Status, profile::Profile};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};

use super::{gone, local_error, usage, Arguments, Reply, Result};

const PROFILE: &str = "profile.json";
const READY: &str = "ready.json";
const EXIT: &str = "exit.json";
const PROCESS: &str = "process.json";
const POLL: Duration = Duration::from_millis(20);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Account {
    username: String,
    password: String,
}

pub(super) struct Credentials {
    pub token: String,
    account: Account,
}

impl Credentials {
    pub fn redact(&self, body: &mut Value) {
        match body {
            Value::String(text) => {
                // The account name may also occur in an unrelated path or character name.
                if *text == self.account.username {
                    *text = "[redacted]".into();
                }
                for secret in [&self.token, &self.account.password] {
                    if !secret.is_empty() {
                        *text = text.replace(secret, "[redacted]");
                    }
                }
            }
            Value::Array(values) => values.iter_mut().for_each(|value| self.redact(value)),
            Value::Object(fields) => fields.values_mut().for_each(|value| self.redact(value)),
            _ => {}
        }
    }
}

pub(super) struct Run {
    pub dir: PathBuf,
    pub credentials: Credentials,
}

impl Run {
    pub fn open(dir: PathBuf) -> Result<Self> {
        check_dir(&dir).map_err(|_| local_error("run directory must have mode 0700"))?;
        let profile: Profile =
            read_json(&dir.join(PROFILE))?.ok_or_else(|| local_error("run profile is missing"))?;
        let account = Account {
            username: profile.login.username,
            password: profile.login.password,
        };
        Ok(Self {
            dir,
            credentials: Credentials {
                token: profile.control_token,
                account,
            },
        })
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Ready {
    pub api_port: u16,
    session: String,
    zone_epoch: u64,
}

#[derive(Deserialize, Serialize)]
struct Identity {
    pid: u32,
    start_time: u64,
}

#[derive(Deserialize)]
struct ExitRecord {
    status: Status,
    // Check all five A6 fields. Keep the original JSON when we print the record.
    #[serde(rename = "reason")]
    _reason: Value,
    #[serde(rename = "command_id")]
    _command_id: Value,
    #[serde(rename = "observed")]
    _observed: Value,
    #[serde(rename = "clock_ms")]
    _clock_ms: u64,
}

pub(super) fn launch(mut args: Arguments) -> Result<Reply> {
    let timeout_ms = args.timeout(180_000, u64::MAX)?;
    let login = args.required("login")?;
    let (host, port) = login
        .rsplit_once(':')
        .filter(|(host, _)| !host.is_empty())
        .ok_or_else(usage)?;
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let create: Option<serde_json::Map<String, Value>> = args
        .flags
        .remove("create")
        .map(|raw| serde_json::from_str(&raw).map_err(|_| usage()))
        .transpose()?;
    let maps = std::path::absolute(args.required("maps")?).map_err(|_| usage())?;
    let account: Account = read_json(Path::new(&args.required("account")?))
        .map_err(|_| usage())?
        .ok_or_else(usage)?;
    if account.username.is_empty() || account.password.is_empty() {
        return Err(usage());
    }
    let credentials = Credentials {
        token: random_hex::<32>()?,
        account,
    };
    let profile = json!({
        "login": {
            "login_host":host,"login_port":parse_port(port)?,
            "world_port":parse_port(&args.required("world-port")?)?,
            "username":credentials.account.username,"password":credentials.account.password,
            "character_name":args.required("character")?,"character_create":create
        },
        "expected_world":{"name":args.required("world-name")?,"host":args.required("world-host")?},
        "api_port":0,"control_token":credentials.token,"maps_dir":maps
    });
    let dir = create_run_dir(args.flags.remove("dir").map(PathBuf::from))?;
    // Publish the profile once to claim the directory, including against another launch.
    write_json(&dir.join(PROFILE), &profile)
        .map_err(|_| local_error("cannot save launch profile"))?;
    private_dir(&dir.join("pending"))
        .map_err(|_| local_error("cannot create pending directory"))?;

    let mut supervisor =
        spawn_supervisor(&dir).map_err(|_| local_error("cannot start supervisor"))?;
    let mut reply = await_ready(&dir, &mut supervisor, Duration::from_millis(timeout_ms))
        .unwrap_or_else(|reply| reply);
    credentials.redact(&mut reply.body);
    Ok(reply)
}

fn parse_port(value: &str) -> Result<u16> {
    value
        .parse()
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(usage)
}

fn create_run_dir(requested: Option<PathBuf>) -> Result<PathBuf> {
    let dir = if let Some(dir) = requested {
        match private_dir(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                check_dir(&dir).map_err(|_| local_error("run directory must have mode 0700"))?;
            }
            Err(_) => return Err(local_error("cannot create run directory")),
        }
        if fs::read_dir(&dir)
            .map_err(|_| local_error("cannot inspect run directory"))?
            .next()
            .is_some()
        {
            return Err(local_error("run directory must be empty"));
        }
        dir
    } else {
        let dir = tempfile::Builder::new()
            .prefix("eqoxide-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir()
            .map_err(|_| local_error("cannot create run directory"))?
            .keep();
        fs::set_permissions(&dir, Permissions::from_mode(0o700))
            .map_err(|_| local_error("cannot set run directory permissions"))?;
        dir
    };
    fs::canonicalize(dir).map_err(|_| local_error("cannot resolve run directory"))
}

fn private_dir(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).create(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o700))
}

fn check_dir(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.permissions().mode() & 0o7777 != 0o700 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub(super) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(local_error("cannot open private JSON file")),
    };
    let meta = file
        .metadata()
        .map_err(|_| local_error("cannot inspect private JSON file"))?;
    if !meta.is_file() || meta.permissions().mode() & 0o7777 != 0o600 || meta.len() > 128 * 1024 {
        return Err(local_error("expected a private JSON file with mode 0600"));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(128 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| local_error("cannot read private JSON file"))?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| local_error("invalid private JSON file"))
}

pub(super) fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let dir = path.parent().unwrap();
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.as_file()
        .set_permissions(Permissions::from_mode(0o600))?;
    serde_json::to_writer(&mut file, value)?;
    file.flush()?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)?;
    File::open(dir)?.sync_all()
}

pub(super) fn random_hex<const N: usize>() -> Result<String> {
    let mut bytes = [0u8; N];
    File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|_| local_error("cannot generate a random token or command ID"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn spawn_supervisor(dir: &Path) -> io::Result<Child> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args(["__supervise"])
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // setsid is async-signal-safe and detaches the supervisor from the caller's terminal.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    command.spawn()
}

fn await_ready(dir: &Path, supervisor: &mut Child, timeout: Duration) -> Result<Reply> {
    let start = Instant::now();
    loop {
        if let Some(reply) = read_exit(dir)? {
            return Ok(reply);
        }
        if let Some(ready) = read_ready(dir)? {
            eprintln!("The private run directory and its files will be retained after exit.");
            return Ok(Reply::ok(json!({
                "dir":dir,"api_port":ready.api_port,"session":ready.session,"zone_epoch":ready.zone_epoch
            })));
        }
        if supervisor
            .try_wait()
            .map_err(|_| local_error("cannot check supervisor"))?
            .is_some()
        {
            // The record can appear between the first file check and reaping the supervisor.
            return read_exit(dir)?
                .ok_or_else(|| local_error("supervisor exited without an A6 exit record"));
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(Reply {
                code: 4,
                body: json!({"error":"launch timed out","dir":dir}),
            });
        }
        thread::sleep(remaining.min(POLL));
    }
}

pub(super) fn read_ready(dir: &Path) -> Result<Option<Ready>> {
    read_json(&dir.join(READY))
}

fn read_exit(dir: &Path) -> Result<Option<Reply>> {
    read_json::<Value>(&dir.join(EXIT))?
        .map(|body| {
            let record: ExitRecord = serde_json::from_value(body.clone())
                .map_err(|_| local_error("invalid A6 exit record"))?;
            eprintln!("The private run directory and its files were retained.");
            Ok(Reply {
                code: record.status.code() as u8,
                body,
            })
        })
        .transpose()
}

pub(super) fn supervise(dir: PathBuf) -> u8 {
    let result = std::env::current_exe()
        .map(|exe| exe.with_file_name("eqoxide-headless"))
        .and_then(|binary| supervise_child(&dir, &binary));
    result.unwrap_or(4)
}

fn supervise_child(dir: &Path, binary: &Path) -> io::Result<u8> {
    check_dir(dir)?;
    let mut child = Command::new(binary)
        .arg("--profile")
        .arg(dir.join(PROFILE))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let result = capture(dir, &mut child);
    if result.is_err() {
        // Never leave an unattached child behind if recording its identity or output failed.
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn capture(dir: &Path, child: &mut Child) -> io::Result<u8> {
    let pid = child.id();
    write_json(
        &dir.join(PROCESS),
        &Identity {
            pid,
            start_time: proc_start_time(pid)?,
        },
    )?;
    let stdout = child.stdout.take().unwrap();
    let mut bound = None;
    let mut ready_seen = false;
    let mut exit = None;
    for line in BufReader::new(stdout).lines() {
        let line = line?;
        if exit.is_some() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if let Some(port) = line.strip_prefix("API_PORT=") {
            if bound.is_some() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            bound = port.parse::<u16>().ok().filter(|port| *port != 0);
            if bound.is_none() {
                return Err(io::ErrorKind::InvalidData.into());
            }
        } else if let Some(raw) = line.strip_prefix("EQOXIDE_READY ") {
            let ready: Ready = serde_json::from_str(raw)?;
            if ready_seen || bound != Some(ready.api_port) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            write_json(&dir.join(READY), &ready)?;
            ready_seen = true;
        } else if let Some(raw) = line.strip_prefix("EQOXIDE_EXIT ") {
            let record: ExitRecord = serde_json::from_str(raw)?;
            exit = Some((record.status.code(), serde_json::from_str::<Value>(raw)?));
        } else {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    let actual = child.wait()?.code();
    let (code, body) = exit.ok_or(io::ErrorKind::InvalidData)?;
    if actual != Some(code) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    write_json(&dir.join(EXIT), &body)?;
    Ok(code as u8)
}

pub(super) fn stop(dir: &Path) -> Result<Reply> {
    // Serialize SIGTERM across ctl stop callers. A second signal forces the client's logout.
    let profile =
        File::open(dir.join(PROFILE)).map_err(|_| local_error("cannot open run profile"))?;
    // SAFETY: flock takes a live descriptor and does not retain it.
    if unsafe { libc::flock(profile.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(local_error("cannot lock the stop operation"));
    }
    if let Some(reply) = read_exit(dir)? {
        return Ok(reply);
    }
    let Some(pidfd) = recorded_pid(dir)? else {
        return read_exit(dir)?.ok_or_else(gone);
    };
    // SAFETY: the fd stays open and the optional siginfo pointer is null.
    if unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGTERM,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    } < 0
        && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    {
        return Err(local_error("cannot signal target process"));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(reply) = read_exit(dir)? {
            return Ok(reply);
        }
        thread::sleep(POLL);
    }
    read_exit(dir)?.ok_or_else(|| {
        if running(dir) {
            local_error("timed out waiting for the A6 exit record")
        } else {
            gone()
        }
    })
}

pub(super) fn running(dir: &Path) -> bool {
    recorded_pid(dir).is_ok_and(|pidfd| pidfd.is_some())
}

fn recorded_pid(dir: &Path) -> Result<Option<OwnedFd>> {
    let Some(identity) = read_json::<Identity>(&dir.join(PROCESS))? else {
        return Ok(None);
    };
    if identity.pid == 0 || identity.pid > i32::MAX as u32 {
        return Ok(None);
    }
    // Open the pidfd before verifying start time. The descriptor keeps signaling tied to the
    // verified process even if that PID is recycled after the comparison.
    // SAFETY: pidfd_open takes two integer arguments and returns an owned fd on success.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, identity.pid, 0) };
    if fd < 0 {
        return if io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            Ok(None)
        } else {
            Err(local_error("cannot open target process identity"))
        };
    }
    // SAFETY: the successful call returned a new file descriptor.
    let pidfd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    if proc_start_time(identity.pid).ok() != Some(identity.start_time) {
        return Ok(None);
    }
    let mut poll = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll borrows one initialized pollfd for the duration of the call.
    match unsafe { libc::poll(&mut poll, 1, 0) } {
        0 => Ok(Some(pidfd)),
        1 => Ok(None),
        _ => Err(local_error("cannot check target process identity")),
    }
}

fn proc_start_time(pid: u32) -> io::Result<u64> {
    let stat = fs::read(format!("/proc/{pid}/stat"))?;
    // comm is parenthesized and can itself contain spaces or ')'. Field 3 follows the last ')'.
    let end = stat
        .iter()
        .rposition(|byte| *byte == b')')
        .ok_or(io::ErrorKind::InvalidData)?;
    std::str::from_utf8(&stat[end + 1..])
        .ok()
        .and_then(|tail| tail.split_ascii_whitespace().nth(22 - 3))
        .and_then(|ticks| ticks.parse().ok())
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}
