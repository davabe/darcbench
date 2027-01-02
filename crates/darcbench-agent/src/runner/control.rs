//! Optional second terminal for one foreground CLI run.
//!
//! The Linux abstract address is discoverable and carries no authority.
//! Both peers check kernel credentials before any application data. The
//! listener belongs to one handle and cannot start work, signal a PID,
//! inspect another run, or return files, scores or machine details.

use super::{ModuleId, Profile, RunHandle, RunId, RunState};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    future::Future,
    io::{self, Write},
    os::{linux::net::SocketAddrExt, unix::fs::MetadataExt},
    path::Path,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{unix::SocketAddr, UnixListener, UnixStream},
    time::{sleep, timeout},
};

const SCHEMA: &str = "darcbench.live/1";
const STATUS: &[u8] = b"status/1";
const CANCEL: &[u8] = b"cancel/1 ";
const MISMATCH: &[u8] = b"wrong_run";
const FINISHING: &[u8] = b"finishing";

fn address(state: &File) -> io::Result<SocketAddr> {
    let dir = state.metadata()?;
    let uid = rustix::process::geteuid().as_raw();
    if !dir.is_dir() || dir.uid() != uid {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // Use the directory held by the existing state lease, even for paths
    // longer than sun_path. No stale .sock file is left after a hard exit.
    let name = format!("darcbench.cli.1.{uid}.{}.{}", dir.dev(), dir.ino());
    std::os::unix::net::SocketAddr::from_abstract_name(name).map(Into::into)
}

pub(crate) fn bind(state: &File) -> Result<UnixListener> {
    UnixListener::bind_addr(&address(state)?)
        .context("could not reserve local control for this state directory")
}

fn check_peer(socket: &UnixStream) -> io::Result<()> {
    let credentials = socket.peer_cred()?;
    let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
    if credentials.uid() != rustix::process::geteuid().as_raw() {
        return Err(denied());
    }
    // Require a visible PID in our user namespace. A translated overflow
    // UID alone is insufficient to identify a member of this account.
    let pid = credentials.pid().filter(|p| *p > 0).ok_or_else(denied)?;
    let peer = fs::metadata(format!("/proc/{pid}/ns/user"))?;
    let ours = fs::metadata("/proc/self/ns/user")?;
    if (peer.dev(), peer.ino()) != (ours.dev(), ours.ino()) {
        return Err(denied());
    }
    Ok(())
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    schema: String,
    run_id: RunId,
    profile: Profile,
    state: RunState,
    elapsed_ms: u64,
    target_minutes: Option<u64>,
    pass: Option<u32>,
    module: Option<ModuleId>,
    completed_in_pass: u32,
    planned_per_pass: usize,
    cancel_requested: bool,
}

impl Snapshot {
    fn read(handle: &RunHandle) -> Self {
        let current = handle.current_module.read().ok();
        let (pass, completed_in_pass) = handle.progress.read();
        Self {
            schema: SCHEMA.to_owned(),
            run_id: handle.id.clone(),
            profile: handle.profile,
            state: handle.state(),
            elapsed_ms: handle.started.elapsed().as_millis() as u64,
            target_minutes: handle.cycle_target.map(|d| d.as_secs() / 60),
            pass,
            module: current.and_then(|m| m.as_deref().cloned()),
            completed_in_pass,
            planned_per_pass: handle.modules.len(),
            cancel_requested: handle.is_cancelled(),
        }
    }

    fn print(&self, out: &mut impl Write) -> io::Result<()> {
        writeln!(out, "Run        {}  {:?}", self.run_id, self.state)?;
        write!(
            out,
            "Elapsed    {}.{:03} s",
            self.elapsed_ms / 1000,
            self.elapsed_ms % 1000
        )?;
        if let Some(target) = self.target_minutes {
            write!(out, "   Target  {target} min")?;
        }
        writeln!(out, "   Profile  {}", self.profile.as_str())?;
        if let Some(pass) = self.pass {
            writeln!(
                out,
                "Pass       {pass}   {} of {} modules complete",
                self.completed_in_pass, self.planned_per_pass
            )?;
        }
        if let Some(module) = &self.module {
            writeln!(out, "Active     {module}")?;
        }
        if self.cancel_requested {
            writeln!(
                out,
                "Stop requested. Check the final recording after cleanup."
            )?;
        }
        Ok(())
    }
}

// EOF frames a single short command. Never accept a command prefix,
// concatenate requests or echo user input. Clients half-close their writer.
async fn answer(mut socket: UnixStream, handle: &RunHandle) -> io::Result<()> {
    check_peer(&socket)?;
    let mut body = Vec::new();
    (&mut socket).take(64).read_to_end(&mut body).await?;
    if let Some(id) = body.strip_prefix(CANCEL) {
        if id != handle.id.as_str().as_bytes() {
            return socket.write_all(MISMATCH).await;
        }
        if !matches!(
            handle.state(),
            RunState::Running | RunState::Preflight | RunState::Created
        ) {
            return socket.write_all(FINISHING).await;
        }
        handle.cancel();
    } else if body != STATUS {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let raw = serde_json::to_vec(&Snapshot::read(handle))?;
    socket.write_all(&raw).await
}

/// No per-client task, queue of actions, event subscription or file writes.
/// Dropping this future closes both the listener and any pending connection.
pub(crate) async fn watch<T>(
    listener: Option<UnixListener>,
    handle: &RunHandle,
    observe: impl Future<Output = T>,
) -> T {
    let Some(listener) = listener else {
        return observe.await;
    };
    let serve = async {
        loop {
            if let Ok((socket, _)) = listener.accept().await {
                let _ = timeout(Duration::from_millis(500), answer(socket, handle)).await;
            }
            sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        biased;
        result = observe => result,
        never = serve => never,
    }
}

async fn exchange(state: &File, cancel: Option<&RunId>) -> Result<Snapshot> {
    let mut socket = UnixStream::connect_addr(&address(state)?).await.context(
        "no local control connection. Check the state directory and run --local-control",
    )?;
    check_peer(&socket).context("cannot confirm the local agent account")?;
    if let Some(id) = cancel {
        socket.write_all(CANCEL).await?;
        socket.write_all(id.as_str().as_bytes()).await?;
    } else {
        socket.write_all(STATUS).await?;
    }
    socket.shutdown().await?;
    let mut body = Vec::new();
    socket.take(1025).read_to_end(&mut body).await?;
    if body == MISMATCH {
        bail!("the run ID does not match the active CLI run");
    }
    if body == FINISHING {
        bail!("this run is already finishing");
    }
    ensure!(body.len() <= 1024, "invalid local control reply");
    let status: Snapshot = serde_json::from_slice(&body)
        .map_err(|_| anyhow::anyhow!("incomplete or invalid local control reply"))?;
    ensure!(
        status.schema == SCHEMA
            && status.completed_in_pass as usize <= status.planned_per_pass
            && status.pass != Some(0)
            && cancel.is_none_or(|id| *id == status.run_id && status.cancel_requested),
        "inconsistent local control reply"
    );
    Ok(status)
}

pub(crate) async fn request(root: &Path, json: bool, cancel: Option<RunId>) -> Result<i32> {
    let state = crate::artifacts::state_lock(root, false)
        .context("cannot open agent state for local control")?;
    let status = timeout(Duration::from_secs(2), exchange(&state, cancel.as_ref()))
        .await
        .context("local control timed out. Check the run before retrying")??;
    drop(state);
    let mut out = io::stdout().lock();
    if json {
        crate::write_json_line(&mut out, &status, false)?;
    } else {
        status.print(&mut out)?;
    }
    out.flush()?;
    Ok(0)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use darcbench_protocol::ModuleRef;
    use std::sync::Arc;

    fn handle() -> Arc<RunHandle> {
        let module = ModuleRef {
            id: ModuleId::new("cpu.mixed").unwrap(),
            version: "4.0.0".into(),
        };
        RunHandle::with_delivery(
            RunId::try_new().unwrap(),
            Profile::Custom,
            vec![module],
            Some(Duration::from_secs(180)),
            super::super::EventDelivery::LogOnly,
        )
    }

    struct State(File, std::path::PathBuf);
    impl State {
        fn new() -> Self {
            let root = std::env::temp_dir().join(RunId::try_new().unwrap().as_str());
            crate::config::create_private_directory(&root).unwrap();
            Self(File::open(&root).unwrap(), root)
        }
    }
    impl Drop for State {
        fn drop(&mut self) {
            fs::remove_dir(&self.1).unwrap();
        }
    }

    #[tokio::test]
    async fn control_is_scoped_to_one_directory_and_one_log_only_handle() {
        let root = State::new();
        let other = State::new();
        let h = handle();
        let service = bind(&root.0).unwrap();
        assert!(bind(&root.0).is_err());
        assert!(exchange(&other.0, None).await.is_err());
        assert!(h.events_since(None).is_none());
        let task = async {
            let first = exchange(&root.0, None).await.unwrap();
            assert_eq!(first.run_id, h.id);
            assert_eq!(first.target_minutes, Some(3));
            assert_eq!(first.pass, None);
            assert_eq!(first.module, None);
            assert!(!first.cancel_requested);
            h.set_state(RunState::Running);
            h.progress.begin(0);
            h.progress.complete_module();
            assert_eq!(h.summary().progress, 1.);
            assert_eq!(h.progress.read(), (Some(1), 1));
            h.progress.begin(1);
            assert_eq!(h.summary().progress, 0.);
            h.begin_module(h.modules[0].id.clone(), false);
            let wrong = RunId::try_new().unwrap();
            assert!(exchange(&root.0, Some(&wrong)).await.is_err());
            assert!(!h.is_cancelled());
            let next = exchange(&root.0, None).await.unwrap();
            assert_eq!(next.pass, Some(2));
            assert_eq!(next.completed_in_pass, 0);
            assert_eq!(next.module.as_ref(), Some(&h.modules[0].id));
            let mut bytes = Vec::new();
            next.print(&mut bytes).unwrap();
            let text = String::from_utf8(bytes).unwrap();
            assert!(text.contains(h.id.as_str()) && text.contains("cpu.mixed"));
            let ok = exchange(&root.0, Some(&h.id)).await.unwrap();
            assert!(ok.cancel_requested && h.is_cancelled());
            assert!(
                exchange(&root.0, Some(&h.id))
                    .await
                    .unwrap()
                    .cancel_requested
            );
        };
        timeout(Duration::from_secs(8), watch(Some(service), &h, task))
            .await
            .unwrap();
        assert!(h.events_since(None).is_none());
        assert!(exchange(&root.0, None).await.is_err());
        assert!(bind(&root.0).is_ok());
        assert_eq!(fs::read_dir(&root.1).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn invalid_or_stalled_requests_and_late_stops_leave_the_run_alone() {
        let root = State::new();
        let h = handle();
        let service = bind(&root.0).unwrap();
        let task = async {
            let mut bad = UnixStream::connect_addr(&address(&root.0).unwrap())
                .await
                .unwrap();
            bad.write_all(CANCEL).await.unwrap();
            bad.write_all(h.id.as_str().as_bytes()).await.unwrap();
            bad.write_all(STATUS).await.unwrap();
            bad.shutdown().await.unwrap();
            let mut response = Vec::new();
            bad.read_to_end(&mut response).await.unwrap();
            assert_eq!(response, MISMATCH);
            let mut stalled = UnixStream::connect_addr(&address(&root.0).unwrap())
                .await
                .unwrap();
            stalled.write_all(CANCEL).await.unwrap();
            stalled.write_all(h.id.as_str().as_bytes()).await.unwrap();
            // Missing EOF does not authorize cancellation or block the next client.
            let state = exchange(&root.0, None).await.unwrap();
            assert!(!state.cancel_requested && !h.is_cancelled());
            h.set_state(RunState::Finalizing);
            assert!(exchange(&root.0, Some(&h.id)).await.is_err());
            h.set_state(RunState::Completed);
            assert!(exchange(&root.0, Some(&h.id)).await.is_err());
            assert!(!h.is_cancelled());
        };
        timeout(Duration::from_secs(8), watch(Some(service), &h, task))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn closed_or_disabled_control_never_keeps_the_terminal_open() {
        let root = State::new();
        let h = handle();
        assert_eq!(watch(None, &h, async { 7 }).await, 7);
        let listener = bind(&root.0).unwrap();
        let client = UnixStream::connect_addr(&address(&root.0).unwrap())
            .await
            .unwrap();
        assert_eq!(watch(Some(listener), &h, async { 11 }).await, 11);
        drop(client);
        assert!(bind(&root.0).is_ok());
        // A delayed command for the old handle cannot cancel the next one.
        let next = handle();
        watch(Some(bind(&root.0).unwrap()), &next, async {
            assert!(exchange(&root.0, Some(&h.id)).await.is_err());
        })
        .await;
        assert!(!next.is_cancelled());
    }
}
