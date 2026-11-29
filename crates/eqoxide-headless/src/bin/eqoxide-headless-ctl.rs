//! Shell-facing client for the local headless process and its v2 control API.
#[path = "ctl/api.rs"]
mod api;
#[path = "ctl/local.rs"]
mod local;
#[path = "ctl/redact.rs"]
mod redact;

use std::{collections::BTreeMap, path::PathBuf, process::ExitCode};

use serde_json::{json, Value};

const USAGE: &str =
    "usage: eqoxide-headless-ctl <launch|command|wait|state|events|packets|stop|wait-exit>";

type Result<T> = std::result::Result<T, Reply>;

struct Reply {
    code: u8,
    body: Value,
}

impl Reply {
    fn ok(body: Value) -> Self {
        Self { code: 0, body }
    }

    fn with_detail(mut self, detail: &str) -> Self {
        self.body["detail"] = json!(detail);
        self
    }

    fn error(code: u8, message: &str) -> Self {
        Self {
            code,
            body: json!({"error":message}),
        }
    }
}

fn usage() -> Reply {
    Reply::error(2, USAGE)
}

fn local_error(message: &str) -> Reply {
    Reply::error(4, message)
}

fn gone() -> Reply {
    Reply::error(3, "target process is gone")
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(verb) = args.next() else {
        return print(usage());
    };
    if verb == "wait" {
        return print(Reply {
            code: 8,
            body: json!({
                "error":"wait_not_available",
                "detail":"POST /v2/player/wait is not in this build. See central-6ly1.14."
            }),
        });
    }
    if verb == "__supervise" {
        return match (args.next(), args.next()) {
            (Some(dir), None) => ExitCode::from(local::supervise(PathBuf::from(dir))),
            _ => ExitCode::from(2),
        };
    }

    let args: Option<Vec<String>> = args.map(|arg| arg.into_string().ok()).collect();
    let Some(args) = args else {
        return print(usage());
    };
    let verb = verb.to_str().unwrap_or_default();
    let reply = match run(verb, args) {
        Ok(reply) | Err(reply) => reply,
    };
    print(reply)
}

fn print(reply: Reply) -> ExitCode {
    println!("{}", reply.body);
    ExitCode::from(reply.code)
}

fn run(verb: &str, args: Vec<String>) -> Result<Reply> {
    let (allowed, positions): (&[&str], _) = match verb {
        "launch" => (
            &[
                "account",
                "login",
                "world-port",
                "world-name",
                "world-host",
                "character",
                "maps",
                "create",
                "dir",
                "timeout-ms",
                "allow-short-password",
            ],
            0..=0,
        ),
        "command" => (
            &["dir", "resume", "inventory-revision", "merchant-revision"],
            0..=2,
        ),
        "wait-exit" => (&["dir", "timeout-ms"], 0..=0),
        "state" | "stop" => (&["dir"], 0..=0),
        "events" => (&["dir", "after", "wait"], 0..=0),
        "packets" => (
            &["dir", "after", "limit", "opcode", "command", "raw"],
            0..=0,
        ),
        _ => return Err(usage()),
    };
    let mut args = Arguments::parse(args, allowed)?;
    if !positions.contains(&args.positional.len()) {
        return Err(usage());
    }
    if verb == "launch" {
        return local::launch(args);
    }
    let dir = PathBuf::from(args.required("dir")?);
    let info = local::Run::open(dir)?;
    let run = || {
        let reply = match verb {
            "stop" => local::stop(&info.dir)?,
            "wait-exit" => {
                let timeout = args.timeout(45_000, u64::MAX)?;
                local::wait_exit(&info.dir, std::time::Duration::from_millis(timeout))?
            }
            _ => {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| local_error("cannot initialize the HTTP client"))?;
                return runtime.block_on(api::run(&info, verb, args));
            }
        };
        info.credentials.retained_notice();
        Ok(reply)
    };
    let mut reply = run().unwrap_or_else(|reply| reply);
    info.credentials.redact(&mut reply.body);
    Ok(reply)
}

struct Arguments {
    flags: BTreeMap<String, String>,
    positional: Vec<String>,
}

impl Arguments {
    fn parse(args: Vec<String>, allowed: &[&str]) -> Result<Self> {
        let mut flags = BTreeMap::new();
        let mut positional = Vec::new();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            if let Some(flag) = arg.strip_prefix("--") {
                if !allowed.contains(&flag) || flags.contains_key(flag) {
                    return Err(usage());
                }
                flags.insert(
                    flag.to_owned(),
                    if flag == "allow-short-password" {
                        String::new()
                    } else {
                        args.next()
                            .filter(|v| !v.starts_with("--"))
                            .ok_or_else(usage)?
                    },
                );
            } else {
                positional.push(arg);
            }
        }
        Ok(Self { flags, positional })
    }

    fn required(&mut self, name: &str) -> Result<String> {
        self.flags
            .remove(name)
            .filter(|value| !value.is_empty())
            .ok_or_else(usage)
    }

    fn timeout(&mut self, default_ms: u64, max_ms: u64) -> Result<u64> {
        self.flags
            .remove("timeout-ms")
            .map_or(Ok(default_ms), |value| {
                value
                    .parse()
                    .ok()
                    .filter(|ms| (1..=max_ms).contains(ms))
                    .ok_or_else(usage)
            })
    }
}
