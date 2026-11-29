use std::{path::Path, time::Duration};

use http_body_util::{BodyExt, Full};
use hyper::{body::Bytes, client::conn::http1, Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::{net::TcpStream, time::timeout};

use super::{
    gone,
    local::{self, Credentials, Run},
    local_error, usage, Arguments, Reply, Result,
};

pub(super) async fn run(info: &Run, verb: &str, mut args: Arguments) -> Result<Reply> {
    let port = local::read_port(&info.dir)?.ok_or_else(|| {
        if local::running(&info.dir) {
            local_error("target process is not ready")
        } else {
            gone()
        }
    })?;
    let api = Api {
        port,
        credentials: &info.credentials,
        dir: &info.dir,
    };
    match verb {
        "command" => command(&api, args).await,
        "wait" => {
            // The route allows 1-120000 ms; the CLI defaults to 30 s.
            let timeout_ms = args.timeout(30_000, 120_000)?;
            let until = serde_json::from_str::<Value>(&args.positional[0]).map_err(|_| usage())?;
            let body = json!({"timeout_ms":timeout_ms,"until":until}).to_string();
            api.request(
                Method::POST,
                "wait",
                body.as_bytes(),
                Duration::from_millis(timeout_ms) + IO_MARGIN,
                0,
            )
            .await
        }
        "state" => api.get("state").await,
        "events" | "packets" => {
            let query = serde_urlencoded::to_string(args.flags).map_err(|_| usage())?;
            let path = format!("{verb}?{query}");
            api.request(
                Method::GET,
                &path,
                &[],
                Duration::from_secs(30) + IO_MARGIN,
                0,
            )
            .await
        }
        _ => unreachable!(),
    }
}

const IO_MARGIN: Duration = Duration::from_secs(5);

struct Api<'a> {
    port: u16,
    credentials: &'a Credentials,
    dir: &'a Path,
}

impl Api<'_> {
    async fn get(&self, path: &str) -> Result<Reply> {
        self.request(Method::GET, path, &[], IO_MARGIN, 0).await
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: &[u8],
        deadline: Duration,
        retries: usize,
    ) -> Result<Reply> {
        for _ in 0..=retries {
            if let Ok(Ok((status, bytes))) =
                timeout(deadline, self.send(method.clone(), path, body)).await
            {
                let body: Value = serde_json::from_slice(&bytes)
                    .map_err(|_| local_error("control API returned invalid JSON"))?;
                if !body.is_object() {
                    return Err(local_error("control API returned a non-object response"));
                }
                let code = if status.is_success() { 0 } else { 4 };
                return Ok(Reply { code, body });
            }
        }
        if local::running(self.dir) {
            Err(local_error("control API transport failed"))
        } else {
            Err(gone())
        }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: &[u8],
    ) -> std::result::Result<(StatusCode, Bytes), ()> {
        let request = Request::builder()
            .method(method)
            .uri(format!("/v2/player/{path}"))
            .header("host", format!("127.0.0.1:{}", self.port))
            .header(
                "authorization",
                format!("Bearer {}", self.credentials.token),
            )
            .header("content-type", "application/json")
            .body(Full::new(Bytes::copy_from_slice(body)))
            .map_err(|_| ())?;
        let socket = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, self.port))
            .await
            .map_err(|_| ())?;
        let (mut client, connection) = http1::handshake(TokioIo::new(socket))
            .await
            .map_err(|_| ())?;
        tokio::spawn(connection);
        let response = client.send_request(request).await.map_err(|_| ())?;
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .map_err(|_| ())?
            .to_bytes();
        Ok((status, body))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    id: String,
    // Store the serialized body so both automatic retry and --resume replay the same bytes.
    body: String,
}

async fn command(api: &Api<'_>, mut args: Arguments) -> Result<Reply> {
    let dir = api.dir.join("pending");
    let pending = if let Some(id) = args.flags.remove("resume") {
        if !args.flags.is_empty() || !args.positional.is_empty() || !valid_id(&id) {
            return Err(usage());
        }
        if api.credentials.contains_secret(&id) {
            return Err(credential_in_command());
        }
        let saved: Pending = local::read_json(&dir.join(format!("{id}.json")))?
            .ok_or_else(|| local_error("pending command record is missing"))?;
        if saved.id != id {
            return Err(local_error("pending command ID does not match its file"));
        }
        pending_record(api.credentials, &saved)?;
        saved
    } else {
        let kind = args.positional.first().ok_or_else(usage)?;
        let mut operation = match args.positional.get(1) {
            Some(raw) => {
                serde_json::from_str::<serde_json::Map<String, Value>>(raw).map_err(|_| usage())?
            }
            None => serde_json::Map::new(),
        };
        if operation.insert("kind".into(), json!(kind)).is_some() {
            return Err(usage());
        }
        let mut body = json!({"operation":operation});
        for (flag, field) in [
            ("inventory-revision", "inventory_revision"),
            ("merchant-revision", "merchant_revision"),
        ] {
            if let Some(revision) = args.flags.remove(flag) {
                let revision = revision.parse::<u64>().map_err(|_| usage())?;
                body[field] = json!(revision);
            }
        }
        let state = api.get("state").await?;
        if state.code != 0 {
            return Ok(state);
        }
        let session = state.body["session"]
            .as_str()
            .ok_or_else(|| local_error("state has no session"))?;
        let zone_epoch = state.body["zone_epoch"]
            .as_u64()
            .ok_or_else(|| local_error("state has no zone epoch"))?;
        let id = format!("{session}-{}", local::random_hex::<8>()?);
        if !valid_id(&id) {
            return Err(local_error("state has an invalid session"));
        }
        body["session"] = json!(session);
        body["zone_epoch"] = json!(zone_epoch);
        let body = body.to_string();
        let pending = Pending { id, body };
        let safe = pending_record(api.credentials, &pending)?;
        local::write_json(&dir.join(format!("{}.json", pending.id)), &safe)
            .map_err(|_| local_error("cannot save pending command"))?;
        pending
    };
    api.request(
        Method::PUT,
        &format!("commands/{}", pending.id),
        pending.body.as_bytes(),
        IO_MARGIN,
        3,
    )
    .await
    .map_err(|mut reply| {
        reply.body["id"] = json!(pending.id);
        reply.body["resume"] = json!(["--resume", pending.id]);
        reply
    })
}

fn pending_record(credentials: &Credentials, pending: &Pending) -> Result<Value> {
    let original = json!(pending);
    let mut safe = original.clone();
    credentials.redact(&mut safe);
    // A scrubbed PUT body would change the command sent by --resume.
    if original != safe {
        return Err(credential_in_command());
    }
    Ok(safe)
}

fn credential_in_command() -> Reply {
    Reply::error(4, "credential_in_command")
        .with_detail("Cannot save or replay a command containing a credential.")
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}
