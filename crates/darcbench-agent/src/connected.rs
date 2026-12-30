//! An explicit, one-file handoff. Neither startup nor a benchmark run invokes
//! this path. No remote commands, redirects or network addresses are accepted.
use anyhow::{ensure, Context, Result};
use darcbench_report::{
    transfer::{enrolment_message, transfer_id, CHUNK, MAX_LOCAL_JSON, MAX_UPLOAD},
    AgentKey, Bundle,
};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Bytes, client::conn::http1, Request};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::{
    io::{self, IsTerminal, Read},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::net::UnixStream;

use crate::config;

#[derive(Debug, clap::Subcommand)]
pub(crate) enum Action {
    /// Print this installation's public key. Create its signing identity if missing.
    Identity,
    /// Redeem an invitation from stdin. Save the JSON response privately.
    Enrol {
        #[arg(long)]
        socket: PathBuf,
    },
    /// Send one signed bundle. Read the agent token from stdin. Repeat to resume.
    Upload {
        #[arg(long)]
        socket: PathBuf,
        path: PathBuf,
    },
    /// Release this agent's incomplete upload for one signed file. Keeps completed runs.
    Cancel {
        #[arg(long)]
        socket: PathBuf,
        path: PathBuf,
    },
}

fn token() -> Result<String> {
    ensure!(!io::stdin().is_terminal(), "pipe a private token on stdin");
    let mut text = String::new();
    io::stdin().take(68).read_to_string(&mut text)?;
    let token = text.trim_end();
    ensure!(
        token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected a token on stdin"
    );
    Ok(token.to_owned())
}

async fn request(socket: &Path, token: &str, req: Request<Full<Bytes>>) -> Result<Value> {
    ensure!(socket.is_absolute(), "provide an absolute Unix socket path");
    let (mut parts, body) = req.into_parts();
    parts.headers.insert("host", "localhost".parse()?);
    let mut bearer: hyper::header::HeaderValue = format!("Bearer {token}").parse()?;
    bearer.set_sensitive(true);
    parts.headers.insert("authorization", bearer);
    tokio::time::timeout(Duration::from_secs(35), async {
        let stream = UnixStream::connect(socket).await?;
        // The private service uses a per-user directory. Authenticate the
        // connected peer before sending an enrolment or upload credential.
        ensure!(stream.peer_cred()?.uid() == rustix::process::geteuid().as_raw(),
            "the private service must run under this user's account");
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let response = sender
            .send_request(Request::from_parts(parts, body))
            .await?;
        ensure!(
            response.status() != hyper::StatusCode::INSUFFICIENT_STORAGE,
            "team storage quota exceeded (HTTP 507). Cancel unfinished uploads or contact the operator"
        );
        ensure!(
            response.status().is_success(),
            "private service returned HTTP {}",
            response.status().as_u16()
        );
        let bytes = Limited::new(response.into_body(), 4096)
            .collect()
            .await
            .map_err(|_| anyhow::anyhow!("invalid service response"))?
            .to_bytes();
        Ok(serde_json::from_slice(&bytes)?)
    })
    .await?
}

pub(crate) async fn run(action: Action, home: &Path) -> Result<Value> {
    let key_path = home.join("agent.key");
    if matches!(action, Action::Identity) {
        config::prepare_state_dir(home).context("refusing unsafe agent state directory")?;
        let _state = crate::artifacts::state_lock(home, false)?;
        let key = AgentKey::load_or_create(&key_path)?;
        config::mark_state_dir(home).context("could not mark the agent state directory")?;
        return Ok(json!({"public_key":key.public_key_b64(),"key_id":key.key_id()}));
    }
    let _state = crate::artifacts::state_lock(home, false)?;
    let key = AgentKey::load(&key_path).context("use connect identity before enrolment")?;
    config::mark_state_dir(home).context("could not mark the agent state directory")?;
    let token = token()?;
    let cancel = matches!(action, Action::Cancel { .. });
    match action {
        Action::Identity => unreachable!(),
        Action::Enrol { socket } => {
            ensure!(
                !io::stdout().is_terminal(),
                "redirect the issued credential to a private file"
            );
            let proof = key.sign(&enrolment_message(&token))?;
            let req = Request::post("/v1/enrol")
                .header("content-type", "application/json")
                .body(Full::new(Bytes::from(serde_json::to_vec(&proof)?)))?;
            request(&socket, &token, req).await
        }
        Action::Upload { socket, path } | Action::Cancel { socket, path } => {
            let mut data = Vec::new();
            let file = std::fs::File::open(path)?;
            ensure!(file.metadata()?.is_file(), "expected a regular bundle file");
            // Pretty-printed local JSON can be larger than its wire encoding.
            // Keep both reads and uploads bounded, with distinct ceilings.
            file.take(MAX_LOCAL_JSON as u64 + 1)
                .read_to_end(&mut data)?;
            ensure!(
                data.len() <= MAX_LOCAL_JSON,
                "bundle exceeds the local input limit"
            );
            let bundle = Bundle::from_json(&data)?;
            drop(data);
            bundle.verify_signature()?;
            ensure!(
                bundle
                    .signature
                    .as_ref()
                    .is_some_and(|s| s.public_key == key.public_key_b64()),
                "bundle belongs to a different installation"
            );
            // Never transmit arbitrary input bytes. Re-serialize the checked
            // document with the inventory's redaction policy.
            if cancel {
                // Only the digest travels on cancellation. Old transfer ids
                // require the exact legacy representation.
                let data = darcbench_inventory::redact::with_legacy_mounts(|| {
                    serde_json::to_vec(&bundle)
                })?;
                let req = Request::delete(format!("/v1/uploads/{}", transfer_id(&data)))
                    .body(Full::new(Bytes::new()))?;
                return request(&socket, &token, req).await;
            }
            ensure!(
                !bundle.has_private_diagnostic(),
                "this historical bundle may include private container output and cannot be uploaded"
            );
            ensure!(
                !bundle.environment.has_private_mount_data(),
                "this historical bundle signs private mount data or a hardware address and cannot be uploaded"
            );
            let data = serde_json::to_vec(&bundle)?;
            ensure!(
                data.len() <= MAX_UPLOAD,
                "bundle exceeds the private upload limit"
            );
            upload(&socket, &token, data.into(), bundle.run.run_id.as_str()).await
        }
    }
}

async fn upload(socket: &Path, token: &str, data: Bytes, run: &str) -> Result<Value> {
    let url = format!("/v1/uploads/{}", transfer_id(&data));
    let mut reply = request(
        socket,
        token,
        Request::get(&url).body(Full::new(Bytes::new()))?,
    )
    .await?;
    let mut expected = None;
    loop {
        let offset = reply["offset"].as_u64().context("missing upload offset")? as usize;
        ensure!(
            offset <= data.len() && expected.is_none_or(|n| n == offset),
            "unexpected offset"
        );
        if offset == data.len() {
            ensure!(
                reply["complete"] == true && reply["run_id"] == run,
                "unconfirmed upload"
            );
            return Ok(reply);
        }
        let end = (offset + CHUNK).min(data.len());
        let req = Request::put(&url)
            .header("upload-length", data.len())
            .header("upload-offset", offset)
            .header("content-type", "application/octet-stream")
            .body(Full::new(data.slice(offset..end)))?;
        reply = request(socket, token, req).await?;
        expected = Some(end);
    }
}
