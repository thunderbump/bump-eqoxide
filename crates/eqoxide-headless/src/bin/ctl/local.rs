use std::{
    ffi::CString,
    fs::{self, DirBuilder, File, OpenOptions, Permissions},
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{
            ffi::OsStrExt,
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

use super::{gone, local_error, redact, usage, Arguments, Reply, Result};

const PROFILE: &str = "profile.json";
const READY: &str = "ready.json";
const EXIT: &str = "exit.json";
const EXIT_CODE: &str = "exit-code.json";
const API_PORT: &str = "api-port.json";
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
    pub fn contains_secret(&self, text: &str) -> bool {
        redact::contains(text, &self.token) || redact::contains(text, &self.account.password)
    }

    fn marker(&self) -> &'static str {
        ["[redacted]", "[hidden]", ""]
            .into_iter()
            .find(|marker| !self.contains_secret(marker))
            .unwrap()
    }

    pub fn redact(&self, body: &mut Value) {
        redact::fields(
            body,
            &|text| self.contains_secret(text),
            &self.account.username,
            self.marker(),
            false,
        );
    }

    fn notice(&self, text: &str) {
        if !self.contains_secret(text) && text != self.account.username {
            eprintln!("{text}");
            return;
        }
        eprintln!("{}", self.marker());
        // Keep the retention notice useful when its usual wording includes a secret.
        if let Some(safe) = ["Files remain on disk.", "Data stays", "Kept"]
            .into_iter()
            .find(|text| !self.contains_secret(text) && *text != self.account.username)
        {
            eprintln!("{safe}");
        }
    }

    pub fn retained_notice(&self) {
        self.notice("The private run directory and its files were retained.");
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
struct Ready {
    api_port: u16,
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
    let account: Account = read_json(Path::new(&args.required("account")?))
        .map_err(|_| usage())?
        .ok_or_else(usage)?;
    let credentials = Credentials {
        token: random_hex::<32>()?,
        account,
    };
    let allow_short_password = args.flags.remove("allow-short-password").is_some();
    let mut reply =
        launch_run(args, &credentials, allow_short_password).unwrap_or_else(|reply| reply);
    credentials.redact(&mut reply.body);
    Ok(reply)
}

fn launch_run(
    mut args: Arguments,
    credentials: &Credentials,
    allow_short_password: bool,
) -> Result<Reply> {
    let password = &credentials.account.password;
    if password.trim().is_empty() {
        return Err(Reply::error(2, "password_blank")
            .with_detail("The account password must contain a non-whitespace character."));
    }
    if password.chars().count() < 8 && !allow_short_password {
        return Err(Reply::error(2, "password_too_short").with_detail(
            "Use a password with at least 8 characters or pass --allow-short-password.",
        ));
    }
    if credentials.account.username.is_empty() {
        return Err(usage());
    }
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
    let mut reply = await_ready(
        &dir,
        credentials,
        &mut supervisor,
        Duration::from_millis(timeout_ms),
    )
    .unwrap_or_else(|reply| reply);
    reply.body["dir"] = json!(dir);
    if allow_short_password {
        reply.body["allow_short_password"] = json!(true);
    }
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

fn await_ready(
    dir: &Path,
    credentials: &Credentials,
    supervisor: &mut Child,
    timeout: Duration,
) -> Result<Reply> {
    let start = Instant::now();
    loop {
        if let Some(reply) = read_exit(dir)? {
            credentials.retained_notice();
            return Ok(reply);
        }
        if let Some(ready) = read_json(&dir.join(READY))? {
            credentials
                .notice("The private run directory and its files will be retained after exit.");
            return Ok(Reply::ok(Value::Object(ready)));
        }
        if supervisor
            .try_wait()
            .map_err(|_| local_error("cannot check supervisor"))?
            .is_some()
        {
            // The record can appear between the first file check and reaping the supervisor.
            let reply = read_exit(dir)?
                .ok_or_else(|| local_error("supervisor exited without an A6 exit record"))?;
            credentials.retained_notice();
            return Ok(reply);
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

pub(super) fn read_port(dir: &Path) -> Result<Option<u16>> {
    let Some(ready) = read_json::<Value>(&dir.join(READY))? else {
        return Ok(None);
    };
    if let Ok(record) = serde_json::from_value::<Ready>(ready) {
        Ok(Some(record.api_port))
    } else {
        let port = read_json(&dir.join(API_PORT))?
            .ok_or_else(|| local_error("invalid private JSON file"))?;
        Ok(Some(port))
    }
}

fn read_exit(dir: &Path) -> Result<Option<Reply>> {
    read_json::<Value>(&dir.join(EXIT))?
        .map(|body| {
            let code = match serde_json::from_value::<ExitRecord>(body.clone()) {
                Ok(record) => record.status.code() as u8,
                Err(_) => read_json(&dir.join(EXIT_CODE))?
                    .ok_or_else(|| local_error("invalid A6 exit record"))?,
            };
            Ok(Reply { code, body })
        })
        .transpose()
}

pub(super) fn supervise(dir: PathBuf) -> u8 {
    let Ok(run) = Run::open(dir) else { return 4 };
    let result = std::env::current_exe()
        .map(|exe| exe.with_file_name("eqoxide-headless"))
        .and_then(|binary| supervise_child(&run, &binary));
    result.unwrap_or(4)
}

fn create_client_log(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn supervise_child(run: &Run, binary: &Path) -> io::Result<u8> {
    let dir = &run.dir;
    let log = create_client_log(&dir.join("client.stderr.log"))?;
    log.set_permissions(Permissions::from_mode(0o600))?;
    let mut child = Command::new(binary)
        .arg("--profile")
        .arg(dir.join(PROFILE))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log)
        .spawn()?;
    let result = capture(run, &mut child);
    if result.is_err() {
        // Never leave an unattached child behind if recording its identity or output failed.
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn capture(run: &Run, child: &mut Child) -> io::Result<u8> {
    let Run { dir, credentials } = run;
    let pid = child.id();
    let start_time = proc_start_time(pid)?;
    let mut identity = json!(Identity { pid, start_time });
    credentials.redact(&mut identity);
    if serde_json::from_value::<Identity>(identity.clone()).is_err() {
        identity = json!([pid, start_time]);
    }
    write_json(&dir.join(PROCESS), &identity)?;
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
            let mut body = json!(ready);
            credentials.redact(&mut body);
            if serde_json::from_value::<Ready>(body.clone()).is_err() {
                write_json(&dir.join(API_PORT), &ready.api_port)?;
            }
            write_json(&dir.join(READY), &body)?;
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
    let mut body = body;
    credentials.redact(&mut body);
    if serde_json::from_value::<ExitRecord>(body.clone()).is_err() {
        write_json(&dir.join(EXIT_CODE), &code)?;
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
        return wait_for_exit(dir, Duration::from_secs(1))?.ok_or_else(gone);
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
    if !wait_for_child(&pidfd, Duration::from_secs(10))? {
        return Err(exit_timeout());
    }
    wait_for_exit(dir, Duration::from_secs(1))?.ok_or_else(gone)
}

fn wait_for_child(pidfd: &OwnedFd, timeout: Duration) -> Result<bool> {
    let start = Instant::now();
    let mut child = libc::pollfd {
        fd: pidfd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(false);
        }
        // SAFETY: poll borrows one initialized descriptor for the duration of this call.
        let ready = unsafe { libc::poll(&mut child, 1, poll_millis(remaining)) };
        if ready > 0 {
            return Ok(true);
        }
        if ready < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(local_error("cannot wait for target process"));
        }
    }
}

fn poll_millis(remaining: Duration) -> i32 {
    (remaining.as_millis() + 1).min(i32::MAX as u128) as i32
}

fn exit_timeout() -> Reply {
    local_error("timed out waiting for the A6 exit record")
}

pub(super) fn wait_exit(dir: &Path, timeout: Duration) -> Result<Reply> {
    wait_for_exit(dir, timeout)?.ok_or_else(exit_timeout)
}

fn wait_for_exit(dir: &Path, timeout: Duration) -> Result<Option<Reply>> {
    if let Some(reply) = read_exit(dir)? {
        return Ok(Some(reply));
    }
    let notification =
        watch_exit(dir).map_err(|_| local_error("cannot watch for the A6 exit record"))?;
    // Register before re-reading. The supervisor publishes exit.json by atomic rename.
    let start = Instant::now();
    let mut pending = libc::pollfd {
        fd: notification.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        if let Some(reply) = read_exit(dir)? {
            return Ok(Some(reply));
        }
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(None);
        }
        let millis = poll_millis(remaining);
        // SAFETY: poll borrows one initialized pollfd, whose descriptor remains live.
        let ready = unsafe { libc::poll(&mut pending, 1, millis) };
        if ready == 0 && start.elapsed() >= timeout {
            return Ok(None);
        }
        if ready < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(local_error("cannot watch for the A6 exit record"));
        }
        if ready > 0 {
            let mut events = [0u8; 4096];
            // SAFETY: the owned fd is nonblocking and the buffer is valid for the declared size.
            let count = unsafe {
                libc::read(
                    notification.as_raw_fd(),
                    events.as_mut_ptr().cast(),
                    events.len(),
                )
            };
            if count < 0
                && !matches!(
                    io::Error::last_os_error().kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                )
            {
                return Err(local_error("cannot read the exit notification"));
            }
        }
    }
}

fn watch_exit(dir: &Path) -> io::Result<OwnedFd> {
    let path = CString::new(dir.as_os_str().as_bytes())?;
    // SAFETY: the flags request an owned inotify descriptor without retaining pointers.
    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: inotify_init1 returned a new file descriptor.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: the descriptor and NUL-terminated path are valid for the duration of the call.
    if unsafe {
        libc::inotify_add_watch(
            fd.as_raw_fd(),
            path.as_ptr(),
            libc::IN_MOVED_TO | libc::IN_CLOSE_WRITE,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

pub(super) fn running(dir: &Path) -> bool {
    recorded_pid(dir).is_ok_and(|pidfd| pidfd.is_some())
}

fn recorded_pid(dir: &Path) -> Result<Option<OwnedFd>> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ProcessRecord {
        Fields(Identity),
        Numbers(u32, u64),
    }
    let Some(identity) = read_json::<ProcessRecord>(&dir.join(PROCESS))? else {
        return Ok(None);
    };
    let identity = match identity {
        ProcessRecord::Fields(identity) => identity,
        ProcessRecord::Numbers(pid, start_time) => Identity { pid, start_time },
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a9_redacts_exact_credentials_in_machine_fields_and_arrays() {
        let token = "b1".repeat(32);
        let credentials = Credentials {
            token: token.clone(),
            account: Account {
                username: "camp".into(),
                password: token.clone(),
            },
        };
        let path = format!("/private/{token}/run");
        let mut output = json!({
            "reason":"camp","id":token,"dir":path,"cursor":token,"resume":["--resume",token],
            "detail":{"message":format!("unexpected {token}"),"code":"invalid_operation"}
        });
        credentials.redact(&mut output);
        assert_eq!(
            output,
            json!({
                "reason":"camp","id":"[redacted]","dir":"[redacted]","cursor":"[redacted]",
                "resume":["--resume","[redacted]"],
                "detail":{"message":"[redacted]","code":"invalid_operation"}
            })
        );
    }

    #[test]
    fn a9_client_log_is_created_private_before_chmod() {
        const CHILD: &str = "EQOXIDE_TEST_LOG_CREATION";
        if std::env::var_os(CHILD).is_some() {
            // Check the creation helper before the supervisor adjusts for a restrictive umask.
            let dir = tempfile::tempdir().unwrap();
            let file = create_client_log(&dir.path().join("stderr.log")).unwrap();
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o600);
            return;
        }
        let status = Command::new("sh")
            .args(["-c", "umask 000; exec \"$@\"", "private-log-test"])
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "local::tests::a9_client_log_is_created_private_before_chmod",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
    }
}
