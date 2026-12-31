//! Phase 1.6 Task 1.6.3 — Independent Multi-Process NET-01…NET-12 Dynamic Room Suite
//! for `LightyearAvianSession` (both `SyncMode::Rollback` and `SyncMode::Lockstep`).
//!
//! Architecture:
//! - Every peer runs in its own independent OS process (`sr2-p2p-harness lightyear-dyn-peer`).
//! - The harness NEVER coordinates epochs, catch-up, or host migration: all membership
//!   transitions happen autonomously inside `LightyearAvianSession` over real Matchbox WebRTC
//!   `ch0` (unordered unreliable) and `ch1` (reliable ordered) via `sr2-signaling`.
//! - The harness only triggers external lifecycle/user inputs (spawn peer, submit move/input,
//!   graceful `leave`, `rejoin`, `SIGKILL` strictly on its own child PIDs, or stop its own
//!   dedicated `sr2-signaling` child for NET-12).
//! - Independent verification parses the raw JSON/JSONL journals emitted by every OS process.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sr2_networking::{
    DynamicRoomStats, EpochTransitionRecord, LightyearAvianSession, LightyearSessionConfig,
    LockstepTickRecord, elect_room_coordinator,
};
use sr2_protocol::session::{
    Command as SessionCommand, GameEvent, GameSession, SessionState, SyncMode,
};
use sr2_protocol::{MoveInput, PlayerId, SignalingStatus};

use crate::lightyear_suite::{LightyearSuiteOptions, spawn_signaling_child};

const POLL_SLEEP: Duration = Duration::from_millis(12);

/// Stdin command sent from parent harness to a `lightyear-dyn-peer` child process
/// (strictly user-level / lifecycle actions, never epoch coordination).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum DynPeerCommand {
    Input {
        forward: i8,
        strafe: i8,
        turn: i8,
        world_relative: bool,
    },
    MoveOrder {
        id: u64,
        target: [f32; 2],
    },
    Leave,
    Rejoin {
        room: String,
    },
    Shutdown,
}

/// Live progress snapshot streamed from `lightyear-dyn-peer` on stdout.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct DynPeerLiveStatus {
    name: String,
    pid: u32,
    wall_ms: u64,
    state: String,
    epoch: u64,
    local_player_id: Option<PlayerId>,
    host_player_id: Option<PlayerId>,
    is_host: bool,
    peer_count: usize,
    #[serde(default)]
    connected_peers: Vec<PlayerId>,
    roster: Vec<PlayerId>,
    calculated_tick: Option<u64>,
    confirmed_tick: Option<u64>,
    signaling_status: String,
    signaling_error: Option<String>,
    ch0_tx_packets: u64,
    ch0_rx_packets: u64,
    ch1_tx_messages: u64,
    ch1_rx_messages: u64,
    order_applied_count: usize,
    catchup_replayed_ticks: u64,
    epoch_transitions_count: u64,
    players: Vec<DynPeerPlayerView>,
    error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DynPeerPlayerView {
    id: PlayerId,
    color_index: u8,
    position: [f32; 3],
    velocity: [f32; 3],
    move_target: Option<[f32; 2]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RecordedGameEvent {
    OrderApplied {
        epoch: u64,
        tick: u64,
        player: PlayerId,
        id: u64,
    },
}

impl From<GameEvent> for RecordedGameEvent {
    fn from(event: GameEvent) -> Self {
        match event {
            GameEvent::OrderApplied {
                epoch,
                tick,
                player,
                id,
            } => Self::OrderApplied {
                epoch,
                tick,
                player,
                id,
            },
        }
    }
}

/// Final durable JSON report written by each `lightyear-dyn-peer` OS process on exit.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DynPeerFinalReport {
    pub name: String,
    pub pid: u32,
    pub room: String,
    pub sync_mode: String,
    pub final_state: String,
    pub final_epoch: u64,
    pub local_player_id: Option<PlayerId>,
    pub host_player_id: Option<PlayerId>,
    pub is_host: bool,
    pub peer_count: usize,
    #[serde(default)]
    pub connected_peers: Vec<PlayerId>,
    pub final_roster: Vec<PlayerId>,
    pub final_players: Vec<DynPeerPlayerView>,
    pub calculated_tick: Option<u64>,
    pub confirmed_tick: Option<u64>,
    pub signaling_status: String,
    pub signaling_error: Option<String>,
    pub ch0_tx_packets: u64,
    pub ch0_rx_packets: u64,
    pub ch1_tx_messages: u64,
    pub ch1_rx_messages: u64,
    pub lockstep_tick_records_dropped: u64,
    pub streamed_tick_count: usize,
    pub dynamic_stats: DynamicRoomStats,
    pub error: Option<String>,
}

/// Structured first divergence recorded by the independent verifier.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetFirstDiff {
    pub gameplay_tick: u64,
    pub peer_a: String,
    pub peer_b: String,
    pub state_hash_a: String,
    pub state_hash_b: String,
    pub extended_hash_a: String,
    pub extended_hash_b: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct NetScenarioOutcome {
    id: String,
    name: String,
    sync_mode: String,
    passed: bool,
    duration_ms: u64,
    peer_count: usize,
    summary: String,
    failures: Vec<String>,
    first_diff: Option<NetFirstDiff>,
    metrics: serde_json::Value,
    artifact_dir: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct NetSuiteReport {
    run_id: String,
    provider: String,
    mode: String,
    suite: String,
    sync_mode: String,
    tick_rate_hz: u32,
    input_delay_ticks: u16,
    prediction_window_ticks: u16,
    seed: u64,
    passed: usize,
    failed: usize,
    scenarios: Vec<NetScenarioOutcome>,
}

/// Prints the list of all 12 Lightyear dynamic-room NET scenarios.
pub fn print_net_scenarios_list(sync_mode: SyncMode) {
    let mode = format!("{sync_mode:?}").to_lowercase();
    for (id, name, peers, desc) in [
        ("NET-01", "simul-join-2-peers", 2, "Simultaneous 2-peer join: roster, distinct colors, host, hashes"),
        ("NET-02", "sequential-join-6-peers", 6, "Sequential 1->6 join: catch-up & roster/color/host parity at every step"),
        ("NET-03", "simul-join-6-peers-full-mesh", 6, "Simultaneous 6-peer join: 15 bidirectional WebRTC links & full-mesh parity"),
        ("NET-04", "late-join-during-motion-3-peers", 3, "Late join C during active A+B motion without pausing A+B; catch-up replay"),
        ("NET-05", "late-join-during-rts-order-3-peers", 3, "Late join C during active RTS MoveOrder; active target & exact-once execution"),
        ("NET-06", "graceful-leave-4-peers", 4, "Graceful leave on 4 peers: clean removal, epoch transition & continued parity"),
        ("NET-07", "crash-non-host-4-peers", 4, "SIGKILL non-host on 4 peers: disconnect detection, cleanup & parity"),
        ("NET-08", "crash-host-6-peers", 6, "SIGKILL host on 6 peers: unique successor election, migration & parity"),
        ("NET-09", "rejoin-3-peers", 3, "Graceful leave + rejoin on 3 peers: no ghost entity, fresh catch-up & parity"),
        ("NET-10", "room-isolation-3-plus-3", 6, "Two isolated 3-peer rooms on one signaling server: zero cross-room leakage"),
        ("NET-11", "sequential-host-migrations-6-peers", 6, "3 consecutive host SIGKILLs on 6->5->4->3 peers with parity after every step"),
        ("NET-12", "signaling-kill-4-plus-1-peers", 5, "Kill signaling server: 4 active peers preserve WebRTC + ticks; 5th fails cleanly"),
    ] {
        println!("{id:<8} {name:<36} sync={mode:<8} peers={peers} — {desc}");
    }
}

/// Entrypoint for `sr2-p2p-harness lightyear-dyn-peer ...` child process.
pub fn run_lightyear_dyn_peer(args: &[String]) -> ExitCode {
    let mut name = String::from("peer");
    let mut signaling = String::new();
    let mut room = String::from("net-room");
    let mut sync_mode = SyncMode::Rollback;
    let mut tick_rate_hz: u32 = 15;
    let mut input_delay_ticks: u16 = 1;
    let mut prediction_window_ticks: u16 = 4;
    let mut expected_peers: usize = 2;
    let mut seed: Option<u64> = None;
    let mut player_id: Option<PlayerId> = None;
    let mut handshake_timeout_ms: u64 = 16_000;
    let mut max_duration_ms: u64 = 60_000;
    let mut out_dir = PathBuf::from("target/test-artifacts/p2p/dyn-peer");

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--name" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    name = v.clone();
                }
            }
            "--signaling" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    signaling = v.clone();
                }
            }
            "--room" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    room = v.clone();
                }
            }
            "--sync" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    sync_mode = match v.to_ascii_lowercase().as_str() {
                        "lockstep" => SyncMode::Lockstep,
                        _ => SyncMode::Rollback,
                    };
                }
            }
            "--tick-rate" => {
                i += 1;
                if let Some(v) = args.get(i)
                    && let Ok(n) = v.parse()
                {
                    tick_rate_hz = n;
                }
            }
            "--input-delay" => {
                i += 1;
                if let Some(v) = args.get(i)
                    && let Ok(n) = v.parse()
                {
                    input_delay_ticks = n;
                }
            }
            "--prediction-window" => {
                i += 1;
                if let Some(v) = args.get(i)
                    && let Ok(n) = v.parse()
                {
                    prediction_window_ticks = n;
                }
            }
            "--expected-peers" => {
                i += 1;
                if let Some(v) = args.get(i)
                    && let Ok(n) = v.parse()
                {
                    expected_peers = n;
                }
            }
            "--seed" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    seed = v.parse().ok();
                }
            }
            "--player-id" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    player_id = v.parse().ok();
                }
            }
            "--handshake-timeout-ms" => {
                i += 1;
                if let Some(v) = args.get(i)
                    && let Ok(n) = v.parse()
                {
                    handshake_timeout_ms = n;
                }
            }
            "--max-duration-ms" => {
                i += 1;
                if let Some(v) = args.get(i)
                    && let Ok(n) = v.parse()
                {
                    max_duration_ms = n;
                }
            }
            "--out-dir" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    out_dir = PathBuf::from(v);
                }
            }
            _ => {}
        }
        i += 1;
    }

    let _ = fs::create_dir_all(&out_dir);
    let ticks_path = out_dir.join(format!("peer-{name}-ticks.jsonl"));
    let epochs_path = out_dir.join(format!("peer-{name}-epochs.json"));
    let events_path = out_dir.join(format!("peer-{name}-events.json"));
    let report_path = out_dir.join(format!("peer-{name}.json"));

    let (cmd_tx, cmd_rx) = mpsc::channel::<DynPeerCommand>();
    thread::spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(cmd) = serde_json::from_str::<DynPeerCommand>(trimmed) {
                let is_shutdown = matches!(cmd, DynPeerCommand::Shutdown);
                if cmd_tx.send(cmd).is_err() || is_shutdown {
                    break;
                }
            }
        }
    });

    let cfg = LightyearSessionConfig {
        signaling_url: signaling,
        sync_mode,
        tick_rate_hz,
        expected_peers,
        input_delay_ticks,
        prediction_window_ticks,
        room_seed_override: seed,
        player_id_override: player_id,
        p2p_start_delay_ticks: 14,
        handshake_timeout: Duration::from_millis(handshake_timeout_ms),
        dynamic_membership: true,
        epoch_transition_timeout: Duration::from_secs(14),
        ..Default::default()
    };

    let fixed_dt = Duration::from_secs_f64(1.0 / f64::from(tick_rate_hz.max(1)));
    let mut session = LightyearAvianSession::new(cfg);
    let mut err_text: Option<String> = None;
    if let Err(err) = session.join(&room) {
        err_text = Some(format!("{err:?}"));
    }

    let mut ticks_writer = File::create(&ticks_path).ok().map(BufWriter::new);
    let mut streamed_ticks: usize = 0;
    let mut all_epochs: Vec<EpochTransitionRecord> = Vec::new();
    let mut all_events: Vec<RecordedGameEvent> = Vec::new();

    let started = Instant::now();
    let deadline = started + Duration::from_millis(max_duration_ms);
    let mut last_step = Instant::now();
    let mut last_status_emit = Instant::now() - Duration::from_secs(1);
    let mut last_state_sig: (SessionState, u64, usize, SignalingStatus) =
        (session.state(), 0, 0, SignalingStatus::Offline);
    let mut shutdown_requested = false;
    let mut is_left_idle = false;

    while !shutdown_requested && Instant::now() < deadline {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                DynPeerCommand::Input {
                    forward,
                    strafe,
                    turn,
                    world_relative,
                } => {
                    let _ = session.submit(SessionCommand::Input(MoveInput {
                        forward,
                        strafe,
                        turn,
                        world_relative,
                        aim_yaw_q: None,
                    }));
                }
                DynPeerCommand::MoveOrder { id, target } => {
                    let _ = session.submit(SessionCommand::MoveOrder { id, target });
                }
                DynPeerCommand::Leave => {
                    all_events.extend(session.drain_events().into_iter().map(RecordedGameEvent::from));
                    all_epochs.extend(session.drain_epoch_transitions());
                    for rec in session.drain_lockstep_tick_records() {
                        streamed_ticks += 1;
                        if let Some(w) = ticks_writer.as_mut()
                            && let Ok(line) = serde_json::to_string(&rec)
                        {
                            let _ = writeln!(w, "{line}");
                        }
                    }
                    session.leave();
                    is_left_idle = true;
                }
                DynPeerCommand::Rejoin { room: next_room } => {
                    room = next_room;
                    is_left_idle = false;
                    err_text = None;
                    if let Err(err) = session.join(&room) {
                        err_text = Some(format!("{err:?}"));
                    }
                    last_step = Instant::now();
                }
                DynPeerCommand::Shutdown => {
                    shutdown_requested = true;
                    break;
                }
            }
        }
        if shutdown_requested {
            break;
        }

        if !is_left_idle && err_text.is_none() {
            if let Err(err) = session.poll() {
                err_text = Some(format!("{err:?}"));
            }
            if session.state() == SessionState::Ready {
                let now = Instant::now();
                let raw_elapsed = now.saturating_duration_since(last_step);
                last_step = now;
                let step = if session.is_lockstep_paused() {
                    Duration::ZERO
                } else {
                    raw_elapsed.min(fixed_dt.saturating_mul(2))
                };
                if let Err(err) = session.advance(step) {
                    err_text = Some(format!("{err:?}"));
                }
                all_events.extend(session.drain_events().into_iter().map(RecordedGameEvent::from));
                let new_epochs = session.drain_epoch_transitions();
                if !new_epochs.is_empty() {
                    all_epochs.extend(new_epochs);
                    if let Ok(json) = serde_json::to_string_pretty(&all_epochs) {
                        let _ = fs::write(&epochs_path, json);
                    }
                }
                let drained_ticks = session.drain_lockstep_tick_records();
                if !drained_ticks.is_empty() {
                    for rec in drained_ticks {
                        streamed_ticks += 1;
                        if let Some(w) = ticks_writer.as_mut()
                            && let Ok(line) = serde_json::to_string(&rec)
                        {
                            let _ = writeln!(w, "{line}");
                        }
                    }
                    if let Some(w) = ticks_writer.as_mut() {
                        let _ = w.flush();
                    }
                }
            } else {
                last_step = Instant::now();
            }
        }

        let diag = session.diagnostics();
        let cur_sig = (diag.state, diag.epoch, diag.peer_count, diag.signaling_status);
        let now = Instant::now();
        if cur_sig != last_state_sig
            || now.saturating_duration_since(last_status_emit) >= Duration::from_millis(120)
        {
            last_state_sig = cur_sig;
            last_status_emit = now;
            let prog = session.progress();
            let players: Vec<DynPeerPlayerView> = session
                .snapshot()
                .map(|s| {
                    s.players
                        .iter()
                        .map(|p| DynPeerPlayerView {
                            id: p.id,
                            color_index: p.color_index,
                            position: p.position,
                            velocity: p.velocity,
                            move_target: p.move_target,
                        })
                        .collect()
                })
                .unwrap_or_default();
            let status = DynPeerLiveStatus {
                name: name.clone(),
                pid: std::process::id(),
                wall_ms: started.elapsed().as_millis() as u64,
                state: format!("{:?}", diag.state),
                epoch: diag.epoch,
                local_player_id: diag.local_player_id,
                host_player_id: diag.host_player_id,
                is_host: diag.is_host,
                peer_count: diag.peer_count,
                connected_peers: diag.connected_peers,
                roster: diag.roster,
                calculated_tick: prog.map(|p| p.calculated),
                confirmed_tick: prog.and_then(|p| p.confirmed),
                signaling_status: format!("{:?}", diag.signaling_status),
                signaling_error: diag.signaling_error,
                ch0_tx_packets: diag.traffic.ch0_tx_packets,
                ch0_rx_packets: diag.traffic.ch0_rx_packets,
                ch1_tx_messages: diag.traffic.ch1_tx_messages,
                ch1_rx_messages: diag.traffic.ch1_rx_messages,
                order_applied_count: all_events.len(),
                catchup_replayed_ticks: diag.dynamic_stats.catchup_replayed_ticks,
                epoch_transitions_count: diag.dynamic_stats.epoch_transitions,
                players,
                error: err_text.clone().or(diag.last_error),
            };
            if let Ok(line) = serde_json::to_string(&status) {
                println!("{line}");
                let _ = std::io::stdout().flush();
            }
        }

        thread::sleep(POLL_SLEEP);
    }

    // Drain any final tail records before shutting down cleanly.
    all_events.extend(session.drain_events().into_iter().map(RecordedGameEvent::from));
    all_epochs.extend(session.drain_epoch_transitions());
    for rec in session.drain_lockstep_tick_records() {
        streamed_ticks += 1;
        if let Some(w) = ticks_writer.as_mut()
            && let Ok(line) = serde_json::to_string(&rec)
        {
            let _ = writeln!(w, "{line}");
        }
    }
    if let Some(mut w) = ticks_writer {
        let _ = w.flush();
    }

    let diag = session.diagnostics();
    let prog = session.progress();
    let final_players: Vec<DynPeerPlayerView> = session
        .snapshot()
        .map(|s| {
            s.players
                .iter()
                .map(|p| DynPeerPlayerView {
                    id: p.id,
                    color_index: p.color_index,
                    position: p.position,
                    velocity: p.velocity,
                    move_target: p.move_target,
                })
                .collect()
        })
        .unwrap_or_default();

    let report = DynPeerFinalReport {
        name: name.clone(),
        pid: std::process::id(),
        room,
        sync_mode: format!("{sync_mode:?}").to_lowercase(),
        final_state: format!("{:?}", diag.state),
        final_epoch: diag.epoch,
        local_player_id: diag.local_player_id,
        host_player_id: diag.host_player_id,
        is_host: diag.is_host,
        peer_count: diag.peer_count,
        connected_peers: diag.connected_peers,
        final_roster: diag.roster,
        final_players,
        calculated_tick: prog.map(|p| p.calculated),
        confirmed_tick: prog.and_then(|p| p.confirmed),
        signaling_status: format!("{:?}", diag.signaling_status),
        signaling_error: diag.signaling_error,
        ch0_tx_packets: diag.traffic.ch0_tx_packets,
        ch0_rx_packets: diag.traffic.ch0_rx_packets,
        ch1_tx_messages: diag.traffic.ch1_tx_messages,
        ch1_rx_messages: diag.traffic.ch1_rx_messages,
        lockstep_tick_records_dropped: diag.lockstep_tick_records_dropped,
        streamed_tick_count: streamed_ticks,
        dynamic_stats: diag.dynamic_stats,
        error: err_text.or(diag.last_error),
    };

    if let Ok(json) = serde_json::to_string_pretty(&all_epochs) {
        let _ = fs::write(&epochs_path, json);
    }
    if let Ok(json) = serde_json::to_string_pretty(&all_events) {
        let _ = fs::write(&events_path, json);
    }
    if let Ok(json) = serde_json::to_string_pretty(&report) {
        let _ = fs::write(&report_path, json);
    }

    // Brief flush if Failed so any ch1 Reject frame reaches peers before process exit.
    if session.state() == SessionState::Failed {
        for _ in 0..4 {
            session.flush_transport();
            thread::sleep(Duration::from_millis(10));
        }
    }
    ExitCode::SUCCESS
}

/// Handle to one independent OS child process running `lightyear-dyn-peer`.
struct DynPeerHandle {
    name: String,
    #[allow(dead_code)]
    pid: u32,
    child: Child,
    stdin: Option<ChildStdin>,
    status_rx: mpsc::Receiver<DynPeerLiveStatus>,
    latest: Option<DynPeerLiveStatus>,
    killed: bool,
}

impl DynPeerHandle {
    fn poll_latest(&mut self) -> Option<&DynPeerLiveStatus> {
        while let Ok(st) = self.status_rx.try_recv() {
            self.latest = Some(st);
        }
        self.latest.as_ref()
    }

    fn send_cmd(&mut self, cmd: &DynPeerCommand) -> Result<(), String> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| format!("peer '{}' stdin closed", self.name))?;
        let line = serde_json::to_string(cmd).map_err(|e| e.to_string())?;
        writeln!(stdin, "{line}").map_err(|e| format!("write to '{}' stdin: {e}", self.name))?;
        stdin
            .flush()
            .map_err(|e| format!("flush '{}' stdin: {e}", self.name))
    }

    /// Abruptly terminates ONLY this test-owned child OS process with SIGKILL (`Child::kill`).
    fn sigkill(&mut self) {
        self.stdin = None;
        self.killed = true;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn request_shutdown(&mut self) {
        if self.killed {
            return;
        }
        let _ = self.send_cmd(&DynPeerCommand::Shutdown);
        self.stdin = None;
    }

    fn wait_exit_until(&mut self, deadline: Instant) {
        if self.killed {
            return;
        }
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                self.killed = true;
                return;
            }
            thread::sleep(Duration::from_millis(12));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.killed = true;
    }
}

/// Manages a dedicated `sr2-signaling` child and all `lightyear-dyn-peer` child processes for
/// a single NET scenario, guaranteeing 100% process cleanup on drop.
struct DynNetCluster {
    harness_exe: PathBuf,
    signaling_url: String,
    signaling_child: Option<Child>,
    out_dir: PathBuf,
    sync_mode: SyncMode,
    tick_rate_hz: u32,
    input_delay_ticks: u16,
    prediction_window_ticks: u16,
    peers: BTreeMap<String, DynPeerHandle>,
}

impl DynNetCluster {
    fn new(opts: &LightyearSuiteOptions, out_dir: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(&out_dir)
            .map_err(|e| format!("create scenario dir {}: {e}", out_dir.display()))?;
        let harness_exe =
            std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
        let (signaling_url, signaling_child) = spawn_signaling_child()?;
        Ok(Self {
            harness_exe,
            signaling_url,
            signaling_child: Some(signaling_child),
            out_dir,
            sync_mode: opts.sync_mode,
            tick_rate_hz: opts.tick_rate_hz,
            input_delay_ticks: opts.input_delay_ticks,
            prediction_window_ticks: opts.prediction_window_ticks,
            peers: BTreeMap::new(),
        })
    }

    fn spawn_peer(
        &mut self,
        name: &str,
        room: &str,
        expected_peers: usize,
        seed: u64,
        player_id: Option<PlayerId>,
        handshake_timeout_ms: u64,
    ) -> Result<(), String> {
        let sync_arg = match self.sync_mode {
            SyncMode::Lockstep => "lockstep",
            SyncMode::Rollback | SyncMode::StateSync => "rollback",
        };
        let mut cmd = Command::new(&self.harness_exe);
        cmd.args([
            "lightyear-dyn-peer",
            "--name",
            name,
            "--signaling",
            &self.signaling_url,
            "--room",
            room,
            "--sync",
            sync_arg,
            "--tick-rate",
            &self.tick_rate_hz.to_string(),
            "--input-delay",
            &self.input_delay_ticks.to_string(),
            "--prediction-window",
            &self.prediction_window_ticks.to_string(),
            "--expected-peers",
            &expected_peers.to_string(),
            "--seed",
            &seed.to_string(),
            "--handshake-timeout-ms",
            &handshake_timeout_ms.to_string(),
            "--max-duration-ms",
            "70000",
            "--out-dir",
            &self.out_dir.to_string_lossy(),
        ]);
        if let Some(pid) = player_id {
            cmd.args(["--player-id", &pid.to_string()]);
        }
        let stderr_path = self.out_dir.join(format!("peer-{name}.stderr.log"));
        let stderr_stdio = File::create(&stderr_path)
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(stderr_stdio);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn lightyear-dyn-peer '{name}': {e}"))?;
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("missing stdout on peer '{name}'"))?;
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(st) = serde_json::from_str::<DynPeerLiveStatus>(line.trim())
                    && tx.send(st).is_err()
                {
                    break;
                }
            }
        });

        self.peers.insert(
            name.to_string(),
            DynPeerHandle {
                name: name.to_string(),
                pid,
                child,
                stdin,
                status_rx: rx,
                latest: None,
                killed: false,
            },
        );
        Ok(())
    }

    fn poll_all(&mut self) {
        for peer in self.peers.values_mut() {
            let _ = peer.poll_latest();
        }
    }

    fn status(&self, name: &str) -> Option<&DynPeerLiveStatus> {
        self.peers.get(name).and_then(|p| p.latest.as_ref())
    }

    fn send(&mut self, name: &str, cmd: &DynPeerCommand) -> Result<(), String> {
        self.peers
            .get_mut(name)
            .ok_or_else(|| format!("unknown peer '{name}'"))?
            .send_cmd(cmd)
    }

    fn sigkill_peer(&mut self, name: &str) -> Result<(), String> {
        let out_dir = self.out_dir.clone();
        let p = self
            .peers
            .get_mut(name)
            .ok_or_else(|| format!("unknown peer '{name}'"))?;
        let _ = p.poll_latest();
        if let Some(latest) = &p.latest
            && let Ok(json) = serde_json::to_string_pretty(latest)
        {
            let _ = fs::write(out_dir.join(format!("peer-{name}-prekill.json")), json);
        }
        p.sigkill();
        Ok(())
    }

    fn kill_signaling(&mut self) {
        if let Some(mut sig) = self.signaling_child.take() {
            let _ = sig.kill();
            let _ = sig.wait();
        }
    }

    fn wait_until<F>(&mut self, timeout: Duration, label: &str, mut pred: F) -> Result<(), String>
    where
        F: FnMut(&Self) -> Result<(), String>,
    {
        let deadline = Instant::now() + timeout;
        let mut last_err = String::from("condition not met");
        while Instant::now() < deadline {
            self.poll_all();
            match pred(self) {
                Ok(()) => return Ok(()),
                Err(e) => last_err = e,
            }
            thread::sleep(Duration::from_millis(25));
        }
        Err(format!(
            "timed out after {:?} waiting for {label}: {last_err}",
            timeout
        ))
    }

    fn wait_ready_mesh(
        &mut self,
        names: &[&str],
        min_epoch: u64,
        timeout: Duration,
    ) -> Result<(Vec<PlayerId>, PlayerId), String> {
        let expected_len = names.len();
        self.wait_until(
            timeout,
            &format!("mesh({names:?}, epoch>={min_epoch})"),
            |c| {
                let mut agreed_roster: Option<Vec<PlayerId>> = None;
                let mut agreed_host: Option<PlayerId> = None;
                // Surface any terminal peer error first regardless of peer order.
                for &n in names {
                    if let Some(st) = c.status(n)
                        && let Some(err) = &st.error
                    {
                        return Err(format!("peer '{n}' error: {err}"));
                    }
                }
                for &n in names {
                    let st = c
                        .status(n)
                        .ok_or_else(|| format!("no status yet from '{n}'"))?;
                    if st.state != "Ready" {
                        return Err(format!("peer '{n}' state={}", st.state));
                    }
                    if st.epoch < min_epoch {
                        return Err(format!("peer '{n}' epoch={} < {min_epoch}", st.epoch));
                    }
                    if st.roster.len() != expected_len {
                        return Err(format!(
                            "peer '{n}' roster len {} != {expected_len} ({:?})",
                            st.roster.len(),
                            st.roster
                        ));
                    }
                    if st.peer_count < expected_len.saturating_sub(1) {
                        return Err(format!(
                            "peer '{n}' peer_count {} < {}",
                            st.peer_count,
                            expected_len.saturating_sub(1)
                        ));
                    }
                    if let Some(ref exp) = agreed_roster {
                        if exp != &st.roster {
                            return Err(format!(
                                "roster disagreement: {exp:?} vs '{n}'={:?}",
                                st.roster
                            ));
                        }
                    } else {
                        agreed_roster = Some(st.roster.clone());
                    }
                    let h = st
                        .host_player_id
                        .ok_or_else(|| format!("peer '{n}' missing host_player_id"))?;
                    if let Some(exp_h) = agreed_host {
                        if exp_h != h {
                            return Err(format!("host disagreement: {exp_h} vs '{n}'={h}"));
                        }
                    } else {
                        agreed_host = Some(h);
                    }
                }
                Ok(())
            },
        )?;
        let st0 = self.status(names[0]).expect("status present");
        Ok((
            st0.roster.clone(),
            st0.host_player_id.expect("host present"),
        ))
    }

    fn wait_confirmed_ticks(
        &mut self,
        names: &[&str],
        min_confirmed: u64,
        timeout: Duration,
    ) -> Result<(), String> {
        self.wait_until(
            timeout,
            &format!("confirmed>={min_confirmed} on {names:?}"),
            |c| {
                for &n in names {
                    let st = c
                        .status(n)
                        .ok_or_else(|| format!("no status from '{n}'"))?;
                    if let Some(err) = &st.error {
                        return Err(format!("peer '{n}' error: {err}"));
                    }
                    if st.state != "Ready" {
                        return Err(format!("peer '{n}' state={}", st.state));
                    }
                    let conf = st.confirmed_tick.unwrap_or(0);
                    if conf < min_confirmed {
                        return Err(format!("peer '{n}' confirmed={conf} < {min_confirmed}"));
                    }
                }
                Ok(())
            },
        )
    }

    fn shutdown_all(&mut self) {
        // Broadcast Shutdown to every live peer simultaneously so peers flush & exit together
        // without observing peer-by-peer teardown disconnects that would trigger mid-shutdown
        // host migration or recovery transitions.
        for peer in self.peers.values_mut() {
            peer.request_shutdown();
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        for peer in self.peers.values_mut() {
            peer.wait_exit_until(deadline);
        }
        self.kill_signaling();
    }
}

impl Drop for DynNetCluster {
    fn drop(&mut self) {
        for peer in self.peers.values_mut() {
            if !peer.killed {
                let _ = peer.child.kill();
                let _ = peer.child.wait();
            }
        }
        self.kill_signaling();
    }
}

/// Loaded raw journals for one peer process, used by the independent verifier.
#[derive(Clone, Debug)]
pub struct LoadedPeerJournal {
    pub report: DynPeerFinalReport,
    pub ticks: Vec<LockstepTickRecord>,
    pub epochs: Vec<EpochTransitionRecord>,
    pub events: Vec<RecordedGameEvent>,
}

fn load_peer_journal(out_dir: &Path, name: &str) -> Result<LoadedPeerJournal, String> {
    let report_path = out_dir.join(format!("peer-{name}.json"));
    let ticks_path = out_dir.join(format!("peer-{name}-ticks.jsonl"));
    let epochs_path = out_dir.join(format!("peer-{name}-epochs.json"));
    let events_path = out_dir.join(format!("peer-{name}-events.json"));

    let report: DynPeerFinalReport = serde_json::from_str(
        &fs::read_to_string(&report_path)
            .map_err(|e| format!("read {}: {e}", report_path.display()))?,
    )
    .map_err(|e| format!("parse {}: {e}", report_path.display()))?;

    let mut ticks = Vec::new();
    if ticks_path.exists() {
        let raw = fs::read_to_string(&ticks_path)
            .map_err(|e| format!("read {}: {e}", ticks_path.display()))?;
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let rec: LockstepTickRecord = serde_json::from_str(trimmed)
                .map_err(|e| format!("parse tick line in {}: {e}", ticks_path.display()))?;
            ticks.push(rec);
        }
    }

    let epochs: Vec<EpochTransitionRecord> = if epochs_path.exists() {
        serde_json::from_str(
            &fs::read_to_string(&epochs_path)
                .map_err(|e| format!("read {}: {e}", epochs_path.display()))?,
        )
        .map_err(|e| format!("parse {}: {e}", epochs_path.display()))?
    } else {
        Vec::new()
    };

    let events: Vec<RecordedGameEvent> = if events_path.exists() {
        serde_json::from_str(
            &fs::read_to_string(&events_path)
                .map_err(|e| format!("read {}: {e}", events_path.display()))?,
        )
        .map_err(|e| format!("parse {}: {e}", events_path.display()))?
    } else {
        Vec::new()
    };

    Ok(LoadedPeerJournal {
        report,
        ticks,
        epochs,
        events,
    })
}

/// Requirements checked independently over a group of surviving/active peer journals.
#[derive(Clone, Debug)]
pub struct IndependentGroupCheckSpec {
    pub expected_peer_count: usize,
    pub expected_min_epoch: u64,
    pub expected_min_confirmed_ticks_in_final_epoch: u64,
    pub require_distinct_colors: bool,
    pub require_full_mesh_links: bool,
    pub expected_exact_once_order_ids: Vec<u64>,
    pub late_joiner_names: Vec<String>,
}

/// Result of independently verifying a room's raw peer journals.
#[derive(Clone, Debug)]
pub struct IndependentGroupVerdict {
    pub failures: Vec<String>,
    pub first_diff: Option<NetFirstDiff>,
    pub final_epoch_common_start: u64,
    pub final_epoch_common_end: u64,
    pub checked_confirmed_ticks: u64,
    pub checked_intermediate_ticks: u64,
    pub verified_common_epochs: Vec<u64>,
    pub bidirectional_links: usize,
    pub max_wait_ms: u64,
    pub max_recovery_ms: u64,
}

/// Independent pure verifier inspecting raw per-peer JSON/JSONL journals with zero reliance
/// on parent harness state:
/// - Verifies distinct real OS PIDs & PlayerIds, agreed final roster, single host = min(roster),
///   distinct colors, real mutual full-mesh bidirectional WebRTC links (by actual neighbor IDs,
///   rejecting one-way links) and ch0/ch1 traffic.
/// - Rejects any `epoch == 0` tick or transition substitution and verifies unbroken epoch sequence
///   (no skipped intermediate epochs) on every peer.
/// - Across ALL common epochs `1..=final_epoch` (including intermediate epochs), verifies agreed
///   epoch boundaries (`activation_tick`), `new_roster`, `new_host == min(new_roster)`, base
///   state/extended hashes, zero tick gaps, and bit-exact final post-replay `state_hash`,
///   `extended_state_hash`, `inputs_by_player`, and `applied_orders` on every common confirmed tick.
/// - Verifies exact-once `OrderApplied` for expected orders and non-zero catch-up replay for
///   declared late joiners.
pub fn verify_room_journals(
    journals: &[&LoadedPeerJournal],
    spec: &IndependentGroupCheckSpec,
) -> IndependentGroupVerdict {
    let mut failures = Vec::new();
    let mut first_diff: Option<NetFirstDiff> = None;

    if journals.len() != spec.expected_peer_count {
        failures.push(format!(
            "expected {} peer journals, got {}",
            spec.expected_peer_count,
            journals.len()
        ));
        return IndependentGroupVerdict {
            failures,
            first_diff,
            final_epoch_common_start: 0,
            final_epoch_common_end: 0,
            checked_confirmed_ticks: 0,
            checked_intermediate_ticks: 0,
            verified_common_epochs: Vec::new(),
            bidirectional_links: 0,
            max_wait_ms: 0,
            max_recovery_ms: 0,
        };
    }

    let mut pids = BTreeSet::new();
    let mut player_ids = BTreeSet::new();
    let mut agreed_roster: Option<Vec<PlayerId>> = None;
    let mut agreed_host: Option<PlayerId> = None;
    let mut agreed_final_epoch: Option<u64> = None;
    let mut neighbors_by_player: BTreeMap<PlayerId, BTreeSet<PlayerId>> = BTreeMap::new();
    let mut name_by_player: BTreeMap<PlayerId, String> = BTreeMap::new();
    let mut max_wait_ms = 0u64;
    let mut max_recovery_ms = 0u64;

    for j in journals {
        let r = &j.report;
        if let Some(err) = &r.error {
            failures.push(format!("peer '{}' recorded error: {err}", r.name));
        }
        if r.final_state != "Ready" {
            failures.push(format!("peer '{}' final_state={}", r.name, r.final_state));
        }
        if !pids.insert(r.pid) {
            failures.push(format!("duplicate OS PID {} on peer '{}'", r.pid, r.name));
        }
        if let Some(pid) = r.local_player_id {
            if !player_ids.insert(pid) {
                failures.push(format!("duplicate PlayerId {pid} on peer '{}'", r.name));
            }
            let neighbor_set: BTreeSet<PlayerId> = r.connected_peers.iter().copied().collect();
            neighbors_by_player.insert(pid, neighbor_set);
            name_by_player.insert(pid, r.name.clone());
        } else {
            failures.push(format!("peer '{}' missing local_player_id", r.name));
        }
        if r.lockstep_tick_records_dropped != 0 {
            failures.push(format!(
                "peer '{}' dropped {} tick records",
                r.name, r.lockstep_tick_records_dropped
            ));
        }
        if r.final_epoch < spec.expected_min_epoch {
            failures.push(format!(
                "peer '{}' final_epoch={} < expected_min_epoch={}",
                r.name, r.final_epoch, spec.expected_min_epoch
            ));
        }
        if let Some(exp_ep) = agreed_final_epoch {
            if exp_ep != r.final_epoch {
                failures.push(format!(
                    "final epoch disagreement: {exp_ep} vs '{}'={}",
                    r.name, r.final_epoch
                ));
            }
        } else {
            agreed_final_epoch = Some(r.final_epoch);
        }

        if r.final_roster.len() != spec.expected_peer_count {
            failures.push(format!(
                "peer '{}' final_roster len {} != {}",
                r.name,
                r.final_roster.len(),
                spec.expected_peer_count
            ));
        }
        if let Some(ref exp_roster) = agreed_roster {
            if exp_roster != &r.final_roster {
                failures.push(format!(
                    "final roster mismatch: {exp_roster:?} vs '{}'={:?}",
                    r.name, r.final_roster
                ));
            }
        } else {
            agreed_roster = Some(r.final_roster.clone());
        }

        let expected_host = elect_room_coordinator(&r.final_roster);
        if r.host_player_id != expected_host {
            failures.push(format!(
                "peer '{}' host={:?} != deterministic min(roster)={expected_host:?}",
                r.name, r.host_player_id
            ));
        }
        if let Some(exp_h) = agreed_host {
            if r.host_player_id != Some(exp_h) {
                failures.push(format!(
                    "host disagreement: {exp_h} vs '{}'={:?}",
                    r.name, r.host_player_id
                ));
            }
        } else {
            agreed_host = r.host_player_id;
        }

        if spec.expected_peer_count >= 2 && (r.ch0_rx_packets == 0 || r.ch1_rx_messages == 0) {
            failures.push(format!(
                "peer '{}' missing real WebRTC ch0/ch1 rx traffic (ch0_rx={}, ch1_rx={})",
                r.name, r.ch0_rx_packets, r.ch1_rx_messages
            ));
        }

        if spec.require_distinct_colors {
            let colors: BTreeSet<u8> = r.final_players.iter().map(|p| p.color_index).collect();
            let expected_colors = spec
                .expected_peer_count
                .min(sr2_protocol::PLAYER_COLOR_PALETTE.len());
            if colors.len() < expected_colors {
                failures.push(format!(
                    "peer '{}' observed only {} distinct colors (expected >= {expected_colors})",
                    r.name,
                    colors.len()
                ));
            }
        }

        if spec.late_joiner_names.iter().any(|n| n == &r.name)
            && r.dynamic_stats.catchup_replayed_ticks == 0
        {
            failures.push(format!(
                "late joiner '{}' reported catchup_replayed_ticks == 0 (no proven tail replay)",
                r.name
            ));
        }

        // Reject any epoch == 0 substitution in ticks or transitions.
        if j.ticks.iter().any(|rec| rec.epoch == 0) {
            failures.push(format!(
                "peer '{}' emitted invalid epoch=0 tick record (substitution forbidden)",
                r.name
            ));
        }
        if j.epochs.iter().any(|tr| tr.to_epoch == 0) {
            failures.push(format!(
                "peer '{}' emitted invalid to_epoch=0 transition record",
                r.name
            ));
        }

        for tr in &j.epochs {
            max_wait_ms = max_wait_ms.max(tr.wait_ms);
            max_recovery_ms = max_recovery_ms.max(tr.recovery_ms);
        }

        // Exact-once OrderApplied check for required order IDs.
        for &oid in &spec.expected_exact_once_order_ids {
            let count = j
                .events
                .iter()
                .filter(|e| matches!(e, RecordedGameEvent::OrderApplied { id, .. } if *id == oid))
                .count();
            if count != 1 {
                failures.push(format!(
                    "peer '{}' applied order {oid} {count} times (expected exact-once == 1)",
                    r.name
                ));
            }
        }
    }

    // Count REAL mutual bidirectional links between distinct surviving PlayerIds!
    let roster_ids: Vec<PlayerId> = player_ids.iter().copied().collect();
    let mut bidirectional_links = 0usize;
    let mut one_way_links = Vec::new();
    for i in 0..roster_ids.len() {
        for k in (i + 1)..roster_ids.len() {
            let u = roster_ids[i];
            let v = roster_ids[k];
            let u_sees_v = neighbors_by_player
                .get(&u)
                .is_some_and(|s| s.contains(&v));
            let v_sees_u = neighbors_by_player
                .get(&v)
                .is_some_and(|s| s.contains(&u));
            if u_sees_v && v_sees_u {
                bidirectional_links += 1;
            } else if u_sees_v != v_sees_u {
                let nu = name_by_player.get(&u).map(String::as_str).unwrap_or("?");
                let nv = name_by_player.get(&v).map(String::as_str).unwrap_or("?");
                one_way_links.push(format!("{nu}({u})<->{nv}({v})[{u_sees_v}/{v_sees_u}]"));
            }
        }
    }
    let n = spec.expected_peer_count;
    let required_links = (n * n.saturating_sub(1)) / 2;
    if spec.require_full_mesh_links && (!one_way_links.is_empty() || bidirectional_links < required_links) {
        failures.push(format!(
            "incomplete full-mesh mutual links: observed={bidirectional_links} required={required_links} one_way={one_way_links:?}"
        ));
    }

    let final_epoch = agreed_final_epoch.unwrap_or(1);

    // Index every peer's epoch transitions and latest post-replay tick record by (epoch, tick).
    type PeerTickMap<'a> = BTreeMap<u64, &'a LockstepTickRecord>;
    type PeerEpochEntry<'a> = (&'a str, Option<PlayerId>, PeerTickMap<'a>);
    let mut transitions_by_epoch: BTreeMap<u64, Vec<(&str, &EpochTransitionRecord)>> =
        BTreeMap::new();
    let mut ticks_by_epoch_peer: BTreeMap<u64, Vec<PeerEpochEntry<'_>>> = BTreeMap::new();

    for j in journals {
        for tr in &j.epochs {
            if tr.to_epoch >= 1 {
                transitions_by_epoch
                    .entry(tr.to_epoch)
                    .or_default()
                    .push((&j.report.name, tr));
            }
        }
        let mut by_ep: BTreeMap<u64, BTreeMap<u64, &LockstepTickRecord>> = BTreeMap::new();
        for rec in &j.ticks {
            if rec.epoch >= 1 {
                by_ep
                    .entry(rec.epoch)
                    .or_default()
                    .insert(rec.gameplay_tick, rec);
            }
        }
        for (ep, map) in by_ep {
            ticks_by_epoch_peer
                .entry(ep)
                .or_default()
                .push((&j.report.name, j.report.local_player_id, map));
        }
    }

    // Verify unbroken epoch transition sequence on every peer (no skipped intermediate epochs),
    // permitting an absence ONLY when the peer was provably outside that epoch's roster and
    // subsequently entered a later epoch with a `"rejoin"` transition (e.g. NET-09).
    for j in journals {
        let r = &j.report;
        let recorded_epochs: BTreeSet<u64> = j.epochs.iter().map(|tr| tr.to_epoch).collect();
        if let Some(&first_ep) = recorded_epochs.first() {
            if !recorded_epochs.contains(&r.final_epoch) {
                failures.push(format!(
                    "peer '{}' missing transition record for final_epoch={}",
                    r.name, r.final_epoch
                ));
            }
            for ep in first_ep..=r.final_epoch {
                if !recorded_epochs.contains(&ep) {
                    let absent_and_rejoined = r.local_player_id.is_some_and(|pid| {
                        let not_in_ep_roster = transitions_by_epoch.get(&ep).is_some_and(|trs| {
                            !trs.is_empty() && trs.iter().all(|(_, tr)| !tr.new_roster.contains(&pid))
                        });
                        let has_later_rejoin = j
                            .epochs
                            .iter()
                            .any(|tr| tr.to_epoch > ep && tr.reason == "rejoin");
                        not_in_ep_roster && has_later_rejoin
                    });
                    if !absent_and_rejoined {
                        failures.push(format!(
                            "peer '{}' skipped intermediate epoch {ep} between {first_ep} and {}",
                            r.name, r.final_epoch
                        ));
                    }
                }
            }
        } else {
            failures.push(format!(
                "peer '{}' has empty epoch transition journal",
                r.name
            ));
        }
    }

    // Verify ALL epochs 1..=final_epoch: boundaries, roster, host, base hashes, and common ticks!
    let mut verified_common_epochs = Vec::new();
    let mut checked_intermediate_ticks = 0u64;
    let mut final_epoch_common_start = 0u64;
    let mut final_epoch_common_end = 0u64;
    let mut checked_final_ticks = 0u64;

    for ep in 1..=final_epoch {
        // 1. Verify epoch transition metadata agreement across all peers that entered epoch `ep`.
        let mut agreed_act_tick: Option<u64> = None;
        if let Some(trs) = transitions_by_epoch.get(&ep) {
            let (ref_name, ref_tr) = trs[0];
            if ref_tr.base_state_hash.is_empty() || ref_tr.base_extended_state_hash.is_empty() {
                failures.push(format!(
                    "epoch {ep} transition on '{ref_name}' has empty base state/extended hash"
                ));
            }
            let expected_h = elect_room_coordinator(&ref_tr.new_roster);
            if ref_tr.new_host != expected_h {
                failures.push(format!(
                    "epoch {ep} transition on '{ref_name}' new_host={:?} != min(roster)={expected_h:?}",
                    ref_tr.new_host
                ));
            }
            agreed_act_tick = Some(ref_tr.activation_tick);

            for &(peer_name, tr) in &trs[1..] {
                if tr.activation_tick != ref_tr.activation_tick {
                    failures.push(format!(
                        "epoch {ep} activation_tick mismatch: '{ref_name}'={} vs '{peer_name}'={}",
                        ref_tr.activation_tick, tr.activation_tick
                    ));
                }
                if tr.new_roster != ref_tr.new_roster {
                    failures.push(format!(
                        "epoch {ep} roster mismatch: '{ref_name}'={:?} vs '{peer_name}'={:?}",
                        ref_tr.new_roster, tr.new_roster
                    ));
                }
                if tr.new_host != ref_tr.new_host {
                    failures.push(format!(
                        "epoch {ep} host mismatch: '{ref_name}'={:?} vs '{peer_name}'={:?}",
                        ref_tr.new_host, tr.new_host
                    ));
                }
                if tr.base_state_hash != ref_tr.base_state_hash
                    || tr.base_extended_state_hash != ref_tr.base_extended_state_hash
                {
                    failures.push(format!(
                        "epoch {ep} base hash mismatch between '{ref_name}' and '{peer_name}'"
                    ));
                }
            }
        } else if ep == final_epoch {
            failures.push(format!(
                "missing epoch transition records for final epoch {final_epoch}"
            ));
        }

        // Next epoch's activation tick bounds confirmed ticks in intermediate epoch `ep`.
        let next_ep_act = transitions_by_epoch
            .get(&(ep + 1))
            .and_then(|v| v.first().map(|(_, tr)| tr.activation_tick));

        // 2. Verify all common confirmed ticks in epoch `ep` across every participating peer!
        let peer_maps = ticks_by_epoch_peer.get(&ep);
        let start_tick = agreed_act_tick.unwrap_or(0) + 1;

        if ep == final_epoch {
            let min_confirmed_end = journals
                .iter()
                .map(|j| j.report.confirmed_tick.unwrap_or(0))
                .min()
                .unwrap_or(0);
            final_epoch_common_start = start_tick;
            final_epoch_common_end = min_confirmed_end;
            let span = if min_confirmed_end >= start_tick {
                min_confirmed_end - start_tick + 1
            } else {
                0
            };
            if span < spec.expected_min_confirmed_ticks_in_final_epoch {
                failures.push(format!(
                    "insufficient confirmed ticks in final epoch {final_epoch}: [{start_tick}..={min_confirmed_end}] (count={span} < required={})",
                    spec.expected_min_confirmed_ticks_in_final_epoch
                ));
            }
            if span > 0 {
                let mut per_peer_final: Vec<(&str, BTreeMap<u64, &LockstepTickRecord>)> =
                    Vec::with_capacity(journals.len());
                for j in journals {
                    let mut m = BTreeMap::new();
                    for rec in &j.ticks {
                        if rec.epoch == final_epoch {
                            m.insert(rec.gameplay_tick, rec);
                        }
                    }
                    per_peer_final.push((&j.report.name, m));
                }
                checked_final_ticks = compare_epoch_ticks(
                    final_epoch,
                    start_tick,
                    min_confirmed_end,
                    &per_peer_final,
                    &mut failures,
                    &mut first_diff,
                );
                if checked_final_ticks > 0 {
                    verified_common_epochs.push(final_epoch);
                }
            }
        } else if let Some(maps) = peer_maps
            && maps.len() >= 2
        {
            // Intermediate common epoch shared by >=2 surviving peers!
            let removed_at_next: BTreeSet<PlayerId> = transitions_by_epoch
                .get(&(ep + 1))
                .and_then(|v| v.first())
                .map(|(_, tr)| tr.removed_players.iter().copied().collect())
                .unwrap_or_default();

            let common_end = if let Some(next_act) = next_ep_act {
                next_act
            } else {
                maps.iter()
                    .filter_map(|(_, _, m)| {
                        m.values()
                            .filter(|r| r.confirmed_tick.is_some_and(|c| c >= r.gameplay_tick))
                            .map(|r| r.gameplay_tick)
                            .max()
                    })
                    .min()
                    .unwrap_or(0)
            };

            let continuous_maps: Vec<(&str, BTreeMap<u64, &LockstepTickRecord>)> = maps
                .iter()
                .filter(|(_, pid, _)| !pid.is_some_and(|id| removed_at_next.contains(&id)))
                .map(|(n, _, m)| (*n, m.clone()))
                .collect();
            let departed_maps: Vec<(&str, BTreeMap<u64, &LockstepTickRecord>)> = maps
                .iter()
                .filter(|(_, pid, _)| pid.is_some_and(|id| removed_at_next.contains(&id)))
                .map(|(n, _, m)| (*n, m.clone()))
                .collect();

            if common_end >= start_tick && continuous_maps.len() >= 2 {
                let cnt = compare_epoch_ticks(
                    ep,
                    start_tick,
                    common_end,
                    &continuous_maps,
                    &mut failures,
                    &mut first_diff,
                );
                checked_intermediate_ticks += cnt;
                if cnt > 0 {
                    verified_common_epochs.push(ep);
                }
            }
            // For a peer that gracefully left at the end of epoch `ep` (and later rejoined),
            // verify zero internal gaps over its own confirmed span and bit-exact parity with
            // continuous peers on every tick it ran before leaving.
            if let Some(ref_cont) = continuous_maps.first() {
                for (dep_name, dep_map) in &departed_maps {
                    let dep_end = dep_map
                        .keys()
                        .copied()
                        .max()
                        .unwrap_or(0)
                        .min(common_end);
                    if dep_end >= start_tick {
                        let pair = vec![(ref_cont.0, ref_cont.1.clone()), (*dep_name, dep_map.clone())];
                        let _ = compare_epoch_ticks(
                            ep,
                            start_tick,
                            dep_end,
                            &pair,
                            &mut failures,
                            &mut first_diff,
                        );
                    }
                }
            }
        }
    }

    IndependentGroupVerdict {
        failures,
        first_diff,
        final_epoch_common_start,
        final_epoch_common_end,
        checked_confirmed_ticks: checked_final_ticks,
        checked_intermediate_ticks,
        verified_common_epochs,
        bidirectional_links,
        max_wait_ms,
        max_recovery_ms,
    }
}

/// Compares final post-replay confirmed ticks `[start_tick..=end_tick]` of `epoch` across all
/// participating peers for zero gaps, non-empty bit-exact `state_hash` & `extended_state_hash`,
/// exact `inputs_by_player`, and exact `applied_orders`.
fn compare_epoch_ticks(
    epoch: u64,
    start_tick: u64,
    end_tick: u64,
    peer_maps: &[(&str, BTreeMap<u64, &LockstepTickRecord>)],
    failures: &mut Vec<String>,
    first_diff: &mut Option<NetFirstDiff>,
) -> u64 {
    if peer_maps.is_empty() || end_tick < start_tick {
        return 0;
    }
    let mut checked = 0u64;
    for t in start_tick..=end_tick {
        let (ref_name, ref_map) = &peer_maps[0];
        let Some(ref_rec) = ref_map.get(&t) else {
            failures.push(format!(
                "gap in epoch {epoch} tick records on '{ref_name}' at tick {t}"
            ));
            continue;
        };
        if ref_rec.state_hash.is_empty() || ref_rec.extended_state_hash.is_empty() {
            failures.push(format!(
                "empty state/extended hash on '{ref_name}' at epoch {epoch} tick {t}"
            ));
            continue;
        }
        for (peer_name, map) in &peer_maps[1..] {
            let Some(rec) = map.get(&t) else {
                failures.push(format!(
                    "gap in epoch {epoch} tick records on '{peer_name}' at tick {t}"
                ));
                continue;
            };
            if rec.state_hash != ref_rec.state_hash
                || rec.extended_state_hash != ref_rec.extended_state_hash
            {
                if first_diff.is_none() {
                    *first_diff = Some(NetFirstDiff {
                        gameplay_tick: t,
                        peer_a: (*ref_name).to_string(),
                        peer_b: (*peer_name).to_string(),
                        state_hash_a: ref_rec.state_hash.clone(),
                        state_hash_b: rec.state_hash.clone(),
                        extended_hash_a: ref_rec.extended_state_hash.clone(),
                        extended_hash_b: rec.extended_state_hash.clone(),
                    });
                }
                failures.push(format!(
                    "confirmed tick {t} hash divergence between '{ref_name}' and '{peer_name}' in epoch {epoch}"
                ));
            }
            if rec.inputs_by_player != ref_rec.inputs_by_player {
                failures.push(format!(
                    "confirmed tick {t} inputs_by_player mismatch between '{ref_name}' and '{peer_name}' in epoch {epoch}"
                ));
            }
            if rec.applied_orders != ref_rec.applied_orders {
                failures.push(format!(
                    "confirmed tick {t} applied_orders mismatch between '{ref_name}' and '{peer_name}' in epoch {epoch}"
                ));
            }
        }
        checked += 1;
    }
    checked
}

/// Loads flushed pre-SIGKILL JSONL ticks & transition records of a killed peer and independently
/// verifies all of its confirmed ticks against the surviving peers' journals in the same epochs!
fn verify_prekill_peer_against_survivors(
    out_dir: &Path,
    killed_name: &str,
    survivors: &[&LoadedPeerJournal],
    verdict: &mut IndependentGroupVerdict,
) -> u64 {
    let prekill_path = out_dir.join(format!("peer-{killed_name}-prekill.json"));
    let Ok(prekill_raw) = fs::read_to_string(&prekill_path) else {
        verdict.failures.push(format!(
            "missing pre-SIGKILL summary file {}",
            prekill_path.display()
        ));
        return 0;
    };
    let Ok(prekill_status) = serde_json::from_str::<DynPeerLiveStatus>(&prekill_raw) else {
        verdict.failures.push(format!(
            "failed to parse pre-SIGKILL summary {}",
            prekill_path.display()
        ));
        return 0;
    };
    let prekill_confirmed = prekill_status.confirmed_tick.unwrap_or(0);
    if prekill_confirmed == 0 {
        verdict.failures.push(format!(
            "killed peer '{killed_name}' had confirmed_tick=0 before SIGKILL"
        ));
        return 0;
    }

    let ticks_path = out_dir.join(format!("peer-{killed_name}-ticks.jsonl"));
    let Ok(raw) = fs::read_to_string(&ticks_path) else {
        verdict.failures.push(format!(
            "missing pre-SIGKILL tick journal {}",
            ticks_path.display()
        ));
        return 0;
    };
    // Reduce to the latest post-replay version of every (epoch, gameplay_tick) that was
    // confirmed by the peer prior to SIGKILL (`gameplay_tick <= prekill_confirmed`).
    // Note: in Rollback mode, a tick confirmed without misprediction has `rec.confirmed_tick == Some(t-1)`
    // at emit time and becomes confirmed on the next poll without re-emitting a replay record.
    let mut killed_by_epoch: BTreeMap<u64, BTreeMap<u64, LockstepTickRecord>> = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(rec) = serde_json::from_str::<LockstepTickRecord>(trimmed) {
            if rec.epoch == 0 {
                verdict.failures.push(format!(
                    "killed peer '{killed_name}' emitted invalid epoch=0 tick {}",
                    rec.gameplay_tick
                ));
                continue;
            }
            if rec.gameplay_tick <= prekill_confirmed
                || rec.confirmed_tick.is_some_and(|c| c >= rec.gameplay_tick)
            {
                killed_by_epoch
                    .entry(rec.epoch)
                    .or_default()
                    .insert(rec.gameplay_tick, rec);
            }
        }
    }
    let mut total_checked = 0u64;
    for (ep, killed_map) in &killed_by_epoch {
        for surv in survivors {
            let mut surv_map: BTreeMap<u64, &LockstepTickRecord> = BTreeMap::new();
            for rec in &surv.ticks {
                if rec.epoch == *ep {
                    surv_map.insert(rec.gameplay_tick, rec);
                }
            }
            for (&t, krec) in killed_map {
                let Some(srec) = surv_map.get(&t) else {
                    continue;
                };
                if krec.state_hash != srec.state_hash
                    || krec.extended_state_hash != srec.extended_state_hash
                {
                    if verdict.first_diff.is_none() {
                        verdict.first_diff = Some(NetFirstDiff {
                            gameplay_tick: t,
                            peer_a: killed_name.to_string(),
                            peer_b: surv.report.name.clone(),
                            state_hash_a: krec.state_hash.clone(),
                            state_hash_b: srec.state_hash.clone(),
                            extended_hash_a: krec.extended_state_hash.clone(),
                            extended_hash_b: srec.extended_state_hash.clone(),
                        });
                    }
                    verdict.failures.push(format!(
                        "pre-SIGKILL tick {t} hash mismatch between killed '{killed_name}' and survivor '{}' in epoch {ep}",
                        surv.report.name
                    ));
                }
                if krec.inputs_by_player != srec.inputs_by_player {
                    verdict.failures.push(format!(
                        "pre-SIGKILL tick {t} inputs_by_player mismatch between killed '{killed_name}' and survivor '{}' in epoch {ep}",
                        surv.report.name
                    ));
                }
                if krec.applied_orders != srec.applied_orders {
                    verdict.failures.push(format!(
                        "pre-SIGKILL tick {t} applied_orders mismatch between killed '{killed_name}' and survivor '{}' in epoch {ep}",
                        surv.report.name
                    ));
                }
                total_checked += 1;
            }
        }
    }
    total_checked
}

fn finalize_outcome(
    id: &str,
    name: &str,
    sync_mode: SyncMode,
    peer_count: usize,
    started: Instant,
    scen_dir: &Path,
    res: Result<(String, Vec<String>, Option<NetFirstDiff>, serde_json::Value), String>,
) -> NetScenarioOutcome {
    let sync_str = format!("{sync_mode:?}").to_lowercase();
    let duration_ms = started.elapsed().as_millis() as u64;
    let outcome = match res {
        Ok((summary, failures, first_diff, metrics)) => NetScenarioOutcome {
            id: id.to_string(),
            name: name.to_string(),
            sync_mode: sync_str,
            passed: failures.is_empty(),
            duration_ms,
            peer_count,
            summary,
            failures,
            first_diff,
            metrics,
            artifact_dir: Some(scen_dir.to_string_lossy().to_string()),
        },
        Err(err) => NetScenarioOutcome {
            id: id.to_string(),
            name: name.to_string(),
            sync_mode: sync_str,
            passed: false,
            duration_ms,
            peer_count,
            summary: format!("ERROR: {err}"),
            failures: vec![err],
            first_diff: None,
            metrics: serde_json::json!({}),
            artifact_dir: Some(scen_dir.to_string_lossy().to_string()),
        },
    };
    if let Some(diff) = &outcome.first_diff
        && let Ok(j) = serde_json::to_string_pretty(diff)
    {
        let _ = fs::write(scen_dir.join("first-divergence.json"), j);
    }
    if let Ok(j) = serde_json::to_string_pretty(&outcome) {
        let _ = fs::write(scen_dir.join("verdict.json"), j);
    }
    outcome
}

fn find_host_name<'a>(cluster: &DynNetCluster, names: &[&'a str]) -> Result<&'a str, String> {
    for &n in names {
        if cluster.status(n).is_some_and(|s| s.is_host) {
            return Ok(n);
        }
    }
    Err(format!("no host found among {names:?}"))
}

fn run_net_01(opts: &LightyearSuiteOptions, scen_dir: &Path) -> NetScenarioOutcome {
    let t0 = Instant::now();
    let res = (|| {
        let mut c = DynNetCluster::new(opts, scen_dir.to_path_buf())?;
        let room = format!("ly-net01-{}", opts.seed);
        c.spawn_peer("A", &room, 2, opts.seed, None, 14_000)?;
        c.spawn_peer("B", &room, 2, opts.seed, None, 14_000)?;
        let (roster, host) = c.wait_ready_mesh(&["A", "B"], 1, Duration::from_secs(16))?;
        c.send("A", &DynPeerCommand::MoveOrder { id: 101, target: [4.0, -4.0] })?;
        c.send("B", &DynPeerCommand::MoveOrder { id: 102, target: [-4.0, 4.0] })?;
        c.wait_confirmed_ticks(&["A", "B"], 14, Duration::from_secs(12))?;
        c.shutdown_all();

        let ja = load_peer_journal(scen_dir, "A")?;
        let jb = load_peer_journal(scen_dir, "B")?;
        let v = verify_room_journals(
            &[&ja, &jb],
            &IndependentGroupCheckSpec {
                expected_peer_count: 2,
                expected_min_epoch: 1,
                expected_min_confirmed_ticks_in_final_epoch: 12,
                require_distinct_colors: true,
                require_full_mesh_links: true,
                expected_exact_once_order_ids: vec![101, 102],
                late_joiner_names: Vec::new(),
            },
        );
        let summary = format!(
            "roster={} host={host} links={} confirmed_eq={} ({}..={})",
            roster.len(),
            v.bidirectional_links,
            v.checked_confirmed_ticks,
            v.final_epoch_common_start,
            v.final_epoch_common_end
        );
        Ok((
            summary,
            v.failures,
            v.first_diff,
            serde_json::json!({
                "links": v.bidirectional_links,
                "checked_ticks": v.checked_confirmed_ticks,
                "max_wait_ms": v.max_wait_ms,
            }),
        ))
    })();
    finalize_outcome("NET-01", "simul-join-2-peers", opts.sync_mode, 2, t0, scen_dir, res)
}

fn run_net_02(opts: &LightyearSuiteOptions, scen_dir: &Path) -> NetScenarioOutcome {
    let t0 = Instant::now();
    let res = (|| {
        let mut c = DynNetCluster::new(opts, scen_dir.to_path_buf())?;
        let room = format!("ly-net02-{}", opts.seed);
        let names = ["P1", "P2", "P3", "P4", "P5", "P6"];
        c.spawn_peer("P1", &room, 1, opts.seed, None, 16_000)?;
        c.wait_ready_mesh(&["P1"], 1, Duration::from_secs(12))?;
        c.wait_confirmed_ticks(&["P1"], 4, Duration::from_secs(10))?;

        let mut step_epochs = vec![1u64];
        for idx in 1..names.len() {
            let new_name = names[idx];
            c.spawn_peer(new_name, &room, 2, opts.seed, None, 20_000)?;
            let active = &names[..=idx];
            let target_ep = (idx as u64) + 1;
            let _ = c.wait_ready_mesh(active, target_ep, Duration::from_secs(24))?;
            let base = c
                .status("P1")
                .and_then(|s| s.confirmed_tick)
                .unwrap_or(0);
            c.wait_confirmed_ticks(active, base + 4, Duration::from_secs(12))?;
            step_epochs.push(target_ep);
        }
        c.send("P6", &DynPeerCommand::MoveOrder { id: 206, target: [3.0, 3.0] })?;
        let final_base = c
            .status("P1")
            .and_then(|s| s.confirmed_tick)
            .unwrap_or(0);
        c.wait_confirmed_ticks(&names, final_base + 8, Duration::from_secs(12))?;
        c.shutdown_all();

        let journals: Vec<LoadedPeerJournal> = names
            .iter()
            .map(|n| load_peer_journal(scen_dir, n))
            .collect::<Result<_, _>>()?;
        let refs: Vec<&LoadedPeerJournal> = journals.iter().collect();
        let v = verify_room_journals(
            &refs,
            &IndependentGroupCheckSpec {
                expected_peer_count: 6,
                expected_min_epoch: 6,
                expected_min_confirmed_ticks_in_final_epoch: 8,
                require_distinct_colors: true,
                require_full_mesh_links: true,
                expected_exact_once_order_ids: vec![206],
                late_joiner_names: vec!["P2".into(), "P3".into(), "P4".into(), "P5".into(), "P6".into()],
            },
        );
        let summary = format!(
            "steps=1->6 epochs={step_epochs:?} links={}/15 confirmed_eq={} max_wait={}ms max_rec={}ms",
            v.bidirectional_links, v.checked_confirmed_ticks, v.max_wait_ms, v.max_recovery_ms
        );
        Ok((
            summary,
            v.failures,
            v.first_diff,
            serde_json::json!({
                "links": v.bidirectional_links,
                "checked_ticks": v.checked_confirmed_ticks,
                "max_wait_ms": v.max_wait_ms,
                "max_recovery_ms": v.max_recovery_ms,
            }),
        ))
    })();
    finalize_outcome("NET-02", "sequential-join-6-peers", opts.sync_mode, 6, t0, scen_dir, res)
}

fn run_net_03(opts: &LightyearSuiteOptions, scen_dir: &Path) -> NetScenarioOutcome {
    let t0 = Instant::now();
    let res = (|| {
        let mut c = DynNetCluster::new(opts, scen_dir.to_path_buf())?;
        let room = format!("ly-net03-{}", opts.seed);
        let names = ["A", "B", "C", "D", "E", "F"];
        for &n in &names {
            c.spawn_peer(n, &room, 6, opts.seed, None, 22_000)?;
        }
        let (_, host) = c.wait_ready_mesh(&names, 1, Duration::from_secs(24))?;
        c.send("A", &DynPeerCommand::MoveOrder { id: 301, target: [0.0, 0.0] })?;
        c.send("F", &DynPeerCommand::MoveOrder { id: 306, target: [-5.0, 5.0] })?;
        c.wait_confirmed_ticks(&names, 14, Duration::from_secs(14))?;
        c.shutdown_all();

        let journals: Vec<LoadedPeerJournal> = names
            .iter()
            .map(|n| load_peer_journal(scen_dir, n))
            .collect::<Result<_, _>>()?;
        let refs: Vec<&LoadedPeerJournal> = journals.iter().collect();
        let v = verify_room_journals(
            &refs,
            &IndependentGroupCheckSpec {
                expected_peer_count: 6,
                expected_min_epoch: 1,
                expected_min_confirmed_ticks_in_final_epoch: 12,
                require_distinct_colors: true,
                require_full_mesh_links: true,
                expected_exact_once_order_ids: vec![301, 306],
                late_joiner_names: Vec::new(),
            },
        );
        let summary = format!(
            "6-peer full-mesh host={host} links={}/15 confirmed_eq={}",
            v.bidirectional_links, v.checked_confirmed_ticks
        );
        Ok((
            summary,
            v.failures,
            v.first_diff,
            serde_json::json!({
                "links": v.bidirectional_links,
                "checked_ticks": v.checked_confirmed_ticks,
            }),
        ))
    })();
    finalize_outcome("NET-03", "simul-join-6-peers-full-mesh", opts.sync_mode, 6, t0, scen_dir, res)
}

fn run_net_04(opts: &LightyearSuiteOptions, scen_dir: &Path) -> NetScenarioOutcome {
    let t0 = Instant::now();
    let res = (|| {
        let mut c = DynNetCluster::new(opts, scen_dir.to_path_buf())?;
        let room = format!("ly-net04-{}", opts.seed);
        c.spawn_peer("A", &room, 2, opts.seed, Some(1001), 16_000)?;
        c.spawn_peer("B", &room, 2, opts.seed, Some(1002), 16_000)?;
        c.wait_ready_mesh(&["A", "B"], 1, Duration::from_secs(16))?;
        c.send(
            "A",
            &DynPeerCommand::Input {
                forward: 1,
                strafe: 0,
                turn: 0,
                world_relative: true,
            },
        )?;
        c.send(
            "B",
            &DynPeerCommand::Input {
                forward: 0,
                strafe: 1,
                turn: 0,
                world_relative: true,
            },
        )?;
        c.send("A", &DynPeerCommand::MoveOrder { id: 401, target: [4.0, 4.0] })?;
        c.wait_confirmed_ticks(&["A", "B"], 10, Duration::from_secs(10))?;
        let a_tick_before_c = c
            .status("A")
            .and_then(|s| s.calculated_tick)
            .unwrap_or(0);

        // Phase 2: Late-join C while A & B keep moving without pausing!
        c.spawn_peer("C", &room, 2, opts.seed, Some(1003), 18_000)?;
        c.wait_ready_mesh(&["A", "B", "C"], 2, Duration::from_secs(20))?;
        let c_act_e2 = c
            .status("C")
            .and_then(|s| s.confirmed_tick)
            .unwrap_or(0);
        c.send("C", &DynPeerCommand::MoveOrder { id: 403, target: [-4.0, -4.0] })?;
        c.wait_confirmed_ticks(&["A", "B", "C"], c_act_e2 + 12, Duration::from_secs(12))?;

        // Phase 3: End-to-end host crash (SIGKILL host A) -> 2-of-3 migration to B (1002) ->
        // B+C keep moving and execute new order 404 exact-once in epoch 3!
        let kill_at = Instant::now();
        c.sigkill_peer("A")?;
        let (roster_e3, host_e3) =
            c.wait_ready_mesh(&["B", "C"], 3, Duration::from_secs(20))?;
        let mig_ms = kill_at.elapsed().as_millis() as u64;
        c.send(
            "B",
            &DynPeerCommand::Input {
                forward: 1,
                strafe: 0,
                turn: 0,
                world_relative: true,
            },
        )?;
        c.send(
            "C",
            &DynPeerCommand::Input {
                forward: 0,
                strafe: -1,
                turn: 0,
                world_relative: true,
            },
        )?;
        let e3_base = c.status("B").and_then(|s| s.confirmed_tick).unwrap_or(0);
        c.send("B", &DynPeerCommand::MoveOrder { id: 404, target: [5.0, -3.0] })?;
        c.wait_confirmed_ticks(&["B", "C"], e3_base + 12, Duration::from_secs(12))?;
        c.shutdown_all();

        let jb = load_peer_journal(scen_dir, "B")?;
        let jc = load_peer_journal(scen_dir, "C")?;
        let mut v = verify_room_journals(
            &[&jb, &jc],
            &IndependentGroupCheckSpec {
                expected_peer_count: 2,
                expected_min_epoch: 3,
                expected_min_confirmed_ticks_in_final_epoch: 10,
                require_distinct_colors: true,
                require_full_mesh_links: true,
                expected_exact_once_order_ids: vec![403, 404],
                late_joiner_names: vec!["C".into()],
            },
        );
        // Independently verify killed host A's pre-SIGKILL ticks against B & C across epochs 1 & 2!
        let prekill_checked = verify_prekill_peer_against_survivors(scen_dir, "A", &[&jb, &jc], &mut v);
        if prekill_checked == 0 {
            v.failures.push("zero pre-SIGKILL confirmed ticks verified for killed host A".to_string());
        }
        if roster_e3 != vec![1002, 1003] || host_e3 != 1002 {
            v.failures.push(format!(
                "expected post-SIGKILL epoch 3 roster=[1002, 1003] host=1002, got roster={roster_e3:?} host={host_e3}"
            ));
        }
        let b_o401 = jb
            .events
            .iter()
            .filter(|e| matches!(e, RecordedGameEvent::OrderApplied { id: 401, .. }))
            .count();
        if b_o401 != 1 {
            v.failures.push(format!("peer 'B' applied pre-join order 401 {b_o401} times (expected 1)"));
        }
        let c_join_tr = jc.epochs.iter().find(|e| e.to_epoch == 2);
        if let Some(tr) = c_join_tr {
            if tr.activation_tick <= a_tick_before_c {
                v.failures.push(format!(
                    "existing peers did not keep advancing while C caught up (act={} <= before_c={a_tick_before_c})",
                    tr.activation_tick
                ));
            }
        } else {
            v.failures.push("missing epoch 2 transition record on C".to_string());
        }
        let summary = format!(
            "A+B->late-join C(replayed={},act={}>{a_tick_before_c})->SIGKILL A(mig={mig_ms}ms,host={host_e3})->B+C eq={} inter={} prekill={prekill_checked}",
            jc.report.dynamic_stats.catchup_replayed_ticks,
            c_join_tr.map_or(0, |t| t.activation_tick),
            v.checked_confirmed_ticks,
            v.checked_intermediate_ticks,
        );
        Ok((
            summary,
            v.failures,
            v.first_diff,
            serde_json::json!({
                "catchup_replayed_ticks": jc.report.dynamic_stats.catchup_replayed_ticks,
                "a_tick_before_c": a_tick_before_c,
                "host_migration_ms": mig_ms,
                "checked_ticks_final_epoch": v.checked_confirmed_ticks,
                "checked_ticks_intermediate_epochs": v.checked_intermediate_ticks,
                "verified_common_epochs": v.verified_common_epochs,
                "prekill_checked_ticks": prekill_checked,
                "max_wait_ms": v.max_wait_ms,
            }),
        ))
    })();
    finalize_outcome("NET-04", "late-join-during-motion-3-peers", opts.sync_mode, 3, t0, scen_dir, res)
}

fn run_net_05(opts: &LightyearSuiteOptions, scen_dir: &Path) -> NetScenarioOutcome {
    let t0 = Instant::now();
    let res = (|| {
        let mut c = DynNetCluster::new(opts, scen_dir.to_path_buf())?;
        let room = format!("ly-net05-{}", opts.seed);
        c.spawn_peer("A", &room, 2, opts.seed, Some(1001), 16_000)?;
        c.spawn_peer("B", &room, 2, opts.seed, Some(1002), 16_000)?;
        c.wait_ready_mesh(&["A", "B"], 1, Duration::from_secs(16))?;

        let a_init = c
            .status("A")
            .and_then(|s| s.players.iter().find(|p| p.id == 1001))
            .map(|p| p.position)
            .unwrap_or([0.0, 0.6, 0.0]);
        // Pick an unobstructed reachable goal ~8.5m away inside arena bounds so A is mid-transit
        // when C joins AND completes navigation to the exact same target in epoch 2!
        let dx = if a_init[0] >= 0.0 { -8.5_f32 } else { 8.5_f32 };
        let dz = if a_init[2] >= 0.0 { -2.5_f32 } else { 2.5_f32 };
        let goal = [
            (a_init[0] + dx).clamp(-15.0, 15.0),
            (a_init[2] + dz).clamp(-15.0, 15.0),
        ];
        let dist_xz = |pos: [f32; 3], target: [f32; 2]| -> f32 {
            let ex = pos[0] - target[0];
            let ez = pos[2] - target[1];
            (ex * ex + ez * ez).sqrt()
        };

        c.send("A", &DynPeerCommand::MoveOrder { id: 501, target: goal })?;
        c.wait_confirmed_ticks(&["A", "B"], 6, Duration::from_secs(10))?;

        c.spawn_peer("C", &room, 2, opts.seed, Some(1003), 18_000)?;
        c.wait_ready_mesh(&["A", "B", "C"], 2, Duration::from_secs(20))?;

        let c_a_at_join = c
            .status("C")
            .and_then(|s| s.players.iter().find(|p| p.id == 1001))
            .cloned();
        let c_saw_exact_target = c_a_at_join.as_ref().and_then(|p| p.move_target).is_some_and(|t| {
            (t[0] - goal[0]).abs() <= 1e-3 && (t[1] - goal[1]).abs() <= 1e-3
        });
        let dist_at_join = c_a_at_join
            .as_ref()
            .map(|p| dist_xz(p.position, goal))
            .unwrap_or(999.0);

        // Wait until A actually continues executing MoveOrder(501) and reaches the original goal
        // (`move_target == None` and `dist <= 0.65m`) on ALL THREE peers A, B, and C!
        c.wait_until(
            Duration::from_secs(16),
            "A reaches original RTS MoveOrder(501) goal on A, B, C",
            |cl| {
                for &n in &["A", "B", "C"] {
                    let st = cl
                        .status(n)
                        .ok_or_else(|| format!("missing status from '{n}'"))?;
                    if let Some(err) = &st.error {
                        return Err(format!("peer '{n}' error: {err}"));
                    }
                    let pa = st
                        .players
                        .iter()
                        .find(|p| p.id == 1001)
                        .ok_or_else(|| format!("peer '{n}' missing player 1001"))?;
                    let d = dist_xz(pa.position, goal);
                    if pa.move_target.is_some() || d > 0.65 {
                        return Err(format!(
                            "peer '{n}' A not yet arrived: dist={d:.2}m target={:?}",
                            pa.move_target
                        ));
                    }
                }
                Ok(())
            },
        )?;
        let reached_tick = ["A", "B", "C"]
            .iter()
            .filter_map(|&n| c.status(n).and_then(|s| s.confirmed_tick))
            .max()
            .unwrap_or(0);
        c.wait_confirmed_ticks(&["A", "B", "C"], reached_tick + 6, Duration::from_secs(10))?;
        c.shutdown_all();

        let ja = load_peer_journal(scen_dir, "A")?;
        let jb = load_peer_journal(scen_dir, "B")?;
        let jc = load_peer_journal(scen_dir, "C")?;
        let mut v = verify_room_journals(
            &[&ja, &jb, &jc],
            &IndependentGroupCheckSpec {
                expected_peer_count: 3,
                expected_min_epoch: 2,
                expected_min_confirmed_ticks_in_final_epoch: 10,
                require_distinct_colors: true,
                require_full_mesh_links: true,
                expected_exact_once_order_ids: Vec::new(),
                late_joiner_names: vec!["C".into()],
            },
        );
        if !c_saw_exact_target {
            v.failures.push(format!(
                "late joiner C did not observe A's exact original RTS target {goal:?} upon joining (saw {:?})",
                c_a_at_join.and_then(|p| p.move_target)
            ));
        }
        let mut final_dists = Vec::new();
        for j in [&ja, &jb, &jc] {
            let pa = j.report.final_players.iter().find(|p| p.id == 1001);
            let d = pa.map(|p| dist_xz(p.position, goal)).unwrap_or(999.0);
            final_dists.push(d);
            if d > 0.65 || pa.is_none_or(|p| p.move_target.is_some()) {
                v.failures.push(format!(
                    "peer '{}' did not complete original MoveOrder(501) to {goal:?}: dist={d:.3}m target={:?}",
                    j.report.name,
                    pa.and_then(|p| p.move_target)
                ));
            }
        }
        if dist_at_join <= 1.0 {
            v.failures.push(format!(
                "A was already at goal when C joined (dist_at_join={dist_at_join:.2}m) — late-join did not occur mid-order"
            ));
        }
        // Order 501 applied exact-once on A & B (before join), and 0 duplicate events on C.
        for j in [&ja, &jb] {
            let cnt = j
                .events
                .iter()
                .filter(|e| matches!(e, RecordedGameEvent::OrderApplied { id: 501, .. }))
                .count();
            if cnt != 1 {
                v.failures.push(format!("peer '{}' applied order 501 {cnt} times (expected 1)", j.report.name));
            }
        }
        let c_dup = jc
            .events
            .iter()
            .filter(|e| matches!(e, RecordedGameEvent::OrderApplied { id: 501, .. }))
            .count();
        if c_dup != 0 {
            v.failures.push(format!("late joiner C re-emitted pre-join order 501 ({c_dup} times)"));
        }

        let summary = format!(
            "late-join C during RTS MoveOrder(501): target_match={c_saw_exact_target} dist={dist_at_join:.2}m->{:.2}m replayed={} confirmed_eq={} inter={}",
            final_dists.first().copied().unwrap_or(999.0),
            jc.report.dynamic_stats.catchup_replayed_ticks,
            v.checked_confirmed_ticks,
            v.checked_intermediate_ticks,
        );
        Ok((
            summary,
            v.failures,
            v.first_diff,
            serde_json::json!({
                "goal": goal,
                "c_saw_exact_target": c_saw_exact_target,
                "dist_at_join_m": dist_at_join,
                "final_dists_m": final_dists,
                "catchup_replayed_ticks": jc.report.dynamic_stats.catchup_replayed_ticks,
                "checked_ticks": v.checked_confirmed_ticks,
                "checked_intermediate_ticks": v.checked_intermediate_ticks,
            }),
        ))
    })();
    finalize_outcome("NET-05", "late-join-during-rts-order-3-peers", opts.sync_mode, 3, t0, scen_dir, res)
}

fn run_net_06(opts: &LightyearSuiteOptions, scen_dir: &Path) -> NetScenarioOutcome {
    let t0 = Instant::now();
    let res = (|| {
        let mut c = DynNetCluster::new(opts, scen_dir.to_path_buf())?;
        let room = format!("ly-net06-{}", opts.seed);
        let all = ["A", "B", "C", "D"];
        for (idx, &n) in all.iter().enumerate() {
            c.spawn_peer(n, &room, 4, opts.seed, Some(1001 + idx as u64), 18_000)?;
        }
        c.wait_ready_mesh(&all, 1, Duration::from_secs(20))?;
        c.wait_confirmed_ticks(&all, 10, Duration::from_secs(12))?;

        // Graceful leave of non-host D (1004).
        c.send("D", &DynPeerCommand::Leave)?;
        let rem = ["A", "B", "C"];
        let (roster2, host2) = c.wait_ready_mesh(&rem, 2, Duration::from_secs(16))?;
        c.send("A", &DynPeerCommand::MoveOrder { id: 601, target: [5.0, -2.0] })?;
        let base = c.status("A").and_then(|s| s.confirmed_tick).unwrap_or(0);
        c.wait_confirmed_ticks(&rem, base + 12, Duration::from_secs(12))?;
        c.shutdown_all();

        let journals: Vec<LoadedPeerJournal> = rem
            .iter()
            .map(|n| load_peer_journal(scen_dir, n))
            .collect::<Result<_, _>>()?;
        let refs: Vec<&LoadedPeerJournal> = journals.iter().collect();
        let mut v = verify_room_journals(
            &refs,
            &IndependentGroupCheckSpec {
                expected_peer_count: 3,
                expected_min_epoch: 2,
                expected_min_confirmed_ticks_in_final_epoch: 10,
                require_distinct_colors: true,
                require_full_mesh_links: true,
                expected_exact_once_order_ids: vec![601],
                late_joiner_names: Vec::new(),
            },
        );
        if roster2.contains(&1004) {
            v.failures.push("departed peer D(1004) still present in roster".to_string());
        }
        if host2 != 1001 {
            v.failures.push(format!("host unexpectedly changed on non-host leave: {host2}"));
        }
        let summary = format!(
            "graceful leave D: survivors=3 host={host2} confirmed_eq={} recovery={}ms",
            v.checked_confirmed_ticks, v.max_recovery_ms
        );
        Ok((
            summary,
            v.failures,
            v.first_diff,
            serde_json::json!({
                "checked_ticks": v.checked_confirmed_ticks,
                "max_recovery_ms": v.max_recovery_ms,
            }),
        ))
    })();
    finalize_outcome("NET-06", "graceful-leave-4-peers", opts.sync_mode, 4, t0, scen_dir, res)
}

fn run_net_07(opts: &LightyearSuiteOptions, scen_dir: &Path) -> NetScenarioOutcome {
    let t0 = Instant::now();
    let res = (|| {
        let mut c = DynNetCluster::new(opts, scen_dir.to_path_buf())?;
        let room = format!("ly-net07-{}", opts.seed);
        let all = ["A", "B", "C", "D"];
        for (idx, &n) in all.iter().enumerate() {
            c.spawn_peer(n, &room, 4, opts.seed, Some(1001 + idx as u64), 18_000)?;
        }
        c.wait_ready_mesh(&all, 1, Duration::from_secs(20))?;
        c.wait_confirmed_ticks(&all, 10, Duration::from_secs(12))?;

        let kill_at = Instant::now();
        c.sigkill_peer("D")?;
        let rem = ["A", "B", "C"];
        let (roster2, host2) = c.wait_ready_mesh(&rem, 2, Duration::from_secs(20))?;
        let detect_ms = kill_at.elapsed().as_millis() as u64;
        c.send("B", &DynPeerCommand::MoveOrder { id: 702, target: [-6.0, 3.0] })?;
        let base = c.status("A").and_then(|s| s.confirmed_tick).unwrap_or(0);
        c.wait_confirmed_ticks(&rem, base + 12, Duration::from_secs(12))?;
        c.shutdown_all();

        let journals: Vec<LoadedPeerJournal> = rem
            .iter()
            .map(|n| load_peer_journal(scen_dir, n))
            .collect::<Result<_, _>>()?;
        let refs: Vec<&LoadedPeerJournal> = journals.iter().collect();
        let mut v = verify_room_journals(
            &refs,
            &IndependentGroupCheckSpec {
                expected_peer_count: 3,
                expected_min_epoch: 2,
                expected_min_confirmed_ticks_in_final_epoch: 10,
                require_distinct_colors: true,
                require_full_mesh_links: true,
                expected_exact_once_order_ids: vec![702],
                late_joiner_names: Vec::new(),
            },
        );
        if roster2.contains(&1004) {
            v.failures.push("killed non-host D(1004) still in roster".to_string());
        }
        if host2 != 1001 {
            v.failures.push(format!("host changed unexpectedly on non-host crash: {host2}"));
        }
        let prekill_checked = verify_prekill_peer_against_survivors(scen_dir, "D", &refs, &mut v);
        if prekill_checked == 0 {
            v.failures.push("zero pre-SIGKILL confirmed ticks verified for killed peer D".to_string());
        }
        let summary = format!(
            "SIGKILL non-host D detected+recovered in {detect_ms}ms, survivors=3 host={host2} confirmed_eq={}",
            v.checked_confirmed_ticks
        );
        Ok((
            summary,
            v.failures,
            v.first_diff,
            serde_json::json!({
                "detect_and_recover_ms": detect_ms,
                "checked_ticks": v.checked_confirmed_ticks,
            }),
        ))
    })();
    finalize_outcome("NET-07", "crash-non-host-4-peers", opts.sync_mode, 4, t0, scen_dir, res)
}

fn run_net_08(opts: &LightyearSuiteOptions, scen_dir: &Path) -> NetScenarioOutcome {
    let t0 = Instant::now();
    let res = (|| {
        let mut c = DynNetCluster::new(opts, scen_dir.to_path_buf())?;
        let room = format!("ly-net08-{}", opts.seed);
        let all = ["A", "B", "C", "D", "E", "F"];
        for (idx, &n) in all.iter().enumerate() {
            c.spawn_peer(n, &room, 6, opts.seed, Some(1001 + idx as u64), 22_000)?;
        }
        let (_, old_host) = c.wait_ready_mesh(&all, 1, Duration::from_secs(24))?;
        c.send("B", &DynPeerCommand::MoveOrder { id: 801, target: [8.0, -5.0] })?;
        c.wait_confirmed_ticks(&all, 10, Duration::from_secs(12))?;

        let host_name = find_host_name(&c, &all)?;
        let kill_at = Instant::now();
        c.sigkill_peer(host_name)?;
        let rem: Vec<&str> = all.iter().copied().filter(|&n| n != host_name).collect();
        let (roster2, new_host) = c.wait_ready_mesh(&rem, 2, Duration::from_secs(24))?;
        let mig_ms = kill_at.elapsed().as_millis() as u64;
        c.send("F", &DynPeerCommand::MoveOrder { id: 806, target: [-7.0, 4.0] })?;
        let base = c.status(rem[0]).and_then(|s| s.confirmed_tick).unwrap_or(0);
        c.wait_confirmed_ticks(&rem, base + 12, Duration::from_secs(14))?;
        c.shutdown_all();

        let journals: Vec<LoadedPeerJournal> = rem
            .iter()
            .map(|n| load_peer_journal(scen_dir, n))
            .collect::<Result<_, _>>()?;
        let refs: Vec<&LoadedPeerJournal> = journals.iter().collect();
        let mut v = verify_room_journals(
            &refs,
            &IndependentGroupCheckSpec {
                expected_peer_count: 5,
                expected_min_epoch: 2,
                expected_min_confirmed_ticks_in_final_epoch: 10,
                require_distinct_colors: true,
                require_full_mesh_links: true,
                expected_exact_once_order_ids: vec![801, 806],
                late_joiner_names: Vec::new(),
            },
        );
        if roster2.contains(&old_host) || new_host == old_host {
            v.failures.push(format!("host migration failed: old={old_host} new={new_host} roster={roster2:?}"));
        }
        let prekill_checked =
            verify_prekill_peer_against_survivors(scen_dir, host_name, &refs, &mut v);
        if prekill_checked == 0 {
            v.failures.push(format!(
                "zero pre-SIGKILL confirmed ticks verified for killed host {host_name}"
            ));
        }
        let summary = format!(
            "SIGKILL host {host_name}({old_host}) -> successor {new_host} in {mig_ms}ms, links={}/10 confirmed_eq={}",
            v.bidirectional_links, v.checked_confirmed_ticks
        );
        Ok((
            summary,
            v.failures,
            v.first_diff,
            serde_json::json!({
                "host_migration_ms": mig_ms,
                "old_host": old_host,
                "new_host": new_host,
                "links": v.bidirectional_links,
                "checked_ticks": v.checked_confirmed_ticks,
            }),
        ))
    })();
    finalize_outcome("NET-08", "crash-host-6-peers", opts.sync_mode, 6, t0, scen_dir, res)
}

fn run_net_09(opts: &LightyearSuiteOptions, scen_dir: &Path) -> NetScenarioOutcome {
    let t0 = Instant::now();
    let res = (|| {
        let mut c = DynNetCluster::new(opts, scen_dir.to_path_buf())?;
        let room = format!("ly-net09-{}", opts.seed);
        for (idx, &n) in ["A", "B", "C"].iter().enumerate() {
            c.spawn_peer(n, &room, 3, opts.seed, Some(1001 + idx as u64), 16_000)?;
        }
        c.wait_ready_mesh(&["A", "B", "C"], 1, Duration::from_secs(18))?;
        c.wait_confirmed_ticks(&["A", "B", "C"], 8, Duration::from_secs(10))?;

        // C leaves gracefully -> epoch 2 ([A, B]).
        c.send("C", &DynPeerCommand::Leave)?;
        let (roster2, _) = c.wait_ready_mesh(&["A", "B"], 2, Duration::from_secs(16))?;
        c.send("A", &DynPeerCommand::MoveOrder { id: 901, target: [6.0, 2.0] })?;
        let base2 = c.status("A").and_then(|s| s.confirmed_tick).unwrap_or(0);
        c.wait_confirmed_ticks(&["A", "B"], base2 + 8, Duration::from_secs(10))?;

        // C rejoins the same room -> epoch 3 ([A, B, C]).
        c.send("C", &DynPeerCommand::Rejoin { room: room.clone() })?;
        c.wait_ready_mesh(&["A", "B", "C"], 3, Duration::from_secs(20))?;
        c.send("C", &DynPeerCommand::MoveOrder { id: 903, target: [-6.0, -2.0] })?;
        let base3 = c.status("C").and_then(|s| s.confirmed_tick).unwrap_or(0);
        c.wait_confirmed_ticks(&["A", "B", "C"], base3 + 12, Duration::from_secs(12))?;
        c.shutdown_all();

        let ja = load_peer_journal(scen_dir, "A")?;
        let jb = load_peer_journal(scen_dir, "B")?;
        let jc = load_peer_journal(scen_dir, "C")?;
        let mut v = verify_room_journals(
            &[&ja, &jb, &jc],
            &IndependentGroupCheckSpec {
                expected_peer_count: 3,
                expected_min_epoch: 3,
                expected_min_confirmed_ticks_in_final_epoch: 10,
                require_distinct_colors: true,
                require_full_mesh_links: true,
                expected_exact_once_order_ids: vec![903],
                late_joiner_names: vec!["C".into()],
            },
        );
        if roster2.contains(&1003) {
            v.failures.push("C(1003) was not removed during epoch 2 before rejoin".to_string());
        }
        let summary = format!(
            "leave+rejoin C: epoch 1->2->3 replayed={} confirmed_eq={}",
            jc.report.dynamic_stats.catchup_replayed_ticks, v.checked_confirmed_ticks
        );
        Ok((
            summary,
            v.failures,
            v.first_diff,
            serde_json::json!({
                "rejoin_catchup_ticks": jc.report.dynamic_stats.catchup_replayed_ticks,
                "checked_ticks": v.checked_confirmed_ticks,
            }),
        ))
    })();
    finalize_outcome("NET-09", "rejoin-3-peers", opts.sync_mode, 3, t0, scen_dir, res)
}

fn run_net_10(opts: &LightyearSuiteOptions, scen_dir: &Path) -> NetScenarioOutcome {
    let t0 = Instant::now();
    let res = (|| {
        let mut c = DynNetCluster::new(opts, scen_dir.to_path_buf())?;
        let room_a = format!("ly-net10-alpha-{}", opts.seed);
        let room_b = format!("ly-net10-beta-{}", opts.seed);
        let alpha = ["A1", "A2", "A3"];
        let beta = ["B1", "B2", "B3"];
        for (idx, &n) in alpha.iter().enumerate() {
            c.spawn_peer(n, &room_a, 3, opts.seed, Some(2001 + idx as u64), 18_000)?;
        }
        for (idx, &n) in beta.iter().enumerate() {
            c.spawn_peer(n, &room_b, 3, opts.seed.wrapping_add(1), Some(3001 + idx as u64), 18_000)?;
        }
        let (ra, ha) = c.wait_ready_mesh(&alpha, 1, Duration::from_secs(20))?;
        let (rb, hb) = c.wait_ready_mesh(&beta, 1, Duration::from_secs(20))?;
        c.send("A1", &DynPeerCommand::MoveOrder { id: 1001, target: [5.0, 5.0] })?;
        c.send("B1", &DynPeerCommand::MoveOrder { id: 1002, target: [-5.0, -5.0] })?;
        c.wait_confirmed_ticks(&alpha, 14, Duration::from_secs(12))?;
        c.wait_confirmed_ticks(&beta, 14, Duration::from_secs(12))?;
        c.shutdown_all();

        let ja: Vec<LoadedPeerJournal> = alpha
            .iter()
            .map(|n| load_peer_journal(scen_dir, n))
            .collect::<Result<_, _>>()?;
        let jb: Vec<LoadedPeerJournal> = beta
            .iter()
            .map(|n| load_peer_journal(scen_dir, n))
            .collect::<Result<_, _>>()?;
        let ra_refs: Vec<&LoadedPeerJournal> = ja.iter().collect();
        let rb_refs: Vec<&LoadedPeerJournal> = jb.iter().collect();

        let va = verify_room_journals(
            &ra_refs,
            &IndependentGroupCheckSpec {
                expected_peer_count: 3,
                expected_min_epoch: 1,
                expected_min_confirmed_ticks_in_final_epoch: 12,
                require_distinct_colors: true,
                require_full_mesh_links: true,
                expected_exact_once_order_ids: vec![1001],
                late_joiner_names: Vec::new(),
            },
        );
        let vb = verify_room_journals(
            &rb_refs,
            &IndependentGroupCheckSpec {
                expected_peer_count: 3,
                expected_min_epoch: 1,
                expected_min_confirmed_ticks_in_final_epoch: 12,
                require_distinct_colors: true,
                require_full_mesh_links: true,
                expected_exact_once_order_ids: vec![1002],
                late_joiner_names: Vec::new(),
            },
        );

        let mut failures = Vec::new();
        failures.extend(va.failures);
        failures.extend(vb.failures);
        let set_a: BTreeSet<PlayerId> = ra.iter().copied().collect();
        let set_b: BTreeSet<PlayerId> = rb.iter().copied().collect();
        if !set_a.is_disjoint(&set_b) {
            failures.push(format!("cross-room roster overlap: alpha={ra:?} beta={rb:?}"));
        }
        // Ensure zero cross-room order leakage!
        for j in &ja {
            if j.events.iter().any(|e| matches!(e, RecordedGameEvent::OrderApplied { id: 1002, .. })) {
                failures.push(format!("room-alpha peer '{}' leaked room-beta order 1002", j.report.name));
            }
        }
        for j in &jb {
            if j.events.iter().any(|e| matches!(e, RecordedGameEvent::OrderApplied { id: 1001, .. })) {
                failures.push(format!("room-beta peer '{}' leaked room-alpha order 1001", j.report.name));
            }
        }

        let summary = format!(
            "2 isolated rooms on 1 signaling: alpha(host={ha},eq={}) beta(host={hb},eq={}) overlap=0",
            va.checked_confirmed_ticks, vb.checked_confirmed_ticks
        );
        Ok((
            summary,
            failures,
            va.first_diff.or(vb.first_diff),
            serde_json::json!({
                "alpha_checked_ticks": va.checked_confirmed_ticks,
                "beta_checked_ticks": vb.checked_confirmed_ticks,
            }),
        ))
    })();
    finalize_outcome("NET-10", "room-isolation-3-plus-3", opts.sync_mode, 6, t0, scen_dir, res)
}

fn run_net_11(opts: &LightyearSuiteOptions, scen_dir: &Path) -> NetScenarioOutcome {
    let t0 = Instant::now();
    let res = (|| {
        let mut c = DynNetCluster::new(opts, scen_dir.to_path_buf())?;
        let room = format!("ly-net11-{}", opts.seed);
        let mut alive: Vec<&str> = vec!["A", "B", "C", "D", "E", "F"];
        for (idx, &n) in alive.iter().enumerate() {
            c.spawn_peer(n, &room, 6, opts.seed, Some(1001 + idx as u64), 22_000)?;
        }
        let (_, mut cur_host) = c.wait_ready_mesh(&alive, 1, Duration::from_secs(24))?;
        c.wait_confirmed_ticks(&alive, 8, Duration::from_secs(12))?;

        let mut host_chain = vec![cur_host];
        let mut killed_hosts: Vec<&str> = Vec::new();
        let mut mig_times_ms = Vec::new();
        let mut expected_orders = Vec::new();

        for step in 1..=3usize {
            let host_name = find_host_name(&c, &alive)?;
            let kill_at = Instant::now();
            c.sigkill_peer(host_name)?;
            killed_hosts.push(host_name);
            alive.retain(|&n| n != host_name);
            let target_epoch = (step as u64) + 1;
            let (_, next_host) = c.wait_ready_mesh(&alive, target_epoch, Duration::from_secs(24))?;
            mig_times_ms.push(kill_at.elapsed().as_millis() as u64);
            if next_host == cur_host {
                return Err(format!("migration {step} did not elect a new host ({cur_host})"));
            }
            cur_host = next_host;
            host_chain.push(cur_host);

            let oid = 1100 + step as u64;
            expected_orders.push(oid);
            c.send(
                alive[0],
                &DynPeerCommand::MoveOrder {
                    id: oid,
                    target: [(step as f32) * 2.0, -(step as f32) * 2.0],
                },
            )?;
            let base = c
                .status(alive[0])
                .and_then(|s| s.confirmed_tick)
                .unwrap_or(0);
            c.wait_confirmed_ticks(&alive, base + 8, Duration::from_secs(14))?;
        }
        c.shutdown_all();

        let journals: Vec<LoadedPeerJournal> = alive
            .iter()
            .map(|n| load_peer_journal(scen_dir, n))
            .collect::<Result<_, _>>()?;
        let refs: Vec<&LoadedPeerJournal> = journals.iter().collect();
        let mut v = verify_room_journals(
            &refs,
            &IndependentGroupCheckSpec {
                expected_peer_count: 3,
                expected_min_epoch: 4,
                expected_min_confirmed_ticks_in_final_epoch: 8,
                require_distinct_colors: true,
                require_full_mesh_links: true,
                expected_exact_once_order_ids: expected_orders,
                late_joiner_names: Vec::new(),
            },
        );
        for kh in &killed_hosts {
            let prekill_checked = verify_prekill_peer_against_survivors(scen_dir, kh, &refs, &mut v);
            if prekill_checked == 0 {
                v.failures.push(format!(
                    "zero pre-SIGKILL confirmed ticks verified for killed host {kh}"
                ));
            }
        }
        let summary = format!(
            "3 consecutive host kills 6->5->4->3: hosts={host_chain:?} mig_ms={mig_times_ms:?} confirmed_eq={}",
            v.checked_confirmed_ticks
        );
        Ok((
            summary,
            v.failures,
            v.first_diff,
            serde_json::json!({
                "host_chain": host_chain,
                "migration_ms": mig_times_ms,
                "checked_ticks": v.checked_confirmed_ticks,
            }),
        ))
    })();
    finalize_outcome(
        "NET-11",
        "sequential-host-migrations-6-peers",
        opts.sync_mode,
        6,
        t0,
        scen_dir,
        res,
    )
}

fn run_net_12(opts: &LightyearSuiteOptions, scen_dir: &Path) -> NetScenarioOutcome {
    let t0 = Instant::now();
    let res = (|| {
        let mut c = DynNetCluster::new(opts, scen_dir.to_path_buf())?;
        let room = format!("ly-net12-{}", opts.seed);
        let active = ["A", "B", "C", "D"];
        for (idx, &n) in active.iter().enumerate() {
            c.spawn_peer(n, &room, 4, opts.seed, Some(1001 + idx as u64), 18_000)?;
        }
        c.wait_ready_mesh(&active, 1, Duration::from_secs(20))?;
        c.wait_confirmed_ticks(&active, 8, Duration::from_secs(12))?;

        let conf_before = active
            .iter()
            .filter_map(|&n| c.status(n).and_then(|s| s.confirmed_tick))
            .min()
            .unwrap_or(0);

        // Terminate the dedicated sr2-signaling server while the 4-peer WebRTC mesh is active!
        c.kill_signaling();

        // Wait until all 4 active peers observe SignalingStatus::Lost while staying Ready!
        c.wait_until(
            Duration::from_secs(10),
            "all 4 active peers surface SignalingStatus::Lost",
            |cl| {
                for &n in &active {
                    let st = cl.status(n).ok_or_else(|| format!("missing '{n}'"))?;
                    if st.state != "Ready" {
                        return Err(format!("active peer '{n}' dropped out of Ready: {} ({:?})", st.state, st.error));
                    }
                    if st.signaling_status != "Lost" {
                        return Err(format!("peer '{n}' signaling_status={} != Lost", st.signaling_status));
                    }
                }
                Ok(())
            },
        )?;

        // Submit new MoveOrder AFTER signaling died -> must execute and confirm on all 4 peers!
        c.send("A", &DynPeerCommand::MoveOrder { id: 1201, target: [7.0, -7.0] })?;
        c.wait_confirmed_ticks(&active, conf_before + 14, Duration::from_secs(12))?;

        // Spawn newcomer E targeting the dead signaling server -> must fail cleanly with SignalingStatus::Lost!
        c.spawn_peer("E", &room, 2, opts.seed, Some(1005), 8_000)?;
        c.wait_until(
            Duration::from_secs(12),
            "newcomer E fails cleanly with SignalingStatus::Lost",
            |cl| {
                let st = cl.status("E").ok_or_else(|| "missing status from E".to_string())?;
                if st.state != "Failed" {
                    return Err(format!("E state={} != Failed", st.state));
                }
                if st.signaling_status != "Lost" {
                    return Err(format!("E signaling_status={} != Lost", st.signaling_status));
                }
                Ok(())
            },
        )?;

        // Verify all 4 original peers are STILL Ready, advancing, and unperturbed after E failed!
        let conf_after_e = active
            .iter()
            .filter_map(|&n| c.status(n).and_then(|s| s.confirmed_tick))
            .min()
            .unwrap_or(0);
        c.wait_confirmed_ticks(&active, conf_after_e + 6, Duration::from_secs(10))?;
        c.shutdown_all();

        let journals: Vec<LoadedPeerJournal> = active
            .iter()
            .map(|n| load_peer_journal(scen_dir, n))
            .collect::<Result<_, _>>()?;
        let je = load_peer_journal(scen_dir, "E")?;
        let refs: Vec<&LoadedPeerJournal> = journals.iter().collect();
        let mut v = verify_room_journals(
            &refs,
            &IndependentGroupCheckSpec {
                expected_peer_count: 4,
                expected_min_epoch: 1,
                expected_min_confirmed_ticks_in_final_epoch: conf_before + 18,
                require_distinct_colors: true,
                require_full_mesh_links: true,
                expected_exact_once_order_ids: vec![1201],
                late_joiner_names: Vec::new(),
            },
        );
        for j in &journals {
            if j.report.signaling_status != "Lost" || j.report.signaling_error.is_none() {
                v.failures.push(format!(
                    "active peer '{}' did not record SignalingStatus::Lost + diagnostic error",
                    j.report.name
                ));
            }
        }
        if je.report.final_state != "Failed"
            || je.report.signaling_status != "Lost"
            || je.report.peer_count != 0
        {
            v.failures.push(format!(
                "newcomer E did not fail cleanly on dead signaling: state={} sig={} peers={}",
                je.report.final_state, je.report.signaling_status, je.report.peer_count
            ));
        }

        let summary = format!(
            "signaling killed: 4 active peers preserved (links={}/6, sig=Lost, order 1201 confirmed, eq={}), newcomer E=Failed(sig=Lost)",
            v.bidirectional_links, v.checked_confirmed_ticks
        );
        Ok((
            summary,
            v.failures,
            v.first_diff,
            serde_json::json!({
                "links": v.bidirectional_links,
                "checked_ticks": v.checked_confirmed_ticks,
                "newcomer_state": je.report.final_state,
                "newcomer_signaling": je.report.signaling_status,
            }),
        ))
    })();
    finalize_outcome("NET-12", "signaling-kill-4-plus-1-peers", opts.sync_mode, 5, t0, scen_dir, res)
}

/// Runs the Lightyear multi-process `NET-01…NET-12` dynamic-room suite for `opts.sync_mode`.
pub fn run_lightyear_net_suite(opts: LightyearSuiteOptions) -> ExitCode {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mode_slug = format!("{:?}", opts.sync_mode).to_lowercase();
    let run_id = format!("lightyear-net-{mode_slug}-{ts}-{}", std::process::id());
    let run_dir = opts.artifacts_root.join(&run_id);
    if let Err(err) = fs::create_dir_all(&run_dir) {
        eprintln!("Failed to create artifact dir {}: {err}", run_dir.display());
        return ExitCode::FAILURE;
    }

    type RunnerFn = fn(&LightyearSuiteOptions, &Path) -> NetScenarioOutcome;
    let all: [(&str, &str, RunnerFn); 12] = [
        ("NET-01", "simul-join-2-peers", run_net_01),
        ("NET-02", "sequential-join-6-peers", run_net_02),
        ("NET-03", "simul-join-6-peers-full-mesh", run_net_03),
        ("NET-04", "late-join-during-motion-3-peers", run_net_04),
        ("NET-05", "late-join-during-rts-order-3-peers", run_net_05),
        ("NET-06", "graceful-leave-4-peers", run_net_06),
        ("NET-07", "crash-non-host-4-peers", run_net_07),
        ("NET-08", "crash-host-6-peers", run_net_08),
        ("NET-09", "rejoin-3-peers", run_net_09),
        ("NET-10", "room-isolation-3-plus-3", run_net_10),
        ("NET-11", "sequential-host-migrations-6-peers", run_net_11),
        ("NET-12", "signaling-kill-4-plus-1-peers", run_net_12),
    ];

    let selected: Vec<_> = if let Some(filter) = &opts.scenario_filter {
        let needle = filter.to_ascii_lowercase();
        all.iter()
            .copied()
            .filter(|(id, name, _)| {
                id.to_ascii_lowercase().contains(&needle)
                    || name.to_ascii_lowercase().contains(&needle)
            })
            .collect()
    } else {
        all.to_vec()
    };

    if selected.is_empty() {
        eprintln!(
            "No Lightyear NET scenarios matched filter {:?} (expected NET-01..NET-12).",
            opts.scenario_filter
        );
        return ExitCode::FAILURE;
    }

    println!(
        "=== SR2 Lightyear Dynamic Room NET Suite [sync={mode_slug} hz={} delay={} window={} seed={}] ===",
        opts.tick_rate_hz, opts.input_delay_ticks, opts.prediction_window_ticks, opts.seed
    );

    let mut outcomes = Vec::new();
    for (id, name, func) in selected {
        let scen_dir = run_dir.join(format!("{id}-{name}"));
        let outcome = func(&opts, &scen_dir);
        let tag = if outcome.passed { "PASS" } else { "FAIL" };
        println!(
            "  [{tag}] {id:<6} {name:<36} ({} ms) — {}",
            outcome.duration_ms, outcome.summary
        );
        if !outcome.passed {
            for f in &outcome.failures {
                println!("         FAIL: {f}");
            }
        }
        outcomes.push(outcome);
    }

    let passed = outcomes.iter().filter(|o| o.passed).count();
    let failed = outcomes.len() - passed;
    let report = NetSuiteReport {
        run_id: run_id.clone(),
        provider: "lightyear".to_string(),
        mode: "process".to_string(),
        suite: "net".to_string(),
        sync_mode: mode_slug,
        tick_rate_hz: opts.tick_rate_hz,
        input_delay_ticks: opts.input_delay_ticks,
        prediction_window_ticks: opts.prediction_window_ticks,
        seed: opts.seed,
        passed,
        failed,
        scenarios: outcomes,
    };
    let report_path = run_dir.join("report.json");
    if let Ok(json) = serde_json::to_string_pretty(&report) {
        let _ = fs::write(&report_path, json);
    }
    println!("Artifacts saved to: {}", report_path.display());
    println!("Summary: {passed} passed, {failed} failed");

    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sr2_protocol::ArenaSnapshot;

    #[allow(clippy::too_many_arguments)]
    fn make_journal(
        name: &str,
        pid: u32,
        local_id: PlayerId,
        roster: Vec<PlayerId>,
        epoch: u64,
        peer_count: usize,
        tick_range: std::ops::RangeInclusive<u64>,
        hash_suffix: &str,
        ext_suffix: &str,
        dropped: u64,
        catchup_replayed: u64,
        order_ids: &[u64],
    ) -> LoadedPeerJournal {
        let players: Vec<DynPeerPlayerView> = roster
            .iter()
            .enumerate()
            .map(|(i, &id)| DynPeerPlayerView {
                id,
                color_index: i as u8,
                position: [0.0, 0.6, 0.0],
                velocity: [0.0, 0.0, 0.0],
                move_target: None,
            })
            .collect();
        let act_tick = tick_range.start().saturating_sub(1);
        let max_tick = *tick_range.end();
        let ticks: Vec<LockstepTickRecord> = tick_range
            .map(|t| LockstepTickRecord {
                epoch,
                gameplay_tick: t,
                network_tick: t as u32,
                substep_count: 6,
                sim_unit_steps: t,
                sim_physics_steps: t,
                confirmed_tick: Some(t),
                wall_ms: t * 33,
                state_hash: format!("sh-{t}-{hash_suffix}"),
                extended_state_hash: format!("eh-{t}-{ext_suffix}"),
                is_replay: false,
                is_provisional: false,
                unit_contact_ticks: 0,
                applied_orders: Vec::new(),
                inputs_by_player: BTreeMap::new(),
                snapshot: ArenaSnapshot {
                    tick: t,
                    tick_rate_hz: 30,
                    room_seed: 12345,
                    arena_half_extent: 20.0,
                    players: Vec::new(),
                },
            })
            .collect();
        let epochs = vec![EpochTransitionRecord {
            from_epoch: epoch.saturating_sub(1),
            to_epoch: epoch,
            reason: "late_join".to_string(),
            activation_tick: act_tick,
            previous_roster: Vec::new(),
            new_roster: roster.clone(),
            previous_host: None,
            new_host: elect_room_coordinator(&roster),
            added_players: Vec::new(),
            removed_players: Vec::new(),
            base_state_hash: "base-sh".to_string(),
            base_extended_state_hash: "base-eh".to_string(),
            catchup_snapshot_tick: Some(act_tick),
            catchup_replayed_ticks: catchup_replayed,
            wait_ms: 40,
            recovery_ms: 25,
            wall_ms: 100,
        }];
        let events: Vec<RecordedGameEvent> = order_ids
            .iter()
            .map(|&id| RecordedGameEvent::OrderApplied {
                epoch,
                tick: act_tick + 2,
                player: local_id,
                id,
            })
            .collect();
        let dynamic_stats = DynamicRoomStats {
            catchup_replayed_ticks: catchup_replayed,
            ..Default::default()
        };

        let connected_peers: Vec<PlayerId> = roster
            .iter()
            .copied()
            .filter(|&id| id != local_id)
            .take(peer_count)
            .collect();

        LoadedPeerJournal {
            report: DynPeerFinalReport {
                name: name.to_string(),
                pid,
                room: "test".to_string(),
                sync_mode: "rollback".to_string(),
                final_state: "Ready".to_string(),
                final_epoch: epoch,
                local_player_id: Some(local_id),
                host_player_id: elect_room_coordinator(&roster),
                is_host: elect_room_coordinator(&roster) == Some(local_id),
                peer_count,
                connected_peers,
                final_roster: roster,
                final_players: players,
                calculated_tick: Some(max_tick),
                confirmed_tick: Some(max_tick),
                signaling_status: "Connected".to_string(),
                signaling_error: None,
                ch0_tx_packets: 20,
                ch0_rx_packets: 20,
                ch1_tx_messages: 5,
                ch1_rx_messages: 5,
                lockstep_tick_records_dropped: dropped,
                streamed_tick_count: ticks.len(),
                dynamic_stats,
                error: None,
            },
            ticks,
            epochs,
            events,
        }
    }

    #[test]
    fn net_verifier_passes_valid_journals_and_rejects_hash_diff_gaps_drops_links_dups_and_zero_catchup() {
        let roster = vec![1001, 1002, 1003];
        let spec = IndependentGroupCheckSpec {
            expected_peer_count: 3,
            expected_min_epoch: 2,
            expected_min_confirmed_ticks_in_final_epoch: 10,
            require_distinct_colors: true,
            require_full_mesh_links: true,
            expected_exact_once_order_ids: vec![501],
            late_joiner_names: vec!["C".into()],
        };

        let ja = make_journal("A", 101, 1001, roster.clone(), 2, 2, 11..=20, "ok", "ok", 0, 0, &[501]);
        let jb = make_journal("B", 102, 1002, roster.clone(), 2, 2, 11..=20, "ok", "ok", 0, 0, &[501]);
        let jc = make_journal("C", 103, 1003, roster.clone(), 2, 2, 11..=20, "ok", "ok", 0, 4, &[501]);

        let ok = verify_room_journals(&[&ja, &jb, &jc], &spec);
        assert!(ok.failures.is_empty(), "valid journals failed: {:?}", ok.failures);
        assert_eq!(ok.checked_confirmed_ticks, 10);
        assert_eq!(ok.bidirectional_links, 3);

        // 1. Extended hash divergence on tick 15 must fail with exact first_diff.gameplay_tick == 15.
        let mut jc_ext_diff = jc.clone();
        jc_ext_diff.ticks[4].extended_state_hash = "corrupted-ext".to_string();
        let bad_ext = verify_room_journals(&[&ja, &jb, &jc_ext_diff], &spec);
        assert!(!bad_ext.failures.is_empty());
        assert_eq!(bad_ext.first_diff.as_ref().map(|d| d.gameplay_tick), Some(15));

        // 2. Gap in confirmed ticks (drop tick 14 on B) must fail.
        let mut jb_gap = jb.clone();
        jb_gap.ticks.retain(|r| r.gameplay_tick != 14);
        let bad_gap = verify_room_journals(&[&ja, &jb_gap, &jc], &spec);
        assert!(bad_gap.failures.iter().any(|f| f.contains("gap")));

        // 3. Dropped tick records must fail.
        let mut ja_drop = ja.clone();
        ja_drop.report.lockstep_tick_records_dropped = 1;
        let bad_drop = verify_room_journals(&[&ja_drop, &jb, &jc], &spec);
        assert!(bad_drop.failures.iter().any(|f| f.contains("dropped")));

        // 4. One-way asymmetric link (A sees B & C, B sees only A -> missing B<->C mutual link!) must fail!
        let mut jb_one_way = jb.clone();
        jb_one_way.report.connected_peers = vec![1001]; // B does NOT see C, while C still sees B!
        let bad_one_way = verify_room_journals(&[&ja, &jb_one_way, &jc], &spec);
        assert!(
            bad_one_way
                .failures
                .iter()
                .any(|f| f.contains("full-mesh") && f.contains("one_way")),
            "expected one-way link failure, got {:?}",
            bad_one_way.failures
        );
        assert_eq!(bad_one_way.bidirectional_links, 2);

        // 5. Duplicate OrderApplied across epoch must fail.
        let mut ja_dup = ja.clone();
        ja_dup.events.push(RecordedGameEvent::OrderApplied {
            epoch: 2,
            tick: 13,
            player: 1001,
            id: 501,
        });
        let bad_dup = verify_room_journals(&[&ja_dup, &jb, &jc], &spec);
        assert!(bad_dup.failures.iter().any(|f| f.contains("exact-once")));

        // 6. Late joiner with catchup_replayed_ticks == 0 must fail.
        let mut jc_no_cu = jc.clone();
        jc_no_cu.report.dynamic_stats.catchup_replayed_ticks = 0;
        let bad_cu = verify_room_journals(&[&ja, &jb, &jc_no_cu], &spec);
        assert!(bad_cu.failures.iter().any(|f| f.contains("catchup_replayed_ticks")));

        // 7. epoch=0 tick substitution must fail!
        let mut jb_ep0 = jb.clone();
        jb_ep0.ticks[0].epoch = 0;
        let bad_ep0 = verify_room_journals(&[&ja, &jb_ep0, &jc], &spec);
        assert!(bad_ep0.failures.iter().any(|f| f.contains("epoch=0")));

        // 8. Missing intermediate epoch (peer jumps from epoch 1 to epoch 3, skipping epoch 2) must fail!
        let mut ja_3 = make_journal("A", 101, 1001, roster.clone(), 3, 2, 21..=30, "ok", "ok", 0, 0, &[501]);
        let mut jb_3 = make_journal("B", 102, 1002, roster.clone(), 3, 2, 21..=30, "ok", "ok", 0, 0, &[501]);
        let mut jc_3 = make_journal("C", 103, 1003, roster.clone(), 3, 2, 21..=30, "ok", "ok", 0, 4, &[501]);
        let make_ep_tr = |ep: u64, act: u64| EpochTransitionRecord {
            from_epoch: ep - 1,
            to_epoch: ep,
            reason: "step".to_string(),
            activation_tick: act,
            previous_roster: roster.clone(),
            new_roster: roster.clone(),
            previous_host: Some(1001),
            new_host: Some(1001),
            added_players: Vec::new(),
            removed_players: Vec::new(),
            base_state_hash: format!("bsh-{ep}"),
            base_extended_state_hash: format!("beh-{ep}"),
            catchup_snapshot_tick: None,
            catchup_replayed_ticks: 0,
            wait_ms: 20,
            recovery_ms: 10,
            wall_ms: ep * 100,
        };
        let make_ep_ticks = |ep: u64, range: std::ops::RangeInclusive<u64>, suf: &str| -> Vec<LockstepTickRecord> {
            range
                .map(|t| LockstepTickRecord {
                    epoch: ep,
                    gameplay_tick: t,
                    network_tick: t as u32,
                    substep_count: 6,
                    sim_unit_steps: t,
                    sim_physics_steps: t,
                    confirmed_tick: Some(t),
                    wall_ms: t * 33,
                    state_hash: format!("sh-{ep}-{t}-{suf}"),
                    extended_state_hash: format!("eh-{ep}-{t}-{suf}"),
                    is_replay: false,
                    is_provisional: false,
                    unit_contact_ticks: 0,
                    applied_orders: Vec::new(),
                    inputs_by_player: BTreeMap::new(),
                    snapshot: ArenaSnapshot {
                        tick: t,
                        tick_rate_hz: 30,
                        room_seed: 12345,
                        arena_half_extent: 20.0,
                        players: Vec::new(),
                    },
                })
                .collect()
        };
        for j in [&mut ja_3, &mut jb_3, &mut jc_3] {
            j.epochs = vec![make_ep_tr(1, 0), make_ep_tr(2, 10), make_ep_tr(3, 20)];
            let mut all_ticks = make_ep_ticks(1, 1..=10, "ok");
            all_ticks.extend(make_ep_ticks(2, 11..=20, "ok"));
            all_ticks.extend(j.ticks.clone());
            j.ticks = all_ticks;
        }
        let spec3 = IndependentGroupCheckSpec {
            expected_min_epoch: 3,
            ..spec.clone()
        };
        let ok3 = verify_room_journals(&[&ja_3, &jb_3, &jc_3], &spec3);
        assert!(ok3.failures.is_empty(), "valid 3-epoch journals failed: {:?}", ok3.failures);
        assert_eq!(ok3.checked_intermediate_ticks, 20);
        assert_eq!(ok3.verified_common_epochs, vec![1, 2, 3]);

        // 8a. Skip intermediate epoch 2 on peer B -> must fail!
        let mut jb_skip = jb_3.clone();
        jb_skip.epochs.retain(|tr| tr.to_epoch != 2);
        let bad_skip = verify_room_journals(&[&ja_3, &jb_skip, &jc_3], &spec3);
        assert!(
            bad_skip.failures.iter().any(|f| f.contains("skipped intermediate epoch 2")),
            "expected skipped intermediate epoch failure, got {:?}",
            bad_skip.failures
        );

        // 8b. Intermediate epoch 2 inputs_by_player mismatch on tick 15 -> must fail!
        let mut jc_inter_inp = jc_3.clone();
        let t15 = jc_inter_inp
            .ticks
            .iter_mut()
            .find(|r| r.epoch == 2 && r.gameplay_tick == 15)
            .unwrap();
        t15.inputs_by_player.insert(
            1001,
            sr2_protocol::TickInput {
                held: MoveInput {
                    forward: 1,
                    strafe: 0,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
                orders: Vec::new(),
            },
        );
        let bad_inter_inp = verify_room_journals(&[&ja_3, &jb_3, &jc_inter_inp], &spec3);
        assert!(
            bad_inter_inp
                .failures
                .iter()
                .any(|f| f.contains("inputs_by_player") && f.contains("epoch 2")),
            "expected intermediate inputs_by_player failure, got {:?}",
            bad_inter_inp.failures
        );

        // 8c. Intermediate epoch 2 applied_orders mismatch on tick 16 -> must fail!
        let mut jb_inter_ord = jb_3.clone();
        let t16 = jb_inter_ord
            .ticks
            .iter_mut()
            .find(|r| r.epoch == 2 && r.gameplay_tick == 16)
            .unwrap();
        t16.applied_orders.push(sr2_networking::AppliedOrderSummary {
            tick: 16,
            player: 1002,
            order_id: 999,
            kind: sr2_protocol::OneShotOrderKind::Cancel,
        });
        let bad_inter_ord = verify_room_journals(&[&ja_3, &jb_inter_ord, &jc_3], &spec3);
        assert!(
            bad_inter_ord
                .failures
                .iter()
                .any(|f| f.contains("applied_orders") && f.contains("epoch 2")),
            "expected intermediate applied_orders failure, got {:?}",
            bad_inter_ord.failures
        );

        // 8d. Legitimate leave-then-rejoin (C removed in epoch 2, rejoined in epoch 3) MUST pass
        // while verifying epoch 1 across A/B/C (up to C's exit) and epoch 2 across A/B!
        let mut ja_rj = ja_3.clone();
        let mut jb_rj = jb_3.clone();
        let mut jc_rj = jc_3.clone();
        for j in [&mut ja_rj, &mut jb_rj] {
            j.epochs[1].new_roster = vec![1001, 1002];
            j.epochs[1].removed_players = vec![1003];
            j.epochs[2].previous_roster = vec![1001, 1002];
            j.epochs[2].added_players = vec![1003];
            j.epochs[2].reason = "rejoin".to_string();
        }
        jc_rj.epochs = vec![ja_rj.epochs[0].clone(), ja_rj.epochs[2].clone()];
        jc_rj.ticks.retain(|r| (r.epoch == 1 && r.gameplay_tick <= 9) || r.epoch == 3);
        let ok_rj = verify_room_journals(&[&ja_rj, &jb_rj, &jc_rj], &spec3);
        assert!(
            ok_rj.failures.is_empty(),
            "legitimate leave-then-rejoin failed: {:?}",
            ok_rj.failures
        );
    }
}
