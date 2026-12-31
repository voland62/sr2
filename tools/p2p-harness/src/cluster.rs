use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sr2_networking::ArenaNetSession;
use sr2_networking::signaling::spawn_signaling_server;
use sr2_protocol::{
    ArenaSnapshot, DEFAULT_ROOM_ID, DEFAULT_SIGNALING_URL, MoveInput, NetConnectionState, PlayerId,
    SignalingStatus, SyncDiagnostics, SyncStatus,
};

use crate::bot::short_id;
use crate::observer::Observer;
use crate::peer::{
    PEER_PROTOCOL_VERSION, PeerCommand, PeerEvent, PeerMetricsSnapshot, PeerRequest, PeerResponse,
    PeerResponsePayload, PeerStatusSnapshot, PeerStdoutLine, build_metrics_snapshot,
    build_status_snapshot, build_tick_snapshot_event, session_event_to_peer_event,
};

const POLL_INTERVAL: Duration = Duration::from_millis(12);
const MAX_FRAME_DT: f32 = 0.1;
const CMD_TIMEOUT: Duration = Duration::from_secs(6);
const SIGNALING_READY_TIMEOUT: Duration = Duration::from_secs(8);
const PEER_READY_TIMEOUT: Duration = Duration::from_secs(8);

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static SIGNAL_HANDLERS_INSTALLED: AtomicBool = AtomicBool::new(false);
static PROCESS_BINARIES: OnceLock<(PathBuf, PathBuf)> = OnceLock::new();

/// Execution mode for scenarios (both use real WebRTC DataChannels).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionMode {
    #[default]
    InProcess,
    Process,
}

impl ExecutionMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "in-process" | "inprocess" | "fast" => Ok(Self::InProcess),
            "process" | "proc" | "multi-process" => Ok(Self::Process),
            other => Err(format!(
                "unknown mode '{other}' (expected: in-process, process)"
            )),
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::InProcess => "in-process",
            Self::Process => "process",
        }
    }
}

#[cfg(unix)]
extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
}

/// Installs graceful `SIGINT`/`SIGTERM` handlers so `Cluster::drop` cleans up child processes.
pub fn install_signal_handlers() {
    if SIGNAL_HANDLERS_INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    #[cfg(unix)]
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_termination_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }
}

pub fn is_interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

/// Ensures `sr2-signaling` is compiled in the same target directory as `sr2-p2p-harness`.
/// Cached per process so `cargo build` executes at most once per runner invocation.
pub fn ensure_process_binaries() -> Result<(PathBuf, PathBuf), String> {
    if let Some(cached) = PROCESS_BINARIES.get() {
        return Ok(cached.clone());
    }

    let harness_exe = std::env::current_exe()
        .map_err(|e| format!("failed to locate current sr2-p2p-harness executable: {e}"))?;
    let exe_dir = harness_exe
        .parent()
        .ok_or_else(|| "sr2-p2p-harness executable has no parent directory".to_string())?;
    let signaling_name = if cfg!(windows) {
        "sr2-signaling.exe"
    } else {
        "sr2-signaling"
    };
    let signaling_exe = exe_dir.join(signaling_name);

    // Determine whether we are running from a release or debug profile directory.
    let is_release = exe_dir
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n == "release");

    // Build sr2-signaling from the current revision so binaries stay in sync.
    let mut cmd = Command::new("cargo");
    cmd.args(["build", "-p", "sr2-networking", "--bin", "sr2-signaling"]);
    if is_release {
        cmd.arg("--release");
    }
    let output = cmd
        .output()
        .map_err(|e| format!("failed to run cargo build for sr2-signaling: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("cargo build sr2-signaling failed:\n{stderr}"));
    }

    if !signaling_exe.exists() {
        return Err(format!(
            "expected signaling binary at {}, but it was not found after build",
            signaling_exe.display()
        ));
    }

    let pair = (harness_exe, signaling_exe);
    let _ = PROCESS_BINARIES.set(pair.clone());
    Ok(pair)
}

/// Latest observed live view of a peer (identical across `in-process` and `process` modes).
#[derive(Debug, Clone)]
pub struct PeerLiveView {
    pub name: String,
    pub pid: Option<u32>,
    pub room_id: String,
    pub local_peer_id: Option<String>,
    pub local_player_id: Option<PlayerId>,
    pub host_player_id: Option<PlayerId>,
    pub is_host: bool,
    pub net_state: NetConnectionState,
    pub net_error: Option<String>,
    pub signaling_status: SignalingStatus,
    pub signaling_error: Option<String>,
    pub peer_count: usize,
    pub connected_player_ids: BTreeSet<PlayerId>,
    pub sync_ok: bool,
    pub sync_status: SyncStatus,
    pub sync_diagnostics: SyncDiagnostics,
    pub synced_from_host: bool,
    pub tick: u64,
    pub latest_snapshot: Option<ArenaSnapshot>,
    pub paused: bool,
    pub killed_or_exited: bool,
}

impl PeerLiveView {
    fn new(name: &str, pid: Option<u32>) -> Self {
        Self {
            name: name.to_string(),
            pid,
            room_id: DEFAULT_ROOM_ID.to_string(),
            local_peer_id: None,
            local_player_id: None,
            host_player_id: None,
            is_host: true,
            net_state: NetConnectionState::Solo,
            net_error: None,
            signaling_status: SignalingStatus::Offline,
            signaling_error: None,
            peer_count: 0,
            connected_player_ids: BTreeSet::new(),
            sync_ok: false,
            sync_status: SyncStatus::Unknown,
            sync_diagnostics: SyncDiagnostics::default(),
            synced_from_host: false,
            tick: 0,
            latest_snapshot: None,
            paused: false,
            killed_or_exited: false,
        }
    }

    fn apply_event(&mut self, ev: &PeerEvent) {
        match ev {
            PeerEvent::Ready { pid, .. } => {
                self.pid = Some(*pid);
            }
            PeerEvent::TickSnapshot {
                room_id,
                local_peer_id,
                local_player_id,
                host_player_id,
                is_host,
                net_state,
                signaling_status,
                signaling_error,
                peer_count,
                connected_player_ids,
                sync_ok,
                sync_status,
                sync_diagnostics,
                synced_from_host,
                snapshot,
                ..
            } => {
                self.room_id = room_id.clone();
                if local_peer_id.is_some() {
                    self.local_peer_id = local_peer_id.clone();
                }
                self.local_player_id = *local_player_id;
                self.host_player_id = *host_player_id;
                self.is_host = *is_host;
                self.net_state = *net_state;
                self.signaling_status = *signaling_status;
                self.signaling_error = signaling_error.clone();
                self.peer_count = *peer_count;
                self.connected_player_ids = connected_player_ids.iter().copied().collect();
                self.sync_ok = *sync_ok;
                self.sync_status = *sync_status;
                self.sync_diagnostics = sync_diagnostics.clone();
                self.synced_from_host = *synced_from_host;
                self.tick = snapshot.tick;
                self.latest_snapshot = Some(snapshot.clone());
            }
            PeerEvent::LocalAssigned {
                peer_id, player_id, ..
            } => {
                if peer_id.is_some() {
                    self.local_peer_id = peer_id.clone();
                }
                self.local_player_id = Some(*player_id);
                self.net_state = NetConnectionState::Connected;
            }
            PeerEvent::PeerConnected { player_id, .. } => {
                self.connected_player_ids.insert(*player_id);
                self.peer_count = self.connected_player_ids.len();
            }
            PeerEvent::PeerDisconnected { player_id, .. } => {
                self.connected_player_ids.remove(player_id);
                self.peer_count = self.connected_player_ids.len();
            }
            PeerEvent::PlayerLeftReceived { player_id, .. } => {
                self.connected_player_ids.remove(player_id);
                self.peer_count = self.connected_player_ids.len();
            }
            PeerEvent::HostChanged { current, .. } => {
                self.host_player_id = *current;
                self.is_host = self.local_player_id.is_some() && self.local_player_id == *current;
            }
            PeerEvent::StateHashCheckReceived { status_after, .. }
            | PeerEvent::StateHashCheckResolved { status_after, .. } => {
                self.sync_status = *status_after;
                self.sync_ok = *status_after == SyncStatus::Synced;
            }
            PeerEvent::SignalingStatusChanged { status, error, .. } => {
                self.signaling_status = *status;
                self.signaling_error = error.clone();
            }
            PeerEvent::NetError { error, .. } => {
                self.net_state = NetConnectionState::Error;
                self.net_error = Some(error.clone());
            }
            _ => {}
        }
    }

    pub fn players_map(&self) -> BTreeMap<PlayerId, sr2_protocol::PlayerCubeState> {
        self.latest_snapshot
            .as_ref()
            .map(|s| s.players.iter().map(|p| (p.id, p.clone())).collect())
            .unwrap_or_default()
    }
}

enum SignalingBackend {
    InProcess {
        url: String,
    },
    Process {
        url: String,
        child: Option<Child>,
        stderr_tail: Arc<Mutex<Vec<String>>>,
    },
}

impl SignalingBackend {
    fn start(mode: ExecutionMode, signaling_exe: Option<&Path>) -> Result<Self, String> {
        match mode {
            ExecutionMode::InProcess => {
                let addr = spawn_signaling_server("127.0.0.1:0")
                    .map_err(|e| format!("failed to spawn in-process signaling server: {e}"))?;
                Ok(Self::InProcess {
                    url: format!("ws://{addr}"),
                })
            }
            ExecutionMode::Process => {
                let exe = signaling_exe.ok_or_else(|| {
                    "missing sr2-signaling binary path for process mode".to_string()
                })?;
                let mut child = Command::new(exe)
                    .arg("127.0.0.1:0")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| {
                        format!("failed to spawn sr2-signaling ({}): {e}", exe.display())
                    })?;

                let stdout = child
                    .stdout
                    .take()
                    .ok_or_else(|| "failed to capture sr2-signaling stdout".to_string())?;
                let stderr = child
                    .stderr
                    .take()
                    .ok_or_else(|| "failed to capture sr2-signaling stderr".to_string())?;

                let stderr_tail = Arc::new(Mutex::new(Vec::<String>::new()));
                let stderr_tail_clone = Arc::clone(&stderr_tail);
                thread::Builder::new()
                    .name("signaling-stderr".to_string())
                    .spawn(move || {
                        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                            if let Ok(mut guard) = stderr_tail_clone.lock() {
                                if guard.len() >= 64 {
                                    guard.remove(0);
                                }
                                guard.push(line);
                            }
                        }
                    })
                    .ok();

                let (url_tx, url_rx) = mpsc::channel::<String>();
                thread::Builder::new()
                    .name("signaling-stdout".to_string())
                    .spawn(move || {
                        let mut sent = false;
                        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                            if !sent && let Some(idx) = line.find("ws://") {
                                let tail = &line[idx..];
                                let raw_url = tail.split_whitespace().next().unwrap_or("");
                                let base = raw_url
                                    .strip_suffix("/<room_id>")
                                    .unwrap_or(raw_url)
                                    .trim_end_matches('/');
                                if !base.is_empty() {
                                    let _ = url_tx.send(base.to_string());
                                    sent = true;
                                }
                            }
                        }
                    })
                    .ok();

                let url = match url_rx.recv_timeout(SIGNALING_READY_TIMEOUT) {
                    Ok(url) => url,
                    Err(_) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        let err_lines = stderr_tail
                            .lock()
                            .map(|g| g.join("\n"))
                            .unwrap_or_default();
                        return Err(format!(
                            "sr2-signaling did not report listening address within {}s (stderr: {err_lines})",
                            SIGNALING_READY_TIMEOUT.as_secs()
                        ));
                    }
                };

                Ok(Self::Process {
                    url,
                    child: Some(child),
                    stderr_tail,
                })
            }
        }
    }

    fn url(&self) -> &str {
        match self {
            Self::InProcess { url } | Self::Process { url, .. } => url,
        }
    }

    fn kill(&mut self) -> Result<(), String> {
        match self {
            Self::InProcess { .. } => {
                Err("cannot kill signaling server in in-process mode (use --mode process)".into())
            }
            Self::Process { child, .. } => {
                if let Some(mut c) = child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                Ok(())
            }
        }
    }
}

impl Drop for SignalingBackend {
    fn drop(&mut self) {
        if let Self::Process { child, .. } = self
            && let Some(mut c) = child.take()
        {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct InProcessPeer {
    session: ArenaNetSession,
    current_input: MoveInput,
    last_step: Instant,
    paused: bool,
    ticks_executed: u64,
}

struct ProcessPeer {
    child: Child,
    stdin: Option<ChildStdin>,
    resp_rx: mpsc::Receiver<PeerResponse>,
    event_rx: mpsc::Receiver<PeerEvent>,
    stderr_tail: Arc<Mutex<Vec<String>>>,
    next_req_id: u64,
}

impl ProcessPeer {
    fn spawn(
        harness_exe: &Path,
        name: &str,
        tick_rate_hz: u32,
        allow_fault_injection: bool,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(harness_exe);
        cmd.args([
            "peer",
            "--name",
            name,
            "--tick-rate",
            &tick_rate_hz.to_string(),
        ]);
        if allow_fault_injection {
            cmd.arg("--allow-fault-injection");
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to spawn peer '{name}': {e}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("failed to capture stdin for peer '{name}'"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("failed to capture stdout for peer '{name}'"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| format!("failed to capture stderr for peer '{name}'"))?;

        let stderr_tail = Arc::new(Mutex::new(Vec::<String>::new()));
        let stderr_tail_clone = Arc::clone(&stderr_tail);
        let err_name = name.to_string();
        thread::Builder::new()
            .name(format!("peer-stderr-{err_name}"))
            .spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if let Ok(mut guard) = stderr_tail_clone.lock() {
                        if guard.len() >= 64 {
                            guard.remove(0);
                        }
                        guard.push(line);
                    }
                }
            })
            .ok();

        let (resp_tx, resp_rx) = mpsc::channel::<PeerResponse>();
        let (event_tx, event_rx) = mpsc::channel::<PeerEvent>();
        let out_name = name.to_string();
        let stderr_parse_clone = Arc::clone(&stderr_tail);
        thread::Builder::new()
            .name(format!("peer-stdout-{out_name}"))
            .spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<PeerStdoutLine>(trimmed) {
                        Ok(PeerStdoutLine::Response(r)) => {
                            if resp_tx.send(r).is_err() {
                                break;
                            }
                        }
                        Ok(PeerStdoutLine::Event(ev)) => {
                            if event_tx.send(ev).is_err() {
                                break;
                            }
                        }
                        Err(err) => {
                            if let Ok(mut guard) = stderr_parse_clone.lock() {
                                guard.push(format!("unparseable stdout JSONL: {err} | {trimmed}"));
                            }
                        }
                    }
                }
            })
            .ok();

        // Wait for initial `PeerEvent::Ready`.
        let mut peer = Self {
            child,
            stdin: Some(stdin),
            resp_rx,
            event_rx,
            stderr_tail,
            next_req_id: 1,
        };

        match peer.event_rx.recv_timeout(PEER_READY_TIMEOUT) {
            Ok(PeerEvent::Ready { .. }) => Ok(peer),
            Ok(other) => {
                // Keep functioning if another event arrived unexpectedly, though Ready is always first.
                let _ = other;
                Ok(peer)
            }
            Err(_) => {
                let diag = peer.stderr_summary();
                let _ = peer.kill_and_wait();
                Err(format!(
                    "peer '{name}' did not emit Ready within {}s (stderr: {diag})",
                    PEER_READY_TIMEOUT.as_secs()
                ))
            }
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn stderr_summary(&self) -> String {
        self.stderr_tail
            .lock()
            .map(|g| g.join(" | "))
            .unwrap_or_default()
    }

    fn send_command(&mut self, command: PeerCommand) -> Result<PeerResponse, String> {
        let req_id = self.next_req_id;
        self.next_req_id += 1;

        let req = PeerRequest {
            version: PEER_PROTOCOL_VERSION,
            req_id,
            command,
        };
        let line = serde_json::to_string(&req)
            .map_err(|e| format!("failed to serialize peer command: {e}"))?;
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "peer stdin already closed".to_string())?;
        writeln!(stdin, "{line}")
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("failed to write command to peer stdin: {e}"))?;

        let deadline = Instant::now() + CMD_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "timed out waiting for peer response req_id={req_id} (stderr: {})",
                    self.stderr_summary()
                ));
            }
            match self.resp_rx.recv_timeout(remaining) {
                Ok(resp) if resp.req_id == req_id => {
                    if !resp.ok {
                        return Err(resp
                            .error
                            .unwrap_or_else(|| format!("peer returned ok=false for req_id={req_id}")));
                    }
                    return Ok(resp);
                }
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "timed out waiting for peer response req_id={req_id} (stderr: {})",
                        self.stderr_summary()
                    ));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!(
                        "peer stdout closed before response req_id={req_id} (stderr: {})",
                        self.stderr_summary()
                    ));
                }
            }
        }
    }

    fn kill_and_wait(&mut self) -> Result<(), String> {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        Ok(())
    }

    fn check_exited(&mut self) -> Option<String> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(format!(
                "exited unexpectedly with {status} (stderr: {})",
                self.stderr_summary()
            )),
            Ok(None) => None,
            Err(err) => Some(format!("try_wait failed: {err}")),
        }
    }
}

impl Drop for ProcessPeer {
    fn drop(&mut self) {
        let _ = self.kill_and_wait();
    }
}

enum PeerBackend {
    InProcess(InProcessPeer),
    Process(ProcessPeer),
}

struct ManagedPeer {
    backend: PeerBackend,
    view: PeerLiveView,
}

/// Unified cluster orchestrator supporting both `in-process` and independent OS `process` modes.
pub struct Cluster {
    mode: ExecutionMode,
    tick_rate_hz: u32,
    start: Instant,
    harness_exe: Option<PathBuf>,
    signaling: SignalingBackend,
    peers: BTreeMap<String, ManagedPeer>,
    observer: Observer,
}

impl Cluster {
    pub fn new(
        mode: ExecutionMode,
        tick_rate_hz: u32,
        run_dir: Option<PathBuf>,
    ) -> Result<Self, String> {
        install_signal_handlers();

        let (harness_exe, signaling_exe) = match mode {
            ExecutionMode::InProcess => (None, None),
            ExecutionMode::Process => {
                let (h, s) = ensure_process_binaries()?;
                (Some(h), Some(s))
            }
        };

        let signaling = SignalingBackend::start(mode, signaling_exe.as_deref())?;
        let mut observer = Observer::new(run_dir)?;
        observer.record_timeline(
            0,
            "cluster_started",
            None,
            None,
            serde_json::json!({
                "mode": mode.name(),
                "tick_rate_hz": tick_rate_hz,
                "signaling_url": signaling.url(),
            }),
        );

        Ok(Self {
            mode,
            tick_rate_hz,
            start: Instant::now(),
            harness_exe,
            signaling,
            peers: BTreeMap::new(),
            observer,
        })
    }

    pub fn mode(&self) -> ExecutionMode {
        self.mode
    }

    pub fn signaling_url(&self) -> &str {
        self.signaling.url()
    }

    pub fn wall_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    pub fn observer(&self) -> &Observer {
        &self.observer
    }

    pub fn observer_mut(&mut self) -> &mut Observer {
        &mut self.observer
    }

    pub fn mark_phase(&mut self, label: impl Into<String>) {
        let ticks: BTreeMap<String, u64> = self
            .peers
            .iter()
            .map(|(k, p)| (k.clone(), p.view.tick))
            .collect();
        let wall_ms = self.wall_ms();
        self.observer.mark_phase(label, wall_ms, ticks);
    }

    pub fn spawn_peer(&mut self, name: &str) -> Result<(), String> {
        self.spawn_peer_inner(name, false)
    }

    pub fn spawn_peer_with_fault_injection(&mut self, name: &str) -> Result<(), String> {
        self.spawn_peer_inner(name, true)
    }

    fn spawn_peer_inner(&mut self, name: &str, allow_fault_injection: bool) -> Result<(), String> {
        if self.peers.contains_key(name) {
            return Err(format!("peer '{name}' already exists in cluster"));
        }
        let wall_ms = self.wall_ms();
        let managed = match self.mode {
            ExecutionMode::InProcess => {
                let session = ArenaNetSession::new_solo(
                    self.tick_rate_hz,
                    DEFAULT_ROOM_ID,
                    DEFAULT_SIGNALING_URL,
                );
                let mut view = PeerLiveView::new(name, None);
                view.latest_snapshot = Some(session.sim().to_snapshot());
                ManagedPeer {
                    backend: PeerBackend::InProcess(InProcessPeer {
                        session,
                        current_input: MoveInput {
                            world_relative: true,
                            ..MoveInput::default()
                        },
                        last_step: Instant::now(),
                        paused: false,
                        ticks_executed: 0,
                    }),
                    view,
                }
            }
            ExecutionMode::Process => {
                let exe = self
                    .harness_exe
                    .as_deref()
                    .ok_or_else(|| "missing harness binary path".to_string())?;
                let proc_peer =
                    ProcessPeer::spawn(exe, name, self.tick_rate_hz, allow_fault_injection)?;
                let pid = proc_peer.pid();
                ManagedPeer {
                    backend: PeerBackend::Process(proc_peer),
                    view: PeerLiveView::new(name, Some(pid)),
                }
            }
        };

        let pid = managed.view.pid;
        self.peers.insert(name.to_string(), managed);
        self.observer.record_timeline(
            wall_ms,
            "peer_spawned",
            Some(name),
            Some(0),
            serde_json::json!({ "pid": pid, "allow_fault_injection": allow_fault_injection }),
        );
        Ok(())
    }

    pub fn join_peer(&mut self, name: &str, room: &str) -> Result<(), String> {
        let sig_url = self.signaling.url().to_string();
        self.join_peer_with_signaling(name, room, &sig_url)
    }

    pub fn join_peer_with_signaling(
        &mut self,
        name: &str,
        room: &str,
        signaling_url: &str,
    ) -> Result<(), String> {
        let wall_ms = self.wall_ms();
        let peer = self
            .peers
            .get_mut(name)
            .ok_or_else(|| format!("unknown peer '{name}'"))?;
        let tick = match &mut peer.backend {
            PeerBackend::InProcess(p) => {
                p.current_input = MoveInput {
                    world_relative: true,
                    ..MoveInput::default()
                };
                p.session.join_room(room, signaling_url);
                p.last_step = Instant::now();
                peer.view.room_id = room.to_string();
                peer.view.net_state = p.session.net_state();
                peer.view.local_player_id = None;
                peer.view.connected_player_ids.clear();
                peer.view.peer_count = 0;
                p.session.sim().tick
            }
            PeerBackend::Process(p) => {
                let resp = p.send_command(PeerCommand::Join {
                    room: room.to_string(),
                    signaling: signaling_url.to_string(),
                })?;
                peer.view.room_id = room.to_string();
                peer.view.net_state = NetConnectionState::Connecting;
                peer.view.local_player_id = None;
                peer.view.connected_player_ids.clear();
                peer.view.peer_count = 0;
                resp.tick
            }
        };
        self.observer.record_timeline(
            wall_ms,
            "cmd_join",
            Some(name),
            Some(tick),
            serde_json::json!({ "room": room, "signaling": signaling_url }),
        );
        Ok(())
    }

    pub fn spawn_and_join(&mut self, names: &[&str], room: &str) -> Result<(), String> {
        for &name in names {
            self.spawn_peer(name)?;
            self.join_peer(name, room)?;
        }
        Ok(())
    }

    pub fn leave_peer(&mut self, name: &str) -> Result<(), String> {
        let wall_ms = self.wall_ms();
        let peer = self
            .peers
            .get_mut(name)
            .ok_or_else(|| format!("unknown peer '{name}'"))?;
        let tick = match &mut peer.backend {
            PeerBackend::InProcess(p) => {
                p.session.leave_room();
                peer.view.net_state = NetConnectionState::Solo;
                peer.view.connected_player_ids.clear();
                peer.view.peer_count = 0;
                p.session.sim().tick
            }
            PeerBackend::Process(p) => {
                let resp = p.send_command(PeerCommand::Leave)?;
                peer.view.net_state = NetConnectionState::Solo;
                peer.view.connected_player_ids.clear();
                peer.view.peer_count = 0;
                resp.tick
            }
        };
        self.observer.record_timeline(
            wall_ms,
            "cmd_leave",
            Some(name),
            Some(tick),
            serde_json::json!({}),
        );
        Ok(())
    }

    /// Gracefully shuts down and removes a peer from the cluster (after optional `leave_peer`).
    pub fn shutdown_peer(&mut self, name: &str) -> Result<(), String> {
        let wall_ms = self.wall_ms();
        let Some(managed) = self.peers.remove(name) else {
            return Err(format!("unknown peer '{name}'"));
        };
        let tick = managed.view.tick;
        if let PeerBackend::Process(mut p) = managed.backend {
            let _ = p.send_command(PeerCommand::Shutdown);
            let _ = p.child.wait();
        }
        self.observer.record_timeline(
            wall_ms,
            "peer_shutdown",
            Some(name),
            Some(tick),
            serde_json::json!({}),
        );
        Ok(())
    }

    /// Abruptly kills a peer (`SIGKILL` in process mode, drop without `leave` in in-process mode).
    pub fn kill_peer(&mut self, name: &str) -> Result<(), String> {
        let wall_ms = self.wall_ms();
        let Some(mut managed) = self.peers.remove(name) else {
            return Err(format!("unknown peer '{name}'"));
        };
        let pid = managed.view.pid;
        let player_id = managed.view.local_player_id;
        let was_host = managed.view.is_host;
        let tick = managed.view.tick;
        if let PeerBackend::Process(ref mut p) = managed.backend {
            let _ = p.kill_and_wait();
        }
        drop(managed);
        self.observer.record_timeline(
            wall_ms,
            "peer_killed",
            Some(name),
            Some(tick),
            serde_json::json!({
                "pid": pid,
                "player_id": player_id,
                "was_host": was_host,
                "signal": if self.mode == ExecutionMode::Process { "SIGKILL" } else { "in_process_drop" },
            }),
        );
        Ok(())
    }

    pub fn kill_signaling(&mut self) -> Result<(), String> {
        let wall_ms = self.wall_ms();
        self.signaling.kill()?;
        self.observer.record_timeline(
            wall_ms,
            "signaling_killed",
            None,
            None,
            serde_json::json!({}),
        );
        Ok(())
    }

    pub fn set_input(&mut self, name: &str, input: MoveInput) -> Result<(), String> {
        let wall_ms = self.wall_ms();
        let peer = self
            .peers
            .get_mut(name)
            .ok_or_else(|| format!("unknown peer '{name}'"))?;
        let tick = match &mut peer.backend {
            PeerBackend::InProcess(p) => {
                p.current_input = input;
                p.session.set_local_input(input, 0.0);
                p.session.sim().tick
            }
            PeerBackend::Process(p) => p.send_command(PeerCommand::Input { input })?.tick,
        };
        self.observer.record_timeline(
            wall_ms,
            "cmd_input",
            Some(name),
            Some(tick),
            serde_json::json!({ "input": input }),
        );
        Ok(())
    }

    pub fn move_to(&mut self, name: &str, x: f32, z: f32) -> Result<(), String> {
        let wall_ms = self.wall_ms();
        let peer = self
            .peers
            .get_mut(name)
            .ok_or_else(|| format!("unknown peer '{name}'"))?;
        let tick = match &mut peer.backend {
            PeerBackend::InProcess(p) => {
                p.current_input = MoveInput {
                    world_relative: true,
                    ..MoveInput::default()
                };
                p.session.issue_local_move_order(x, z);
                p.session.sim().tick
            }
            PeerBackend::Process(p) => p.send_command(PeerCommand::MoveTo { x, z })?.tick,
        };
        self.observer.record_timeline(
            wall_ms,
            "cmd_move_to",
            Some(name),
            Some(tick),
            serde_json::json!({ "target": [x, z] }),
        );
        Ok(())
    }

    pub fn stop_peer(&mut self, name: &str, world_relative: bool) -> Result<(), String> {
        let wall_ms = self.wall_ms();
        let peer = self
            .peers
            .get_mut(name)
            .ok_or_else(|| format!("unknown peer '{name}'"))?;
        let tick = match &mut peer.backend {
            PeerBackend::InProcess(p) => {
                p.current_input = MoveInput {
                    forward: 0,
                    strafe: 0,
                    turn: 0,
                    world_relative,
                    aim_yaw_q: None,
                };
                p.session.set_local_input(p.current_input, 0.0);
                p.session.sim().tick
            }
            PeerBackend::Process(p) => p.send_command(PeerCommand::Stop { world_relative })?.tick,
        };
        self.observer.record_timeline(
            wall_ms,
            "cmd_stop",
            Some(name),
            Some(tick),
            serde_json::json!({ "world_relative": world_relative }),
        );
        Ok(())
    }

    #[allow(dead_code)]
    pub fn pause_peer(&mut self, name: &str) -> Result<(), String> {
        let wall_ms = self.wall_ms();
        let peer = self
            .peers
            .get_mut(name)
            .ok_or_else(|| format!("unknown peer '{name}'"))?;
        let tick = match &mut peer.backend {
            PeerBackend::InProcess(p) => {
                p.paused = true;
                peer.view.paused = true;
                p.session.sim().tick
            }
            PeerBackend::Process(p) => {
                let resp = p.send_command(PeerCommand::Pause)?;
                peer.view.paused = true;
                resp.tick
            }
        };
        self.observer.record_timeline(
            wall_ms,
            "cmd_pause",
            Some(name),
            Some(tick),
            serde_json::json!({}),
        );
        Ok(())
    }

    #[allow(dead_code)]
    pub fn resume_peer(&mut self, name: &str) -> Result<(), String> {
        let wall_ms = self.wall_ms();
        let peer = self
            .peers
            .get_mut(name)
            .ok_or_else(|| format!("unknown peer '{name}'"))?;
        let tick = match &mut peer.backend {
            PeerBackend::InProcess(p) => {
                p.paused = false;
                p.last_step = Instant::now();
                peer.view.paused = false;
                p.session.sim().tick
            }
            PeerBackend::Process(p) => {
                let resp = p.send_command(PeerCommand::Resume)?;
                peer.view.paused = false;
                resp.tick
            }
        };
        self.observer.record_timeline(
            wall_ms,
            "cmd_resume",
            Some(name),
            Some(tick),
            serde_json::json!({}),
        );
        Ok(())
    }

    #[allow(dead_code)]
    pub fn query_snapshot(&mut self, name: &str) -> Result<ArenaSnapshot, String> {
        let peer = self
            .peers
            .get_mut(name)
            .ok_or_else(|| format!("unknown peer '{name}'"))?;
        match &mut peer.backend {
            PeerBackend::InProcess(p) => Ok(p.session.sim().to_snapshot()),
            PeerBackend::Process(p) => {
                let resp = p.send_command(PeerCommand::Snapshot)?;
                match resp.payload {
                    Some(PeerResponsePayload::Snapshot { snapshot, .. }) => Ok(snapshot),
                    _ => Err(format!("peer '{name}' returned invalid snapshot payload")),
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn query_status(&mut self, name: &str) -> Result<PeerStatusSnapshot, String> {
        let peer = self
            .peers
            .get_mut(name)
            .ok_or_else(|| format!("unknown peer '{name}'"))?;
        match &mut peer.backend {
            PeerBackend::InProcess(p) => Ok(build_status_snapshot(name, p.paused, &p.session)),
            PeerBackend::Process(p) => {
                let resp = p.send_command(PeerCommand::Status)?;
                match resp.payload {
                    Some(PeerResponsePayload::Status(s)) => Ok(s),
                    _ => Err(format!("peer '{name}' returned invalid status payload")),
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn query_metrics(&mut self, name: &str) -> Result<PeerMetricsSnapshot, String> {
        let wall_ms = self.wall_ms();
        let peer = self
            .peers
            .get_mut(name)
            .ok_or_else(|| format!("unknown peer '{name}'"))?;
        match &mut peer.backend {
            PeerBackend::InProcess(p) => Ok(build_metrics_snapshot(
                &p.session,
                p.ticks_executed,
                wall_ms,
                p.paused,
            )),
            PeerBackend::Process(p) => {
                let resp = p.send_command(PeerCommand::Metrics)?;
                match resp.payload {
                    Some(PeerResponsePayload::Metrics(m)) => Ok(m),
                    _ => Err(format!("peer '{name}' returned invalid metrics payload")),
                }
            }
        }
    }

    /// Injects a test-only local position delta on `name` for `target_player` (STATE-13).
    /// Returns the peer's simulation tick at the time the injection was applied.
    pub fn inject_position_delta(
        &mut self,
        name: &str,
        target_player: PlayerId,
        dx: f32,
        dz: f32,
    ) -> Result<u64, String> {
        let wall_ms = self.wall_ms();
        let peer = self
            .peers
            .get_mut(name)
            .ok_or_else(|| format!("unknown peer '{name}'"))?;
        let tick = match &mut peer.backend {
            PeerBackend::InProcess(p) => {
                if !p.session.test_inject_position_delta(target_player, dx, dz) {
                    return Err(format!(
                        "target player {target_player} not found on peer '{name}'"
                    ));
                }
                p.session.sim().tick
            }
            PeerBackend::Process(p) => {
                p.send_command(PeerCommand::InjectPositionDelta {
                    target_player,
                    dx,
                    dz,
                })?
                .tick
            }
        };
        self.observer.record_timeline(
            wall_ms,
            "cmd_inject_position_delta",
            Some(name),
            Some(tick),
            serde_json::json!({ "target_player": target_player, "dx": dx, "dz": dz }),
        );
        Ok(tick)
    }

    pub fn peer_view(&self, name: &str) -> Result<&PeerLiveView, String> {
        self.peers
            .get(name)
            .map(|m| &m.view)
            .ok_or_else(|| format!("unknown peer '{name}'"))
    }

    pub fn active_peer_names(&self) -> Vec<String> {
        self.peers.keys().cloned().collect()
    }

    /// Finds the logical name of the peer currently reporting `is_host == true` among `names`.
    pub fn current_host_name(&self, names: &[&str]) -> Result<(String, PlayerId), String> {
        let mut hosts = Vec::new();
        for &name in names {
            let v = self.peer_view(name)?;
            if v.is_host
                && let Some(pid) = v.local_player_id
            {
                hosts.push((name.to_string(), pid));
            }
        }
        if hosts.len() != 1 {
            return Err(format!("expected exactly 1 host among {names:?}, found {hosts:?}"));
        }
        Ok(hosts.remove(0))
    }

    /// Steps in-process peers or drains events from OS child peers, forwarding everything to `Observer`.
    pub fn poll_once(&mut self) -> Result<(), String> {
        if is_interrupted() {
            return Err("interrupted by signal (SIGINT/SIGTERM)".to_string());
        }

        let host_wall_ms = self.wall_ms();
        let names: Vec<String> = self.peers.keys().cloned().collect();

        for name in names {
            let mut emitted: Vec<PeerEvent> = Vec::new();
            let mut unexpected_exit: Option<String> = None;

            if let Some(managed) = self.peers.get_mut(&name) {
                match &mut managed.backend {
                    PeerBackend::InProcess(p) => {
                        let now = Instant::now();
                        let dt = now.duration_since(p.last_step).as_secs_f32().min(MAX_FRAME_DT);
                        p.last_step = now;
                        if !p.paused {
                            let (_, events) = p.session.poll_network_observed();
                            let tick = p.session.sim().tick;
                            for ev in events {
                                emitted.push(session_event_to_peer_event(ev, host_wall_ms, tick));
                            }

                            p.session.set_local_input(p.current_input, dt);

                            let mut step_evs = Vec::new();
                            let ticks_exec = &mut p.ticks_executed;
                            p.session.step_fixed_observed(dt, MAX_FRAME_DT, |sess, evs| {
                                *ticks_exec += 1;
                                for ev in evs {
                                    step_evs.push(session_event_to_peer_event(
                                        ev,
                                        host_wall_ms,
                                        sess.sim().tick,
                                    ));
                                }
                                step_evs.push(build_tick_snapshot_event(sess, host_wall_ms));
                            });
                            emitted.extend(step_evs);
                        }
                    }
                    PeerBackend::Process(p) => {
                        while let Ok(ev) = p.event_rx.try_recv() {
                            emitted.push(ev);
                        }
                        if let Some(reason) = p.check_exited() {
                            managed.view.killed_or_exited = true;
                            unexpected_exit = Some(reason);
                        }
                    }
                }

                for ev in &emitted {
                    managed.view.apply_event(ev);
                }
            }

            for ev in &emitted {
                self.observer.record_peer_event(&name, host_wall_ms, ev);
            }

            if let Some(reason) = unexpected_exit {
                return Err(format!("peer '{name}' {reason}"));
            }
        }

        Ok(())
    }

    /// Runs `poll_once` in a loop until `pred` returns `Ok(Some(v))` or `timeout` elapses.
    pub fn wait_until<T>(
        &mut self,
        timeout: Duration,
        mut pred: impl FnMut(&Self) -> Result<Option<T>, String>,
    ) -> Result<T, String> {
        let deadline = Instant::now() + timeout;
        let mut last_err = String::from("condition never became true");

        while Instant::now() < deadline {
            self.poll_once()?;
            match pred(self) {
                Ok(Some(val)) => return Ok(val),
                Ok(None) => {}
                Err(e) => last_err = e,
            }
            thread::sleep(POLL_INTERVAL);
        }

        Err(format!(
            "timed out after {:.2}s: {last_err}",
            timeout.as_secs_f32()
        ))
    }

    /// Advances until EVERY peer in `names` progresses by at least `delta_ticks` from its
    /// starting tick, failing explicitly on timeout or network error.
    pub fn wait_ticks_all(
        &mut self,
        names: &[&str],
        delta_ticks: u64,
        timeout: Duration,
    ) -> Result<(), String> {
        let mut initial_ticks: Vec<(String, u64)> = Vec::with_capacity(names.len());
        for &name in names {
            let v = self.peer_view(name)?;
            initial_ticks.push((name.to_string(), v.tick));
        }
        let min_init = initial_ticks.iter().map(|(_, t)| *t).min().unwrap_or(0);
        let max_init = initial_ticks.iter().map(|(_, t)| *t).max().unwrap_or(0);
        let align_common_target = max_init.saturating_sub(min_init) <= 4;

        let mut targets: BTreeMap<String, u64> = BTreeMap::new();
        for (name, tick) in initial_ticks {
            let base = if align_common_target { max_init } else { tick };
            targets.insert(name, base + delta_ticks);
        }

        self.wait_until(timeout, |cluster| {
            let mut lagging = Vec::new();
            for (name, &target) in &targets {
                let v = cluster.peer_view(name)?;
                if let Some(err) = &v.net_error {
                    return Err(format!("peer '{name}' net_error: {err}"));
                }
                if v.tick < target {
                    lagging.push(format!("{name}: {}/{target}", v.tick));
                }
            }
            if lagging.is_empty() {
                Ok(Some(()))
            } else {
                Err(format!("waiting for ticks: {}", lagging.join(", ")))
            }
        })
    }

    /// Waits for `required_ticks` distinct advancing simulation ticks across ALL peers in `names`
    /// where `pred(cluster)` succeeds on every tick (never counting repeated polls of the same tick).
    pub fn wait_steady_ticks<T>(
        &mut self,
        names: &[&str],
        required_ticks: u64,
        timeout: Duration,
        mut pred: impl FnMut(&Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let deadline = Instant::now() + timeout;
        let mut last_counted_tick: BTreeMap<String, u64> = BTreeMap::new();
        for &name in names {
            let v = self.peer_view(name)?;
            last_counted_tick.insert(name.to_string(), v.tick);
        }

        let mut steady_ticks = 0u64;
        let mut last_err = String::from("waiting for steady state");

        while Instant::now() < deadline {
            self.poll_once()?;

            match pred(self) {
                Ok(val) => {
                    let all_advanced = names.iter().all(|&name| {
                        self.peer_view(name).is_ok_and(|v| {
                            v.tick > *last_counted_tick.get(name).unwrap_or(&0)
                        })
                    });
                    if all_advanced {
                        for &name in names {
                            if let Ok(v) = self.peer_view(name) {
                                last_counted_tick.insert(name.to_string(), v.tick);
                            }
                        }
                        steady_ticks += 1;
                        if steady_ticks >= required_ticks {
                            return Ok(val);
                        }
                    }
                }
                Err(err) => {
                    steady_ticks = 0;
                    last_err = err;
                    for &name in names {
                        if let Ok(v) = self.peer_view(name) {
                            last_counted_tick.insert(name.to_string(), v.tick);
                        }
                    }
                }
            }

            thread::sleep(POLL_INTERVAL);
        }

        Err(format!(
            "steady-tick timeout ({:.2}s, held {steady_ticks}/{required_ticks} ticks): {last_err}",
            timeout.as_secs_f32()
        ))
    }

    /// Runs for `duration` while calling `on_step` each poll cycle (e.g. updating `--walk` input).
    pub fn run_for_duration(
        &mut self,
        duration: Duration,
        mut on_step: impl FnMut(&mut Self, Duration) -> Result<(), String>,
    ) -> Result<(), String> {
        let phase_start = Instant::now();
        while phase_start.elapsed() < duration {
            self.poll_once()?;
            on_step(self, phase_start.elapsed())?;
            thread::sleep(POLL_INTERVAL);
        }
        self.poll_once()?;
        Ok(())
    }

    /// Verifies exact full-mesh membership, `N-1` expected connections, single agreed host,
    /// distinct colors (for `<= 8`), and matching color indices across all `names`.
    pub fn verify_mesh_structure(
        &self,
        names: &[&str],
        require_distinct_colors: bool,
    ) -> Result<PlayerId, String> {
        let expected_count = names.len();
        if expected_count == 0 {
            return Err("verify_mesh_structure called with empty peer list".to_string());
        }

        let mut expected_ids = BTreeSet::new();
        for &name in names {
            let v = self.peer_view(name)?;
            if let Some(ref err) = v.net_error {
                return Err(format!("peer '{name}' network error: {err}"));
            }
            if v.net_state != NetConnectionState::Connected {
                return Err(format!(
                    "peer '{name}' state is {:?}, expected Connected",
                    v.net_state
                ));
            }
            let Some(local_id) = v.local_player_id else {
                return Err(format!("peer '{name}' missing local_player_id"));
            };
            expected_ids.insert(local_id);
        }

        if expected_ids.len() != expected_count {
            return Err(format!(
                "expected {expected_count} unique local PlayerIds, got {}",
                expected_ids.len()
            ));
        }

        for &name in names {
            let v = self.peer_view(name)?;
            let local_id = v.local_player_id.unwrap();
            let mut expected_remote = expected_ids.clone();
            expected_remote.remove(&local_id);

            if v.peer_count != expected_count - 1 {
                return Err(format!(
                    "peer '{name}' peer_count={} != {}",
                    v.peer_count,
                    expected_count - 1
                ));
            }
            if v.connected_player_ids != expected_remote {
                return Err(format!(
                    "peer '{name}' connected set {:?} != expected {:?}",
                    v.connected_player_ids, expected_remote
                ));
            }
            let Some(ref snap) = v.latest_snapshot else {
                return Err(format!("peer '{name}' has no tick snapshot yet"));
            };
            let snap_ids: BTreeSet<PlayerId> = snap.players.iter().map(|p| p.id).collect();
            if snap_ids != expected_ids {
                return Err(format!(
                    "peer '{name}' roster {:?} != expected {:?}",
                    snap_ids, expected_ids
                ));
            }
        }

        let first = self.peer_view(names[0])?;
        let host = first
            .host_player_id
            .ok_or_else(|| format!("peer '{}' missing host_player_id", names[0]))?;
        if !expected_ids.contains(&host) {
            return Err(format!(
                "agreed host {} is not in active set",
                short_id(host)
            ));
        }

        let mut host_claims = 0usize;
        for &name in names {
            let v = self.peer_view(name)?;
            if v.host_player_id != Some(host) {
                return Err(format!(
                    "host mismatch: '{}'={:?} vs '{}'={:?}",
                    names[0],
                    Some(host),
                    name,
                    v.host_player_id
                ));
            }
            if v.is_host {
                host_claims += 1;
            }
        }
        if host_claims != 1 {
            return Err(format!("expected exactly 1 host claim, got {host_claims}"));
        }

        let ref_snap = first.latest_snapshot.as_ref().unwrap();
        let ref_map = first.players_map();
        if require_distinct_colors && expected_count <= 8 {
            let unique_colors: BTreeSet<u8> = ref_map.values().map(|p| p.color_index).collect();
            if unique_colors.len() != expected_count {
                return Err(format!(
                    "duplicate color_index on '{}': {:?}",
                    names[0],
                    ref_map
                        .values()
                        .map(|p| format!("{}:c{}", short_id(p.id), p.color_index))
                        .collect::<Vec<_>>()
                ));
            }
        }

        for &name in names.iter().skip(1) {
            let v = self.peer_view(name)?;
            let snap = v.latest_snapshot.as_ref().unwrap();
            if snap.room_seed != ref_snap.room_seed {
                return Err(format!(
                    "room_seed mismatch: '{}'={} vs '{}'={}",
                    names[0], ref_snap.room_seed, name, snap.room_seed
                ));
            }
            if snap.tick_rate_hz != ref_snap.tick_rate_hz {
                return Err(format!(
                    "tick_rate_hz mismatch: '{}'={} vs '{}'={}",
                    names[0], ref_snap.tick_rate_hz, name, snap.tick_rate_hz
                ));
            }
            let other_map = v.players_map();
            for (pid, ref_p) in &ref_map {
                let other_p = other_map
                    .get(pid)
                    .ok_or_else(|| format!("peer '{name}' missing player {}", short_id(*pid)))?;
                if other_p.color_index != ref_p.color_index {
                    return Err(format!(
                        "color mismatch for {}: '{}'=c{} vs '{}'=c{}",
                        short_id(*pid),
                        names[0],
                        ref_p.color_index,
                        name,
                        other_p.color_index
                    ));
                }
            }
        }

        Ok(host)
    }

    /// Computes maximum pairwise XZ position error across ALL pairs of `names` (not only vs peer 0).
    pub fn max_pairwise_pos_err(&self, names: &[&str]) -> Result<f64, String> {
        let mut max_err = 0.0f64;
        for i in 0..names.len() {
            let map_a = self.peer_view(names[i])?.players_map();
            for j in (i + 1)..names.len() {
                let map_b = self.peer_view(names[j])?.players_map();
                for (pid, pa) in &map_a {
                    let pb = map_b.get(pid).ok_or_else(|| {
                        format!("peer '{}' missing player {}", names[j], short_id(*pid))
                    })?;
                    let dx = pa.position[0] as f64 - pb.position[0] as f64;
                    let dz = pa.position[2] as f64 - pb.position[2] as f64;
                    max_err = max_err.max((dx * dx + dz * dz).sqrt());
                }
            }
        }
        Ok(max_err)
    }

    /// Waits for mesh formation, roster/color/host agreement, and pairwise position convergence
    /// held across `steady_ticks` consecutive advancing simulation ticks.
    pub fn wait_for_convergence(
        &mut self,
        names: &[&str],
        pos_limit_m: f64,
        steady_ticks: u64,
        timeout: Duration,
    ) -> Result<PlayerId, String> {
        self.wait_steady_ticks(names, steady_ticks, timeout, |cluster| {
            let host = cluster.verify_mesh_structure(names, true)?;
            let err = cluster.max_pairwise_pos_err(names)?;
            if err < pos_limit_m {
                Ok(host)
            } else {
                Err(format!(
                    "positions still converging (max_pairwise_err={err:.3}m >= {pos_limit_m:.3}m)"
                ))
            }
        })
    }

    pub fn describe_colors(&self, name: &str) -> String {
        self.peer_view(name)
            .map(|v| {
                v.players_map()
                    .values()
                    .map(|p| format!("{}:c{}", short_id(p.id), p.color_index))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default()
    }
}
