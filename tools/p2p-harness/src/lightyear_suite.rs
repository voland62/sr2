//! Phase 1.6 Lightyear + Avian 3D multi-process P2P harness runner and standalone peer subcommand.
//!
//! Exercises:
//! - Independent OS processes over real `sr2-signaling` and Matchbox WebRTC (`ch0` + `ch1`).
//! - `SEAM-01` (`lightyear-seam-collision`): agreed `ch1` handshake, `P2PStarted`, bidirectional
//!   input exchange (zero State Sync pose corrections), observable local and remote movement on
//!   both peers, and real Avian 3D physical cube-vs-cube collision (`unit_contact_ticks > 0`) on
//!   both peers.
//! - `SEAM-02` (`lightyear-incompatible-config`): incompatible `ch1` config explicitly rejected
//!   by both peers before `P2PStart` and before any gameplay tick.
//! - `SESSION-01` (`session-01-lifecycle`): unmodified `sr2_session_contract::Case::lifecycle()`
//!   against a live 2-process Lightyear + Avian peer pair.
//! - `SESSION-02` (`session-02-move-order`): unmodified `sr2_session_contract::Case::move_order()`
//!   against a live 2-process Lightyear + Avian peer pair.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as ProcessCommand, ExitCode, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sr2_networking::{LightyearAvianSession, LightyearSessionConfig};
use sr2_protocol::session::{Command as SessionCommand, GameSession, SessionState, SyncMode};
use sr2_protocol::{DEFAULT_ROOM_ID, DEFAULT_SIGNALING_URL, MoveInput, PlayerId};
use sr2_session_contract::Case;

const POLL_SLEEP: Duration = Duration::from_millis(12);
const SIGNALING_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// Grace window after `SessionState::Failed` so the background `smol` WebRTC thread
/// flushes queued `ch1` `Hello` / `Reject` SCTP packets before the peer process exits.
const FAILED_TRANSPORT_FLUSH_WINDOW: Duration = Duration::from_millis(400);
/// Hard safety margin above a peer's `duration_ms` before killing a hung child process.
const CHILD_WAIT_GRACE: Duration = Duration::from_secs(8);

#[derive(Clone, Debug)]
pub struct LightyearSuiteOptions {
    pub sync_mode: SyncMode,
    pub scenario_filter: Option<String>,
    pub tick_rate_hz: u32,
    pub input_delay_ticks: u16,
    pub prediction_window_ticks: u16,
    pub seed: u64,
    pub repeat: usize,
    pub save_artifacts: bool,
    pub artifacts_root: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LightyearTickPlayerSample {
    pub id: String,
    pub slot: usize,
    pub color_index: u8,
    pub position: [f32; 3],
    pub velocity: [f32; 3],
    pub yaw: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LightyearTickSample {
    pub wall_ms: u64,
    pub calculated_tick: u64,
    pub confirmed_tick: Option<u64>,
    pub state_hash: String,
    pub unit_contact_ticks: u64,
    pub unit_contact_events: u64,
    pub ch0_tx_packets: u64,
    pub ch0_rx_packets: u64,
    pub ch1_tx_messages: u64,
    pub ch1_rx_messages: u64,
    pub players: Vec<LightyearTickPlayerSample>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LightyearPeerReport {
    pub name: String,
    pub pid: u32,
    pub script: String,
    pub room: String,
    pub final_state: String,
    pub local_player_id: Option<PlayerId>,
    #[serde(default)]
    pub local_player_id_str: Option<String>,
    pub roster: Vec<PlayerId>,
    #[serde(default)]
    pub roster_str: Vec<String>,
    pub initial_state_hash: Option<String>,
    pub ch1_handshake_complete: bool,
    pub p2p_started: bool,
    pub p2p_start_tick: Option<u32>,
    pub calculated_tick: Option<u64>,
    pub confirmed_tick: Option<u64>,
    pub unit_contact_ticks: u64,
    pub unit_contact_events: u64,
    pub last_contact_tick: Option<u64>,
    pub ch0_tx_packets: u64,
    pub ch0_rx_packets: u64,
    pub ch1_tx_messages: u64,
    pub ch1_rx_messages: u64,
    pub local_displacement_m: f32,
    pub remote_displacement_m: f32,
    pub order_applied_events: usize,
    pub final_state_hash: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LightyearScenarioResult {
    pub id: String,
    pub name: String,
    pub iteration: usize,
    pub passed: bool,
    pub duration_ms: u64,
    pub sync_mode: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub peer_reports: Vec<LightyearPeerReport>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LightyearSuiteReport {
    pub run_id: String,
    pub provider: String,
    pub mode: String,
    pub sync_mode: String,
    pub tick_rate_hz: u32,
    pub input_delay_ticks: u16,
    pub prediction_window_ticks: u16,
    pub seed: u64,
    pub repeat: usize,
    pub passed: usize,
    pub failed: usize,
    pub results: Vec<LightyearScenarioResult>,
}

struct ManagedSignaling {
    url: String,
    child: Child,
}

impl ManagedSignaling {
    fn spawn(signaling_exe: &Path) -> Result<Self, String> {
        let mut child = ProcessCommand::new(signaling_exe)
            .arg("127.0.0.1:0")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!(
                    "failed to spawn sr2-signaling ({}): {e}",
                    signaling_exe.display()
                )
            })?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "failed to capture sr2-signaling stdout".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "failed to capture sr2-signaling stderr".to_string())?;

        thread::Builder::new()
            .name("ly-sig-stderr".to_string())
            .spawn(move || {
                for _ in BufReader::new(stderr).lines().map_while(Result::ok) {}
            })
            .ok();

        let (tx, rx) = mpsc::channel::<String>();
        thread::Builder::new()
            .name("ly-sig-stdout".to_string())
            .spawn(move || {
                let mut sent = false;
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if !sent && let Some(idx) = line.find("ws://") {
                        let tail = &line[idx..];
                        let raw = tail.split_whitespace().next().unwrap_or("");
                        let base = raw
                            .strip_suffix("/<room_id>")
                            .unwrap_or(raw)
                            .trim_end_matches('/');
                        if !base.is_empty() {
                            let _ = tx.send(base.to_string());
                            sent = true;
                        }
                    }
                }
            })
            .ok();

        match rx.recv_timeout(SIGNALING_READY_TIMEOUT) {
            Ok(url) => Ok(Self { url, child }),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                Err("sr2-signaling timed out before reporting listen URL".to_string())
            }
        }
    }
}

impl Drop for ManagedSignaling {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// RAII child-process wrapper that drains stdout/stderr on background threads, enforces
/// bounded waits (anti-hang), and guarantees termination & reaping on `Drop`.
struct ManagedPeerChild {
    name: String,
    child: Option<Child>,
    stdout_lines: Arc<Mutex<Vec<String>>>,
    stderr_lines: Arc<Mutex<Vec<String>>>,
    ready_line: Arc<Mutex<Option<String>>>,
}

impl ManagedPeerChild {
    fn spawn(name: &str, mut cmd: ProcessCommand) -> Result<Self, String> {
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn lightyear-peer {name}: {e}"))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("failed to capture stdout for {name}"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| format!("failed to capture stderr for {name}"))?;

        let stdout_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let stderr_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let ready_line = Arc::new(Mutex::new(None::<String>));

        let out_clone = Arc::clone(&stdout_lines);
        let ready_clone = Arc::clone(&ready_line);
        thread::Builder::new()
            .name(format!("ly-out-{name}"))
            .spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if line.starts_with("LIGHTYEAR_PEER_READY ")
                        && let Ok(mut guard) = ready_clone.lock()
                    {
                        *guard = Some(line.clone());
                    }
                    if let Ok(mut guard) = out_clone.lock() {
                        guard.push(line);
                    }
                }
            })
            .ok();

        let err_clone = Arc::clone(&stderr_lines);
        thread::Builder::new()
            .name(format!("ly-err-{name}"))
            .spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if let Ok(mut guard) = err_clone.lock() {
                        guard.push(line);
                    }
                }
            })
            .ok();

        Ok(Self {
            name: name.to_string(),
            child: Some(child),
            stdout_lines,
            stderr_lines,
            ready_line,
        })
    }

    fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    fn ready_line(&self) -> Option<String> {
        self.ready_line.lock().ok().and_then(|g| g.clone())
    }

    fn wait_with_timeout(&mut self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.child = None;
                    if status.success() {
                        return Ok(());
                    }
                    let stderr = self.stderr_text();
                    return Err(format!(
                        "lightyear-peer '{}' exited with {status}: {stderr}",
                        self.name
                    ));
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        self.child = None;
                        return Err(format!(
                            "lightyear-peer '{}' hung and was killed after {:?}",
                            self.name, timeout
                        ));
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    self.child = None;
                    return Err(format!("failed waiting on '{}': {e}", self.name));
                }
            }
        }
    }

    fn stop_and_reap(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn stderr_text(&self) -> String {
        self.stderr_lines
            .lock()
            .map(|g| g.join("\n"))
            .unwrap_or_default()
    }

    fn write_logs(&self, dir: &Path, prefix: &str) {
        if let Ok(out) = self.stdout_lines.lock()
            && !out.is_empty()
        {
            let _ = fs::write(dir.join(format!("{prefix}.stdout.log")), out.join("\n"));
        }
        if let Ok(err) = self.stderr_lines.lock()
            && !err.is_empty()
        {
            let _ = fs::write(dir.join(format!("{prefix}.stderr.log")), err.join("\n"));
        }
    }
}

impl Drop for ManagedPeerChild {
    fn drop(&mut self) {
        self.stop_and_reap();
    }
}

fn ensure_lightyear_binaries() -> Result<(PathBuf, PathBuf), String> {
    let harness_exe = std::env::current_exe()
        .map_err(|e| format!("failed to locate sr2-p2p-harness executable: {e}"))?;
    let exe_dir = harness_exe
        .parent()
        .ok_or_else(|| "sr2-p2p-harness executable has no parent directory".to_string())?;
    let signaling_exe = exe_dir.join(if cfg!(windows) {
        "sr2-signaling.exe"
    } else {
        "sr2-signaling"
    });
    if !signaling_exe.exists() {
        let is_release = exe_dir
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n == "release");
        let mut cmd = ProcessCommand::new("cargo");
        cmd.args([
            "build",
            "-p",
            "sr2-networking",
            "--no-default-features",
            "--bin",
            "sr2-signaling",
        ]);
        if is_release {
            cmd.arg("--release");
        }
        let out = cmd
            .output()
            .map_err(|e| format!("failed to build sr2-signaling: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "cargo build sr2-signaling failed:\n{}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
    }
    Ok((harness_exe, signaling_exe))
}

fn sync_mode_str(mode: SyncMode) -> &'static str {
    match mode {
        SyncMode::StateSync => "state-sync",
        SyncMode::Lockstep => "lockstep",
        SyncMode::Rollback => "rollback",
    }
}

fn parse_sync_mode(raw: &str) -> Result<SyncMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "state-sync" | "statesync" => Ok(SyncMode::StateSync),
        "lockstep" => Ok(SyncMode::Lockstep),
        "rollback" => Ok(SyncMode::Rollback),
        other => Err(format!(
            "unknown --sync '{other}' (expected: state-sync, lockstep, rollback)"
        )),
    }
}

pub fn print_lightyear_peer_usage() {
    println!("  sr2-p2p-harness lightyear-peer [options]");
    println!("      --name <label> --signaling <ws://...> --room <id>");
    println!("      --sync <rollback|lockstep> --tick-rate <hz> --input-delay <N>");
    println!("      --prediction-window <N> --expected-peers <N> --protocol-version <u32>");
    println!("      --script <idle|collision-a|collision-b|web-linux> --duration-ms <ms>");
    println!("      --output-json <path>");
}

/// Standalone independent OS process running a single `LightyearAvianSession`.
pub fn run_lightyear_peer(args: &[String]) -> ExitCode {
    let mut name = "ly-peer".to_string();
    let mut signaling = DEFAULT_SIGNALING_URL.to_string();
    let mut room = DEFAULT_ROOM_ID.to_string();
    let mut sync_mode = SyncMode::Rollback;
    let mut tick_rate_hz: u32 = 15;
    let mut input_delay_ticks: u16 = 1;
    let mut prediction_window_ticks: u16 = 8;
    let mut expected_peers: usize = 2;
    let mut protocol_version_override: Option<u32> = None;
    let mut script = "idle".to_string();
    let mut duration_ms: u64 = 8_000;
    let mut output_json: Option<PathBuf> = None;
    let mut samples_json: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_lightyear_peer_usage();
                return ExitCode::SUCCESS;
            }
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
                    match parse_sync_mode(v) {
                        Ok(m) => sync_mode = m,
                        Err(e) => {
                            eprintln!("{e}");
                            return ExitCode::FAILURE;
                        }
                    }
                }
            }
            "--tick-rate" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    tick_rate_hz = v.parse().unwrap_or(15);
                }
            }
            "--input-delay" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    input_delay_ticks = v.parse().unwrap_or(1);
                }
            }
            "--prediction-window" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    prediction_window_ticks = v.parse().unwrap_or(8);
                }
            }
            "--expected-peers" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    expected_peers = v.parse().unwrap_or(2);
                }
            }
            "--protocol-version" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    protocol_version_override = v.parse().ok();
                }
            }
            "--script" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    script = v.clone();
                }
            }
            "--duration-ms" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    duration_ms = v.parse().unwrap_or(8_000);
                }
            }
            "--output-json" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    output_json = Some(PathBuf::from(v));
                }
            }
            "--samples-json" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    samples_json = Some(PathBuf::from(v));
                }
            }
            other => {
                eprintln!("Unknown option for lightyear-peer: {other}");
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    let config = LightyearSessionConfig {
        signaling_url: signaling,
        sync_mode,
        tick_rate_hz,
        expected_peers,
        input_delay_ticks,
        prediction_window_ticks,
        protocol_version_override,
        p2p_start_delay_ticks: 10,
        handshake_timeout: Duration::from_secs(12),
        ..Default::default()
    };

    let mut session = LightyearAvianSession::new(config);
    let mut err_text: Option<String> = None;

    if let Err(err) = session.join(&room) {
        err_text = Some(format!("{err:?}"));
    }

    let run_started = Instant::now();
    let overall_deadline = run_started + Duration::from_millis(duration_ms);
    let mut ready_at: Option<Instant> = None;
    let mut last_step_at = Instant::now();
    let mut initial_positions: std::collections::BTreeMap<PlayerId, [f32; 3]> =
        std::collections::BTreeMap::new();
    let mut script_commands_sent = false;
    let mut second_order_sent = false;
    let mut order_applied_events = 0usize;
    let mut tick_samples: Vec<LightyearTickSample> = Vec::new();
    let mut last_recorded_tick: Option<u64> = None;

    while err_text.is_none() && Instant::now() < overall_deadline {
        if let Err(err) = session.poll() {
            err_text = Some(format!("{err:?}"));
            break;
        }

        if session.state() == SessionState::Ready {
            let now = Instant::now();
            if ready_at.is_none() {
                ready_at = Some(now);
                last_step_at = now;
                if let Some(snap) = session.snapshot() {
                    for p in &snap.players {
                        initial_positions.insert(p.id, p.position);
                    }
                }
                println!(
                    "LIGHTYEAR_PEER_READY name={name} pid={} local_id={:?} roster={:?} start_tick={:?}",
                    std::process::id(),
                    session.local_player_id(),
                    session.diagnostics().roster,
                    session.diagnostics().p2p_start_tick
                );
                let _ = std::io::stdout().flush();
            }

            if !script_commands_sent {
                script_commands_sent = true;
                let local_id = session.local_player_id();
                let remote_pos = session.snapshot().and_then(|s| {
                    s.players
                        .iter()
                        .find(|p| Some(p.id) != local_id)
                        .map(|p| [p.position[0], p.position[2]])
                });

                match script.as_str() {
                    "collision-a" | "visibility-linux" => {
                        if let Some(target) = remote_pos {
                            let _ = session.submit(SessionCommand::MoveOrder { id: 101, target });
                        }
                    }
                    "collision-b" => {
                        if let Some(target) = remote_pos {
                            let _ = session.submit(SessionCommand::MoveOrder { id: 201, target });
                        }
                    }
                    "web-linux" => {
                        let _ = session.submit(SessionCommand::Input(MoveInput {
                            forward: 1,
                            strafe: 1,
                            turn: 0,
                            world_relative: true,
                        }));
                    }
                    _ => {}
                }
            }

            if script == "visibility-linux"
                && !second_order_sent
                && let Some(r_at) = ready_at
                && now.saturating_duration_since(r_at) >= Duration::from_millis(6_500)
            {
                second_order_sent = true;
                let _ = session.submit(SessionCommand::MoveOrder {
                    id: 102,
                    target: [0.0, 0.0],
                });
            }

            let elapsed = now.saturating_duration_since(last_step_at);
            last_step_at = now;
            if let Err(err) = session.advance(elapsed) {
                err_text = Some(format!("{err:?}"));
                break;
            }
            order_applied_events += session.drain_events().len();

            if samples_json.is_some()
                && let (Some(prog), Some(snap)) = (session.progress(), session.snapshot())
                && last_recorded_tick != Some(prog.calculated)
            {
                last_recorded_tick = Some(prog.calculated);
                let diag_now = session.diagnostics();
                let players = snap
                    .players
                    .iter()
                    .enumerate()
                    .map(|(slot, p)| LightyearTickPlayerSample {
                        id: p.id.to_string(),
                        slot,
                        color_index: p.color_index,
                        position: p.position,
                        velocity: p.velocity,
                        yaw: p.yaw,
                    })
                    .collect();
                tick_samples.push(LightyearTickSample {
                    wall_ms: run_started.elapsed().as_millis() as u64,
                    calculated_tick: prog.calculated,
                    confirmed_tick: prog.confirmed,
                    state_hash: diag_now.state_hash.unwrap_or_default(),
                    unit_contact_ticks: diag_now.collision_stats.unit_contact_ticks,
                    unit_contact_events: diag_now.collision_stats.unit_contact_events,
                    ch0_tx_packets: diag_now.traffic.ch0_tx_packets,
                    ch0_rx_packets: diag_now.traffic.ch0_rx_packets,
                    ch1_tx_messages: diag_now.traffic.ch1_tx_messages,
                    ch1_rx_messages: diag_now.traffic.ch1_rx_messages,
                    players,
                });
            }
        }

        thread::sleep(POLL_SLEEP);
    }

    // If the session rejected or failed, keep the Matchbox background thread alive briefly
    // so queued ch1 Hello/Reject SCTP frames flush to the remote peer before OS process exit.
    if session.state() == SessionState::Failed {
        let flush_deadline = Instant::now() + FAILED_TRANSPORT_FLUSH_WINDOW;
        while Instant::now() < flush_deadline {
            session.flush_transport();
            thread::sleep(POLL_SLEEP);
        }
    }

    let diag = session.diagnostics();
    let local_id = session.local_player_id().or(diag.local_player_id);
    let mut local_disp = 0.0f32;
    let mut remote_disp = 0.0f32;
    if let Some(snap) = session.snapshot() {
        for p in &snap.players {
            if let Some(init) = initial_positions.get(&p.id) {
                let d = ((p.position[0] - init[0]).powi(2) + (p.position[2] - init[2]).powi(2))
                    .sqrt();
                if Some(p.id) == local_id {
                    local_disp = d;
                } else {
                    remote_disp = remote_disp.max(d);
                }
            }
        }
    }

    let prog = session.progress();
    let roster_str: Vec<String> = diag.roster.iter().map(|id| id.to_string()).collect();
    let report = LightyearPeerReport {
        name: name.clone(),
        pid: std::process::id(),
        script,
        room,
        final_state: format!("{:?}", session.state()),
        local_player_id: local_id,
        local_player_id_str: local_id.map(|id| id.to_string()),
        roster: diag.roster,
        roster_str,
        initial_state_hash: diag.initial_state_hash,
        ch1_handshake_complete: diag.ch1_handshake_complete,
        p2p_started: diag.p2p_started,
        p2p_start_tick: diag.p2p_start_tick,
        calculated_tick: prog.map(|p| p.calculated),
        confirmed_tick: prog.and_then(|p| p.confirmed),
        unit_contact_ticks: diag.collision_stats.unit_contact_ticks,
        unit_contact_events: diag.collision_stats.unit_contact_events,
        last_contact_tick: diag.collision_stats.last_contact_tick,
        ch0_tx_packets: diag.traffic.ch0_tx_packets,
        ch0_rx_packets: diag.traffic.ch0_rx_packets,
        ch1_tx_messages: diag.traffic.ch1_tx_messages,
        ch1_rx_messages: diag.traffic.ch1_rx_messages,
        local_displacement_m: local_disp,
        remote_displacement_m: remote_disp,
        order_applied_events,
        final_state_hash: diag.state_hash,
        error: err_text.or(diag.last_error),
    };

    let json = serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string());
    if let Some(path) = output_json {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&path, &json);
    }
    if let Some(path) = samples_json {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let samples_text =
            serde_json::to_string_pretty(&tick_samples).unwrap_or_else(|_| "[]".to_string());
        let _ = fs::write(&path, &samples_text);
    }
    println!(
        "LIGHTYEAR_PEER_REPORT_JSON:{}",
        serde_json::to_string(&report).unwrap_or_default()
    );
    let _ = std::io::stdout().flush();
    ExitCode::SUCCESS
}

#[allow(clippy::too_many_arguments)]
fn spawn_peer_process(
    harness_exe: &Path,
    name: &str,
    signaling_url: &str,
    room: &str,
    opts: &LightyearSuiteOptions,
    script: &str,
    duration_ms: u64,
    tick_rate_override: Option<u32>,
    protocol_version_override: Option<u32>,
    output_json: &Path,
) -> Result<ManagedPeerChild, String> {
    let mut cmd = ProcessCommand::new(harness_exe);
    cmd.args([
        "lightyear-peer",
        "--name",
        name,
        "--signaling",
        signaling_url,
        "--room",
        room,
        "--sync",
        sync_mode_str(opts.sync_mode),
        "--tick-rate",
        &tick_rate_override.unwrap_or(opts.tick_rate_hz).to_string(),
        "--input-delay",
        &opts.input_delay_ticks.to_string(),
        "--prediction-window",
        &opts.prediction_window_ticks.to_string(),
        "--expected-peers",
        "2",
        "--script",
        script,
        "--duration-ms",
        &duration_ms.to_string(),
        "--output-json",
        &output_json.to_string_lossy(),
    ]);
    if let Some(pv) = protocol_version_override {
        cmd.args(["--protocol-version", &pv.to_string()]);
    }
    ManagedPeerChild::spawn(name, cmd)
}

fn read_peer_report(report_path: &Path) -> Result<LightyearPeerReport, String> {
    let raw = fs::read_to_string(report_path)
        .map_err(|e| format!("failed reading peer report {}: {e}", report_path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("invalid peer report JSON: {e}"))
}

fn run_seam_01_collision(
    harness_exe: &Path,
    signaling_url: &str,
    opts: &LightyearSuiteOptions,
    iteration: usize,
    iter_dir: &Path,
) -> LightyearScenarioResult {
    let started = Instant::now();
    let room = format!("ly-seam-01-{}-{iteration}", opts.seed);
    let rep_a_path = iter_dir.join("seam01_peer_a.json");
    let rep_b_path = iter_dir.join("seam01_peer_b.json");
    let duration_ms = 5_500u64;
    let wait_budget = Duration::from_millis(duration_ms) + CHILD_WAIT_GRACE;

    let mut peer_reports = Vec::new();
    let mut child_a = match spawn_peer_process(
        harness_exe,
        "peer-a",
        signaling_url,
        &room,
        opts,
        "collision-a",
        duration_ms,
        None,
        None,
        &rep_a_path,
    ) {
        Ok(c) => c,
        Err(detail) => {
            return LightyearScenarioResult {
                id: "SEAM-01".to_string(),
                name: "lightyear-seam-collision".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: sync_mode_str(opts.sync_mode).to_string(),
                detail,
                peer_reports,
            };
        }
    };

    let mut child_b = match spawn_peer_process(
        harness_exe,
        "peer-b",
        signaling_url,
        &room,
        opts,
        "collision-b",
        duration_ms,
        None,
        None,
        &rep_b_path,
    ) {
        Ok(c) => c,
        Err(detail) => {
            child_a.stop_and_reap();
            return LightyearScenarioResult {
                id: "SEAM-01".to_string(),
                name: "lightyear-seam-collision".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: sync_mode_str(opts.sync_mode).to_string(),
                detail,
                peer_reports,
            };
        }
    };

    let wait_a = child_a.wait_with_timeout(wait_budget);
    let wait_b = child_b.wait_with_timeout(wait_budget);
    if opts.save_artifacts {
        child_a.write_logs(iter_dir, "seam01_peer_a");
        child_b.write_logs(iter_dir, "seam01_peer_b");
    }

    let check = (|| -> Result<String, String> {
        wait_a?;
        wait_b?;
        let a = read_peer_report(&rep_a_path)?;
        let b = read_peer_report(&rep_b_path)?;

        let mut failures = Vec::new();
        if a.pid == b.pid {
            failures.push("peers did not run in separate OS processes".to_string());
        }
        if !a.ch1_handshake_complete || !b.ch1_handshake_complete {
            failures.push("ch1 handshake incomplete".to_string());
        }
        if !a.p2p_started || !b.p2p_started {
            failures.push("P2PStarted did not complete on both peers".to_string());
        }
        if a.p2p_start_tick.is_none() || a.p2p_start_tick != b.p2p_start_tick {
            failures.push(format!(
                "shared start_tick mismatch: a={:?} b={:?}",
                a.p2p_start_tick, b.p2p_start_tick
            ));
        }
        if a.roster != b.roster || a.roster.len() != 2 {
            failures.push(format!("roster mismatch: a={:?} b={:?}", a.roster, b.roster));
        }
        if a.initial_state_hash != b.initial_state_hash || a.initial_state_hash.is_none() {
            failures.push(format!(
                "initial_state_hash mismatch: a={:?} b={:?}",
                a.initial_state_hash, b.initial_state_hash
            ));
        }
        if a.local_displacement_m < 1.0 || b.local_displacement_m < 1.0 {
            failures.push(format!(
                "insufficient local movement: a_local={:.2}m b_local={:.2}m",
                a.local_displacement_m, b.local_displacement_m
            ));
        }
        if a.remote_displacement_m < 1.0 || b.remote_displacement_m < 1.0 {
            failures.push(format!(
                "insufficient bidirectional remote movement: a_remote={:.2}m b_remote={:.2}m",
                a.remote_displacement_m, b.remote_displacement_m
            ));
        }
        if a.unit_contact_ticks == 0 || b.unit_contact_ticks == 0 {
            failures.push(format!(
                "expected Avian 3D cube-vs-cube collision on both peers: a_contacts={} b_contacts={}",
                a.unit_contact_ticks, b.unit_contact_ticks
            ));
        }
        if a.ch0_rx_packets == 0
            || b.ch0_rx_packets == 0
            || a.ch1_rx_messages == 0
            || b.ch1_rx_messages == 0
        {
            failures.push("missing ch0 or ch1 WebRTC traffic".to_string());
        }
        if a.confirmed_tick.is_none() || b.confirmed_tick.is_none() {
            failures.push(format!(
                "expected non-faked remote confirmation on both peers: a={:?} b={:?}",
                a.confirmed_tick, b.confirmed_tick
            ));
        }

        let summary = format!(
            "pids=({},{}) roster={:?} start_tick=({:?},{:?}) local_disp=({:.2}m,{:.2}m) remote_disp=({:.2}m,{:.2}m) contacts=({},{}) confirmed=({:?},{:?}) ch0_rx=({},{}) ch1_rx=({},{})",
            a.pid,
            b.pid,
            a.roster,
            a.p2p_start_tick,
            b.p2p_start_tick,
            a.local_displacement_m,
            b.local_displacement_m,
            a.remote_displacement_m,
            b.remote_displacement_m,
            a.unit_contact_ticks,
            b.unit_contact_ticks,
            a.confirmed_tick,
            b.confirmed_tick,
            a.ch0_rx_packets,
            b.ch0_rx_packets,
            a.ch1_rx_messages,
            b.ch1_rx_messages
        );

        peer_reports.push(a);
        peer_reports.push(b);

        if failures.is_empty() {
            Ok(summary)
        } else {
            Err(format!("{} | {}", failures.join("; "), summary))
        }
    })();

    let (passed, detail) = match check {
        Ok(s) => (true, s),
        Err(e) => (false, e),
    };

    LightyearScenarioResult {
        id: "SEAM-01".to_string(),
        name: "lightyear-seam-collision".to_string(),
        iteration,
        passed,
        duration_ms: started.elapsed().as_millis() as u64,
        sync_mode: sync_mode_str(opts.sync_mode).to_string(),
        detail,
        peer_reports,
    }
}

fn run_seam_02_incompatible(
    harness_exe: &Path,
    signaling_url: &str,
    opts: &LightyearSuiteOptions,
    iteration: usize,
    iter_dir: &Path,
) -> LightyearScenarioResult {
    let started = Instant::now();
    let room = format!("ly-seam-02-{}-{iteration}", opts.seed);
    let rep_a_path = iter_dir.join("seam02_peer_a.json");
    let rep_b_path = iter_dir.join("seam02_peer_b.json");
    let duration_ms = 5_000u64;
    let wait_budget = Duration::from_millis(duration_ms) + CHILD_WAIT_GRACE;

    let mut peer_reports = Vec::new();
    let mut child_a = match spawn_peer_process(
        harness_exe,
        "peer-a",
        signaling_url,
        &room,
        opts,
        "idle",
        duration_ms,
        Some(opts.tick_rate_hz),
        None,
        &rep_a_path,
    ) {
        Ok(c) => c,
        Err(detail) => {
            return LightyearScenarioResult {
                id: "SEAM-02".to_string(),
                name: "lightyear-incompatible-config".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: sync_mode_str(opts.sync_mode).to_string(),
                detail,
                peer_reports,
            };
        }
    };

    let mismatched_hz = if opts.tick_rate_hz == 15 { 30 } else { 15 };
    let mut child_b = match spawn_peer_process(
        harness_exe,
        "peer-b",
        signaling_url,
        &room,
        opts,
        "idle",
        duration_ms,
        Some(mismatched_hz),
        None,
        &rep_b_path,
    ) {
        Ok(c) => c,
        Err(detail) => {
            child_a.stop_and_reap();
            return LightyearScenarioResult {
                id: "SEAM-02".to_string(),
                name: "lightyear-incompatible-config".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: sync_mode_str(opts.sync_mode).to_string(),
                detail,
                peer_reports,
            };
        }
    };

    let wait_a = child_a.wait_with_timeout(wait_budget);
    let wait_b = child_b.wait_with_timeout(wait_budget);
    if opts.save_artifacts {
        child_a.write_logs(iter_dir, "seam02_peer_a");
        child_b.write_logs(iter_dir, "seam02_peer_b");
    }

    let check = (|| -> Result<String, String> {
        wait_a?;
        wait_b?;
        let a = read_peer_report(&rep_a_path)?;
        let b = read_peer_report(&rep_b_path)?;

        let mut failures = Vec::new();
        if a.pid == b.pid {
            failures.push("peers did not run in separate OS processes".to_string());
        }
        if a.final_state != "Failed" || b.final_state != "Failed" {
            failures.push(format!(
                "expected both peers Failed, got a={} b={}",
                a.final_state, b.final_state
            ));
        }
        if a.p2p_started || b.p2p_started {
            failures.push("P2PStarted must NOT fire on incompatible config".to_string());
        }
        if a.calculated_tick.is_some() || b.calculated_tick.is_some() {
            failures.push("gameplay ticks must NOT advance on incompatible config".to_string());
        }
        if !a.error.as_deref().unwrap_or("").contains("Rejected")
            || !b.error.as_deref().unwrap_or("").contains("Rejected")
        {
            failures.push(format!(
                "expected SessionError::Rejected on both peers, got a={:?} b={:?}",
                a.error, b.error
            ));
        }
        if a.ch1_rx_messages == 0 || b.ch1_rx_messages == 0 {
            failures.push(format!(
                "expected explicit ch1 rejection/handshake traffic on both peers, got ch1_rx=({},{})",
                a.ch1_rx_messages, b.ch1_rx_messages
            ));
        }

        let detail = format!(
            "pids=({},{}) ch1_rx=({},{}) a_state={} a_err={:?} | b_state={} b_err={:?}",
            a.pid,
            b.pid,
            a.ch1_rx_messages,
            b.ch1_rx_messages,
            a.final_state,
            a.error,
            b.final_state,
            b.error
        );
        peer_reports.push(a);
        peer_reports.push(b);

        if failures.is_empty() {
            Ok(detail)
        } else {
            Err(format!("{} | {}", failures.join("; "), detail))
        }
    })();

    let (passed, detail) = match check {
        Ok(s) => (true, s),
        Err(e) => (false, e),
    };

    LightyearScenarioResult {
        id: "SEAM-02".to_string(),
        name: "lightyear-incompatible-config".to_string(),
        iteration,
        passed,
        duration_ms: started.elapsed().as_millis() as u64,
        sync_mode: sync_mode_str(opts.sync_mode).to_string(),
        detail,
        peer_reports,
    }
}

/// Real-time bounded iterator for `sr2_session_contract::Case`.
/// Sleeps briefly between steps so the companion OS process and WebRTC sockets progress.
struct LiveWallSteps {
    step_dt: Duration,
    sleep_dt: Duration,
    deadline: Instant,
    steps_taken: usize,
}

impl Iterator for LiveWallSteps {
    type Item = Duration;

    fn next(&mut self) -> Option<Self::Item> {
        if Instant::now() >= self.deadline {
            return None;
        }
        thread::sleep(self.sleep_dt);
        self.steps_taken += 1;
        Some(self.step_dt)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_contract_case(
    id: &str,
    name: &str,
    harness_exe: &Path,
    signaling_url: &str,
    opts: &LightyearSuiteOptions,
    iteration: usize,
    iter_dir: &Path,
    case_fn: fn(Case<'_>),
) -> LightyearScenarioResult {
    let started = Instant::now();
    let room = format!("ly-{}-{}-{iteration}", id.to_ascii_lowercase(), opts.seed);
    let companion_report = iter_dir.join(format!("{}_companion.json", id.to_ascii_lowercase()));

    let mut companion = match spawn_peer_process(
        harness_exe,
        "companion",
        signaling_url,
        &room,
        opts,
        "idle",
        10_000,
        None,
        None,
        &companion_report,
    ) {
        Ok(c) => c,
        Err(err) => {
            return LightyearScenarioResult {
                id: id.to_string(),
                name: name.to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: sync_mode_str(opts.sync_mode).to_string(),
                detail: err,
                peer_reports: Vec::new(),
            };
        }
    };
    let companion_pid = companion.pid();

    let cfg = LightyearSessionConfig {
        signaling_url: signaling_url.to_string(),
        sync_mode: opts.sync_mode,
        tick_rate_hz: opts.tick_rate_hz,
        expected_peers: 2,
        input_delay_ticks: opts.input_delay_ticks,
        prediction_window_ticks: opts.prediction_window_ticks,
        p2p_start_delay_ticks: 10,
        handshake_timeout: Duration::from_secs(10),
        ..Default::default()
    };

    let tick_dt = Duration::from_secs_f64(1.0 / f64::from(opts.tick_rate_hz));
    let mut subject = LightyearAvianSession::new(cfg);
    let mut steps = LiveWallSteps {
        step_dt: tick_dt,
        sleep_dt: Duration::from_millis(18),
        deadline: Instant::now() + Duration::from_secs(12),
        steps_taken: 0,
    };

    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        case_fn(Case {
            session: &mut subject,
            room: &room,
            steps: &mut steps,
        });
    }));

    let diag = subject.diagnostics();
    let prog = subject.progress();
    let steps_taken = steps.steps_taken;
    subject.leave();

    // Give companion a tiny moment to flush LIGHTYEAR_PEER_READY if it just finished P2PStarted.
    let ready_wait = Instant::now() + Duration::from_millis(150);
    while companion.ready_line().is_none() && Instant::now() < ready_wait {
        thread::sleep(Duration::from_millis(15));
    }
    let companion_ready = companion.ready_line();
    companion.stop_and_reap();
    if opts.save_artifacts {
        companion.write_logs(iter_dir, &format!("{}_companion", id.to_ascii_lowercase()));
    }

    match outcome {
        Ok(()) => {
            if companion_ready.is_none() {
                return LightyearScenarioResult {
                    id: id.to_string(),
                    name: name.to_string(),
                    iteration,
                    passed: false,
                    duration_ms: started.elapsed().as_millis() as u64,
                    sync_mode: sync_mode_str(opts.sync_mode).to_string(),
                    detail: format!(
                        "Case returned Ok but companion process (pid={companion_pid:?}) never reported LIGHTYEAR_PEER_READY"
                    ),
                    peer_reports: Vec::new(),
                };
            }
            LightyearScenarioResult {
                id: id.to_string(),
                name: name.to_string(),
                iteration,
                passed: true,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: sync_mode_str(opts.sync_mode).to_string(),
                detail: format!(
                    "Case passed on live 2-process Lightyear+Avian pair (subject_pid={}, companion_pid={:?}, steps={}, post_case_state={:?}, post_case_progress={:?}, companion_ready={})",
                    std::process::id(),
                    companion_pid,
                    steps_taken,
                    diag.state,
                    prog,
                    companion_ready.as_deref().unwrap_or("")
                ),
                peer_reports: Vec::new(),
            }
        }
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "contract assertion panicked".to_string()
            };
            LightyearScenarioResult {
                id: id.to_string(),
                name: name.to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: sync_mode_str(opts.sync_mode).to_string(),
                detail: format!("CONTRACT ASSERTION FAILED: {msg}"),
                peer_reports: Vec::new(),
            }
        }
    }
}

pub fn run_lightyear_suite(opts: LightyearSuiteOptions) -> ExitCode {
    if opts.sync_mode == SyncMode::StateSync {
        eprintln!(
            "Unsupported combination: --provider lightyear does not support --sync state-sync (use rollback or lockstep)"
        );
        return ExitCode::FAILURE;
    }

    let (harness_exe, signaling_exe) = match ensure_lightyear_binaries() {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    let signaling = match ManagedSignaling::spawn(&signaling_exe) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let run_id = format!(
        "lightyear-{}-{}-{}-{:x}",
        sync_mode_str(opts.sync_mode),
        ts,
        std::process::id(),
        opts.seed
    );
    let work_dir = opts.artifacts_root.join(&run_id);
    if let Err(e) = fs::create_dir_all(&work_dir) {
        eprintln!("Failed to create work dir {}: {e}", work_dir.display());
        return ExitCode::FAILURE;
    }

    println!(
        "=== sr2-p2p-harness [provider=lightyear mode=process sync={} hz={} delay={} window={} repeat={}] ===",
        sync_mode_str(opts.sync_mode),
        opts.tick_rate_hz,
        opts.input_delay_ticks,
        opts.prediction_window_ticks,
        opts.repeat
    );
    println!("Signaling: {}", signaling.url);

    let all: Vec<(&str, &str)> = vec![
        ("SEAM-01", "lightyear-seam-collision"),
        ("SEAM-02", "lightyear-incompatible-config"),
        ("SESSION-01", "session-01-lifecycle"),
        ("SESSION-02", "session-02-move-order"),
    ];

    let filter = opts
        .scenario_filter
        .as_deref()
        .map(|s| s.to_ascii_lowercase());
    let selected: Vec<(&str, &str)> = all
        .into_iter()
        .filter(|(id, name)| {
            filter.as_ref().is_none_or(|f| {
                id.to_ascii_lowercase().contains(f) || name.to_ascii_lowercase().contains(f)
            })
        })
        .collect();

    if selected.is_empty() {
        eprintln!(
            "No Lightyear scenarios matched filter {:?}",
            opts.scenario_filter
        );
        return ExitCode::FAILURE;
    }

    let mut results = Vec::new();
    for iteration in 1..=opts.repeat {
        let iter_dir = if opts.repeat > 1 {
            let dir = work_dir.join(format!("iter-{iteration:02}"));
            let _ = fs::create_dir_all(&dir);
            dir
        } else {
            work_dir.clone()
        };

        for &(id, name) in &selected {
            let res = match id {
                "SEAM-01" => run_seam_01_collision(
                    &harness_exe,
                    &signaling.url,
                    &opts,
                    iteration,
                    &iter_dir,
                ),
                "SEAM-02" => run_seam_02_incompatible(
                    &harness_exe,
                    &signaling.url,
                    &opts,
                    iteration,
                    &iter_dir,
                ),
                "SESSION-01" => run_contract_case(
                    id,
                    name,
                    &harness_exe,
                    &signaling.url,
                    &opts,
                    iteration,
                    &iter_dir,
                    |c| c.lifecycle(),
                ),
                "SESSION-02" => run_contract_case(
                    id,
                    name,
                    &harness_exe,
                    &signaling.url,
                    &opts,
                    iteration,
                    &iter_dir,
                    |c| c.move_order(),
                ),
                _ => unreachable!(),
            };
            let iter_prefix = if opts.repeat > 1 {
                format!(" [{iteration}/{}]", opts.repeat)
            } else {
                String::new()
            };
            println!(
                "  [{:<4}]{iter_prefix} {:<10} {:<30} ({:>4} ms) — {}",
                if res.passed { "PASS" } else { "FAIL" },
                res.id,
                res.name,
                res.duration_ms,
                res.detail
            );
            results.push(res);
        }
    }

    let passed = results.iter().filter(|r| r.passed).count();
    let failed = results.len() - passed;

    let report = LightyearSuiteReport {
        run_id: run_id.clone(),
        provider: "lightyear".to_string(),
        mode: "process".to_string(),
        sync_mode: sync_mode_str(opts.sync_mode).to_string(),
        tick_rate_hz: opts.tick_rate_hz,
        input_delay_ticks: opts.input_delay_ticks,
        prediction_window_ticks: opts.prediction_window_ticks,
        seed: opts.seed,
        repeat: opts.repeat,
        passed,
        failed,
        results,
    };

    if opts.save_artifacts {
        let report_path = work_dir.join("report.json");
        if let Ok(json) = serde_json::to_string_pretty(&report) {
            let _ = fs::write(&report_path, json);
            println!("Artifacts saved to: {}", report_path.display());
        }
    }

    println!("Summary: {passed} passed, {failed} failed");
    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
