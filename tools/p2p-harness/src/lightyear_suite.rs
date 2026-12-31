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

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as ProcessCommand, ExitCode, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sr2_networking::{
    AppliedOrderSummary, FaultDeliveryEvent, GameEffectKind, GameEffectRecord, LedgerStats,
    LightyearAvianSession, LightyearSessionConfig, LockstepPauseRecord, LockstepTickRecord,
    RollbackCorrectionRecord, TransportFaultConfig, TransportFaultRule,
};
use sr2_protocol::session::{Command as SessionCommand, GameSession, SessionState, SyncMode};
use sr2_protocol::{
    DEFAULT_ROOM_ID, DEFAULT_SIGNALING_URL, MoveInput, OneShotOrderKind, PlayerId, TickOrder,
    UnitId,
};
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
pub struct InitialPoseRecord {
    pub id: PlayerId,
    pub slot: usize,
    pub color_index: u8,
    pub position: [f32; 3],
    pub yaw: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubmittedCommandRecord {
    pub wall_ms: u64,
    pub submitted_at_calc_tick: u64,
    pub expected_apply_tick: u64,
    pub player_id: PlayerId,
    pub order_id: u64,
    pub kind: OneShotOrderKind,
    pub units: Vec<UnitId>,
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
    #[serde(default)]
    pub room_seed: Option<u64>,
    #[serde(default)]
    pub initial_poses: Vec<InitialPoseRecord>,
    pub initial_state_hash: Option<String>,
    pub ch1_handshake_complete: bool,
    pub p2p_started: bool,
    pub p2p_start_tick: Option<u32>,
    #[serde(default)]
    pub substep_count: u32,
    #[serde(default)]
    pub sim_unit_steps: u64,
    #[serde(default)]
    pub sim_physics_steps: u64,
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
    #[serde(default)]
    pub lockstep_pause_count: u64,
    #[serde(default)]
    pub lockstep_total_pause_ms: u64,
    #[serde(default)]
    pub lockstep_polls_while_paused: u64,
    #[serde(default)]
    pub lockstep_tick_count: usize,
    #[serde(default)]
    pub lockstep_tick_records_dropped: u64,
    #[serde(default)]
    pub lockstep_pauses_dropped: u64,
    #[serde(default)]
    pub delivery_log_dropped: u64,
    #[serde(default)]
    pub rollback_count: u64,
    #[serde(default)]
    pub total_replayed_ticks: u64,
    #[serde(default)]
    pub max_rollback_depth: u64,
    #[serde(default)]
    pub total_rollback_duration_us: u64,
    #[serde(default)]
    pub max_rollback_duration_us: u64,
    #[serde(default)]
    pub confirm_latency_samples: u64,
    #[serde(default)]
    pub max_confirm_latency_ms: u64,
    #[serde(default)]
    pub sum_confirm_latency_ms: u64,
    #[serde(default)]
    pub cancelled_speculative_event_count: u64,
    #[serde(default)]
    pub confirmed_effect_count: u64,
    #[serde(default)]
    pub rollback_corrections_dropped: u64,
    #[serde(default)]
    pub confirmed_effects_dropped: u64,
    #[serde(default)]
    pub prediction_window_pause_count: u64,
    #[serde(default)]
    pub history_overflow_count: u64,
    #[serde(default)]
    pub ledger_stats: LedgerStats,
    pub final_state_hash: Option<String>,
    #[serde(default)]
    pub extended_final_state_hash: Option<String>,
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
    child: Option<Child>,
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
            Ok(url) => Ok(Self {
                url,
                child: Some(child),
            }),
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                Err("sr2-signaling timed out before reporting listen URL".to_string())
            }
        }
    }

    fn into_parts(mut self) -> (String, Child) {
        let url = std::mem::take(&mut self.url);
        let child = self.child.take().expect("signaling child present");
        (url, child)
    }
}

impl Drop for ManagedSignaling {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub(crate) fn spawn_signaling_child() -> Result<(String, Child), String> {
    let (_harness_exe, signaling_exe) = ensure_lightyear_binaries()?;
    let managed = ManagedSignaling::spawn(&signaling_exe)?;
    Ok(managed.into_parts())
}

/// RAII child-process wrapper that drains stdout/stderr on background threads, enforces
/// bounded waits (anti-hang), and guarantees termination & reaping on `Drop`.
struct ManagedPeerChild {
    name: String,
    child: Option<Child>,
    stdout_lines: Arc<Mutex<Vec<String>>>,
    stderr_lines: Arc<Mutex<Vec<String>>>,
    handshake_line: Arc<Mutex<Option<String>>>,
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
        let handshake_line = Arc::new(Mutex::new(None::<String>));
        let ready_line = Arc::new(Mutex::new(None::<String>));

        let out_clone = Arc::clone(&stdout_lines);
        let hs_clone = Arc::clone(&handshake_line);
        let ready_clone = Arc::clone(&ready_line);
        thread::Builder::new()
            .name(format!("ly-out-{name}"))
            .spawn(move || {
                for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                    if line.starts_with("LIGHTYEAR_PEER_HANDSHAKE ")
                        && let Ok(mut guard) = hs_clone.lock()
                    {
                        *guard = Some(line.clone());
                    }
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
            handshake_line,
            ready_line,
        })
    }

    fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    fn handshake_line(&self) -> Option<String> {
        self.handshake_line.lock().ok().and_then(|g| g.clone())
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
    println!("      --seed <u64> --player-id <u64> --end-tick <u64> --rollback-tick <u64> --fault-json <path>");
    println!("      --script <idle|collision-a|collision-b|web-linux|state05-a|state05-b|loss-a|loss-b|web-linux-lockstep-a|rollback01-a|rollback01-b>");
    println!("      --duration-ms <ms> --output-json <path> --samples-json <path>");
    println!("      --ticks-jsonl <path> --pauses-json <path> --delivery-json <path> --commands-json <path>");
    println!("      --corrections-json <path> --effects-json <path>");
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
    let mut room_seed_override: Option<u64> = None;
    let mut player_id_override: Option<PlayerId> = None;
    let mut end_tick: Option<u64> = None;
    let mut rollback_tick: u64 = 63;
    let mut fault_json_path: Option<PathBuf> = None;
    let mut script = "idle".to_string();
    let mut duration_ms: u64 = 8_000;
    let mut output_json: Option<PathBuf> = None;
    let mut samples_json: Option<PathBuf> = None;
    let mut ticks_jsonl: Option<PathBuf> = None;
    let mut pauses_json: Option<PathBuf> = None;
    let mut delivery_json: Option<PathBuf> = None;
    let mut commands_json: Option<PathBuf> = None;
    let mut corrections_json: Option<PathBuf> = None;
    let mut effects_json: Option<PathBuf> = None;
    let mut state13_corrupt_tick: Option<u64> = None;
    let mut state13_corrupt_delta_x: f32 = 1.5;
    let mut state13_corrupt_fired = false;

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
            "--seed" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    room_seed_override = v.parse().ok();
                }
            }
            "--player-id" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    player_id_override = v.parse().ok();
                }
            }
            "--end-tick" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    end_tick = v.parse().ok();
                }
            }
            "--rollback-tick" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    rollback_tick = v.parse().unwrap_or(63);
                }
            }
            "--fault-json" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    fault_json_path = Some(PathBuf::from(v));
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
            "--ticks-jsonl" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    ticks_jsonl = Some(PathBuf::from(v));
                }
            }
            "--pauses-json" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    pauses_json = Some(PathBuf::from(v));
                }
            }
            "--delivery-json" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    delivery_json = Some(PathBuf::from(v));
                }
            }
            "--commands-json" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    commands_json = Some(PathBuf::from(v));
                }
            }
            "--corrections-json" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    corrections_json = Some(PathBuf::from(v));
                }
            }
            "--effects-json" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    effects_json = Some(PathBuf::from(v));
                }
            }
            "--state13-corrupt-tick" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    state13_corrupt_tick = v.parse().ok();
                }
            }
            "--state13-corrupt-delta-x" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    state13_corrupt_delta_x = v.parse().unwrap_or(1.5);
                }
            }
            other => {
                eprintln!("Unknown option for lightyear-peer: {other}");
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    let test_fault_injector = match fault_json_path {
        Some(path) => match fs::read_to_string(&path)
            .map_err(|e| format!("failed reading --fault-json {}: {e}", path.display()))
            .and_then(|raw| {
                serde_json::from_str::<TransportFaultConfig>(&raw)
                    .map_err(|e| format!("invalid --fault-json {}: {e}", path.display()))
            }) {
            Ok(cfg) => Some(cfg),
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    let config = LightyearSessionConfig {
        signaling_url: signaling,
        sync_mode,
        tick_rate_hz,
        expected_peers,
        input_delay_ticks,
        prediction_window_ticks,
        protocol_version_override,
        room_seed_override,
        player_id_override,
        test_fault_injector,
        p2p_start_delay_ticks: 10,
        handshake_timeout: Duration::from_secs(12),
        ..Default::default()
    };
    let effective_seed = config.effective_room_seed(&room);
    let fixed_dt = Duration::from_secs_f64(1.0 / f64::from(tick_rate_hz.max(1)));

    let mut session = LightyearAvianSession::new(config);
    let mut err_text: Option<String> = None;

    if let Err(err) = session.join(&room) {
        err_text = Some(format!("{err:?}"));
    }

    let run_started = Instant::now();
    let overall_deadline = run_started + Duration::from_millis(duration_ms);
    let mut handshake_announced = false;
    let mut ready_at: Option<Instant> = None;
    let mut end_tick_reached_at: Option<Instant> = None;
    let mut last_step_at = Instant::now();
    let mut script_step_budget = Duration::ZERO;
    let mut initial_positions: BTreeMap<PlayerId, [f32; 3]> = BTreeMap::new();
    let mut initial_pose_records: Vec<InitialPoseRecord> = Vec::new();
    let mut script_commands_sent = false;
    let mut second_order_sent = false;
    let mut third_order_sent = false;
    let mut fourth_order_sent = false;
    let mut fifth_order_sent = false;
    let mut order_applied_events = 0usize;
    let mut order_applied_log: Vec<sr2_protocol::session::GameEvent> = Vec::new();
    let mut tick_samples: Vec<LightyearTickSample> = Vec::new();
    let mut submitted_commands: Vec<SubmittedCommandRecord> = Vec::new();
    let mut streamed_pauses: Vec<LockstepPauseRecord> = Vec::new();
    let mut streamed_delivery: Vec<FaultDeliveryEvent> = Vec::new();
    let mut streamed_corrections: Vec<RollbackCorrectionRecord> = Vec::new();
    let mut streamed_effects: Vec<GameEffectRecord> = Vec::new();
    let mut streamed_tick_count = 0usize;
    let mut ticks_writer: Option<BufWriter<File>> = ticks_jsonl.as_ref().and_then(|path| {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        File::create(path).ok().map(BufWriter::new)
    });
    let mut last_recorded_tick: Option<u64> = None;
    let is_lockstep_script = matches!(
        script.as_str(),
        "state05-a"
            | "state05-b"
            | "loss-a"
            | "loss-b"
            | "web-linux-lockstep-a"
            | "rollback01-a"
            | "rollback01-b"
            | "window-a"
            | "window-b"
            | "rb-loss-a"
            | "rb-loss-b"
    );

    while err_text.is_none() && Instant::now() < overall_deadline {
        if let Err(err) = session.poll() {
            err_text = Some(format!("{err:?}"));
            break;
        }

        if !handshake_announced {
            let diag_now = session.diagnostics();
            if diag_now.ch1_handshake_complete {
                handshake_announced = true;
                println!(
                    "LIGHTYEAR_PEER_HANDSHAKE name={name} pid={} local_id={:?} roster={:?}",
                    std::process::id(),
                    session.local_player_id(),
                    diag_now.roster
                );
                let _ = std::io::stdout().flush();
            }
        }

        if session.state() == SessionState::Ready {
            let now = Instant::now();
            if ready_at.is_none() {
                ready_at = Some(now);
                last_step_at = now;
                if let Some(snap) = session.snapshot() {
                    for (slot, p) in snap.players.iter().enumerate() {
                        initial_positions.insert(p.id, p.position);
                        initial_pose_records.push(InitialPoseRecord {
                            id: p.id,
                            slot,
                            color_index: p.color_index,
                            position: p.position,
                            yaw: p.yaw,
                        });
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

            let local_id = session.local_player_id();
            let calc_now = session.progress().map_or(0, |p| p.calculated);
            let wall_ms_now = ready_at
                .map(|r| now.saturating_duration_since(r).as_millis() as u64)
                .unwrap_or(0);
            let expected_apply_tick = calc_now + 1 + u64::from(input_delay_ticks);
            let remote_init_xz = initial_positions
                .iter()
                .find(|(id, _)| Some(**id) != local_id)
                .map(|(_, pos)| [pos[0], pos[2]]);
            let local_init_xz = local_id
                .and_then(|id| initial_positions.get(&id))
                .map(|pos| [pos[0], pos[2]]);

            if !is_lockstep_script && !script_commands_sent {
                script_commands_sent = true;
                match script.as_str() {
                    "collision-a" | "visibility-linux" => {
                        if let Some(target) = remote_init_xz {
                            let _ = session.submit(SessionCommand::MoveOrder { id: 101, target });
                        }
                    }
                    "collision-b" => {
                        if let Some(target) = remote_init_xz {
                            let _ = session.submit(SessionCommand::MoveOrder { id: 201, target });
                        }
                    }
                    "web-linux" => {
                        let _ = session.submit(SessionCommand::Input(MoveInput {
                            forward: 1,
                            strafe: 1,
                            turn: 0,
                            world_relative: true,
                            aim_yaw_q: None,
                        }));
                    }
                    _ => {}
                }
            }

            // Deterministic Lockstep scripts: each peer emits ONLY its own commands
            // (never replays opponent commands locally).
            if is_lockstep_script && let Some(my_id) = local_id {
                let sep_tick = u64::from(tick_rate_hz).saturating_mul(5) / 2;
                let sep_tick = sep_tick.max(20);
                match script.as_str() {
                    "state05-a" | "web-linux-lockstep-a" => {
                        if !script_commands_sent && calc_now >= 1 {
                            script_commands_sent = true;
                            if let Some(target) = remote_init_xz {
                                let _ =
                                    session.submit(SessionCommand::MoveOrder { id: 101, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 101,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                        }
                        if !second_order_sent && calc_now >= sep_tick {
                            second_order_sent = true;
                            if let Some(target) = local_init_xz {
                                let _ =
                                    session.submit(SessionCommand::MoveOrder { id: 102, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 102,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                        }
                    }
                    "state05-b" => {
                        if !script_commands_sent && calc_now >= 1 {
                            script_commands_sent = true;
                            if let Some(target) = remote_init_xz {
                                let _ =
                                    session.submit(SessionCommand::MoveOrder { id: 201, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 201,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                        }
                        if !second_order_sent && calc_now >= sep_tick {
                            second_order_sent = true;
                            if let Some(target) = local_init_xz {
                                let _ =
                                    session.submit(SessionCommand::MoveOrder { id: 202, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 202,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                        }
                    }
                    "loss-a" => {
                        if !script_commands_sent && calc_now >= 1 {
                            script_commands_sent = true;
                            if let Some(target) = remote_init_xz {
                                let _ =
                                    session.submit(SessionCommand::MoveOrder { id: 101, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 101,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                        }
                        if !second_order_sent && calc_now >= 36 {
                            second_order_sent = true;
                            let order = TickOrder {
                                id: 102,
                                units: vec![my_id],
                                kind: OneShotOrderKind::Cancel,
                            };
                            let _ = session.submit_tick_order(order);
                            submitted_commands.push(SubmittedCommandRecord {
                                wall_ms: wall_ms_now,
                                submitted_at_calc_tick: calc_now,
                                expected_apply_tick,
                                player_id: my_id,
                                order_id: 102,
                                kind: OneShotOrderKind::Cancel,
                                units: vec![my_id],
                            });
                        }
                    }
                    "loss-b" => {
                        // Fires inside Peer A's 15-tick burst loss window (10..=24) at tick 14.
                        if !script_commands_sent && calc_now >= 12 {
                            script_commands_sent = true;
                            if let Some(target) = remote_init_xz {
                                let _ =
                                    session.submit(SessionCommand::MoveOrder { id: 301, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 301,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                        }
                        // Fires on Peer A's reordered + duplicated tick 30.
                        if !second_order_sent && calc_now >= 28 {
                            second_order_sent = true;
                            if let Some(target) = local_init_xz {
                                let _ =
                                    session.submit(SessionCommand::MoveOrder { id: 302, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 302,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                        }
                        if !third_order_sent && calc_now >= 40 {
                            third_order_sent = true;
                            let order = TickOrder {
                                id: 303,
                                units: vec![my_id],
                                kind: OneShotOrderKind::Cancel,
                            };
                            let _ = session.submit_tick_order(order);
                            submitted_commands.push(SubmittedCommandRecord {
                                wall_ms: wall_ms_now,
                                submitted_at_calc_tick: calc_now,
                                expected_apply_tick,
                                player_id: my_id,
                                order_id: 303,
                                kind: OneShotOrderKind::Cancel,
                                units: vec![my_id],
                            });
                        }
                    }
                    "rollback01-a" => {
                        if let (Some(a_init), Some(b_init)) = (local_init_xz, remote_init_xz) {
                            let mx = (a_init[0] + b_init[0]) * 0.5;
                            let mz = (a_init[1] + b_init[1]) * 0.5;
                            let sign_a = if a_init[0] <= b_init[0] { -1.0f32 } else { 1.0f32 };
                            let sign_b = -sign_a;
                            let delay_u64 = u64::from(input_delay_ticks);
                            let engage_calc = rollback_tick.saturating_add(12).saturating_sub(1 + delay_u64);
                            let sep_calc = rollback_tick.saturating_add(38).saturating_sub(1 + delay_u64);

                            // Stage A at [mx + sign_a * 0.44, mz] (stops ~0.77m from midpoint, zero contact).
                            if !script_commands_sent && calc_now >= 1 {
                                script_commands_sent = true;
                                let target = [mx + sign_a * 0.44, mz];
                                let _ = session.submit(SessionCommand::MoveOrder { id: 101, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 101,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                            // Real confirmed collision after rollback recovery.
                            if !second_order_sent && calc_now >= engage_calc {
                                second_order_sent = true;
                                let target = [mx + sign_b * 4.0, mz];
                                let _ = session.submit(SessionCommand::MoveOrder { id: 102, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 102,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                            // Post-collision separation.
                            if !third_order_sent && calc_now >= sep_calc {
                                third_order_sent = true;
                                let target = a_init;
                                let _ = session.submit(SessionCommand::MoveOrder { id: 103, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 103,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                        }
                    }
                    "rollback01-b" => {
                        if let (Some(b_init), Some(a_init)) = (local_init_xz, remote_init_xz) {
                            let mx = (a_init[0] + b_init[0]) * 0.5;
                            let mz = (a_init[1] + b_init[1]) * 0.5;
                            let sign_a = if a_init[0] <= b_init[0] { -1.0f32 } else { 1.0f32 };
                            let sign_b = -sign_a;
                            let delay_u64 = u64::from(input_delay_ticks);
                            let lunge_calc = rollback_tick.saturating_sub(1).saturating_sub(1 + delay_u64);
                            let evade_calc = rollback_tick.saturating_sub(1 + delay_u64);
                            let engage_calc = rollback_tick.saturating_add(12).saturating_sub(1 + delay_u64);
                            let sep_calc = rollback_tick.saturating_add(38).saturating_sub(1 + delay_u64);

                            // Stage B at [mx + sign_b * 0.44, mz] (~1.54m from A, zero contact).
                            if !script_commands_sent && calc_now >= 1 {
                                script_commands_sent = true;
                                let target = [mx + sign_b * 0.44, mz];
                                let _ = session.submit(SessionCommand::MoveOrder { id: 201, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 201,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                            // Tick T-1 (NOT delayed): B lunges straight into A so A's prediction
                            // (missing tick T) predicts a collision inside T..=T+2!
                            if !second_order_sent && calc_now >= lunge_calc {
                                second_order_sent = true;
                                let target = [mx + sign_a * 2.0, mz];
                                let _ = session.submit(SessionCommand::MoveOrder { id: 202, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 202,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                            // Tick T (DELAYED B->A until A calculates T+2): one-shot evade reverses B
                            // sharply away from A, preventing contact inside T..=T+2!
                            if !third_order_sent && calc_now >= evade_calc {
                                third_order_sent = true;
                                let target = [mx + sign_b * 6.0, mz];
                                let _ = session.submit(SessionCommand::MoveOrder { id: 203, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 203,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                            // Real confirmed collision after rollback recovery.
                            if !fourth_order_sent && calc_now >= engage_calc {
                                fourth_order_sent = true;
                                let target = [mx + sign_a * 4.0, mz];
                                let _ = session.submit(SessionCommand::MoveOrder { id: 204, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 204,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                            // Post-collision separation.
                            if !fifth_order_sent && calc_now >= sep_calc {
                                fifth_order_sent = true;
                                let target = b_init;
                                let _ = session.submit(SessionCommand::MoveOrder { id: 205, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 205,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                        }
                    }
                    "window-a" => {
                        // Submit MoveOrder(501) specifically WHILE paused on prediction_window_exceeded
                        // to prove commands submitted during window pause are never lost!
                        let diag_now = session.diagnostics();
                        if !script_commands_sent
                            && diag_now.lockstep_paused
                            && diag_now.prediction_window_pause_count > 0
                        {
                            script_commands_sent = true;
                            let target = [-6.0, 2.0];
                            let _ = session.submit(SessionCommand::MoveOrder { id: 501, target });
                            submitted_commands.push(SubmittedCommandRecord {
                                wall_ms: wall_ms_now,
                                submitted_at_calc_tick: calc_now,
                                expected_apply_tick,
                                player_id: my_id,
                                order_id: 501,
                                kind: OneShotOrderKind::Move { target },
                                units: Vec::new(),
                            });
                        }
                    }
                    "window-b" => {
                        if !script_commands_sent && calc_now >= 8 {
                            script_commands_sent = true;
                            let target = [5.0, -3.0];
                            let _ = session.submit(SessionCommand::MoveOrder { id: 601, target });
                            submitted_commands.push(SubmittedCommandRecord {
                                wall_ms: wall_ms_now,
                                submitted_at_calc_tick: calc_now,
                                expected_apply_tick,
                                player_id: my_id,
                                order_id: 601,
                                kind: OneShotOrderKind::Move { target },
                                units: Vec::new(),
                            });
                        }
                    }
                    "rb-loss-a" => {
                        if !script_commands_sent && calc_now >= 1 {
                            script_commands_sent = true;
                            if let Some(target) = remote_init_xz {
                                let _ =
                                    session.submit(SessionCommand::MoveOrder { id: 101, target });
                                submitted_commands.push(SubmittedCommandRecord {
                                    wall_ms: wall_ms_now,
                                    submitted_at_calc_tick: calc_now,
                                    expected_apply_tick,
                                    player_id: my_id,
                                    order_id: 101,
                                    kind: OneShotOrderKind::Move { target },
                                    units: Vec::new(),
                                });
                            }
                        }
                        if !second_order_sent && calc_now >= 36 {
                            second_order_sent = true;
                            let order = TickOrder {
                                id: 102,
                                units: vec![my_id],
                                kind: OneShotOrderKind::Cancel,
                            };
                            let _ = session.submit_tick_order(order);
                            submitted_commands.push(SubmittedCommandRecord {
                                wall_ms: wall_ms_now,
                                submitted_at_calc_tick: calc_now,
                                expected_apply_tick,
                                player_id: my_id,
                                order_id: 102,
                                kind: OneShotOrderKind::Cancel,
                                units: vec![my_id],
                            });
                        }
                    }
                    "rb-loss-b" => {
                        // Continuous held movement + one-shot orders inside 15-tick burst loss (10..=24)
                        // and on reordered+duplicated tick 30.
                        if !fourth_order_sent && calc_now >= 1 {
                            fourth_order_sent = true;
                            let _ = session.submit(SessionCommand::Input(MoveInput {
                                forward: 1,
                                strafe: 0,
                                turn: 1,
                                world_relative: false,
                                aim_yaw_q: None,
                            }));
                        }
                        if !script_commands_sent && calc_now >= 12 {
                            script_commands_sent = true;
                            let target = [6.0, 4.0];
                            let _ = session.submit(SessionCommand::MoveOrder { id: 301, target });
                            submitted_commands.push(SubmittedCommandRecord {
                                wall_ms: wall_ms_now,
                                submitted_at_calc_tick: calc_now,
                                expected_apply_tick,
                                player_id: my_id,
                                order_id: 301,
                                kind: OneShotOrderKind::Move { target },
                                units: Vec::new(),
                            });
                        }
                        if !second_order_sent && calc_now >= 28 {
                            second_order_sent = true;
                            let target = [-5.0, -5.0];
                            let _ = session.submit(SessionCommand::MoveOrder { id: 302, target });
                            submitted_commands.push(SubmittedCommandRecord {
                                wall_ms: wall_ms_now,
                                submitted_at_calc_tick: calc_now,
                                expected_apply_tick,
                                player_id: my_id,
                                order_id: 302,
                                kind: OneShotOrderKind::Move { target },
                                units: Vec::new(),
                            });
                        }
                        if !third_order_sent && calc_now >= 40 {
                            third_order_sent = true;
                            let order = TickOrder {
                                id: 303,
                                units: vec![my_id],
                                kind: OneShotOrderKind::Cancel,
                            };
                            let _ = session.submit_tick_order(order);
                            submitted_commands.push(SubmittedCommandRecord {
                                wall_ms: wall_ms_now,
                                submitted_at_calc_tick: calc_now,
                                expected_apply_tick,
                                player_id: my_id,
                                order_id: 303,
                                kind: OneShotOrderKind::Cancel,
                                units: vec![my_id],
                            });
                        }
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

            let confirmed_now = session.progress().and_then(|p| p.confirmed);
            let reached_end_tick = end_tick.is_some_and(|target| calc_now >= target);
            let confirmed_end_tick =
                end_tick.is_some_and(|target| confirmed_now.is_some_and(|c| c >= target));
            if reached_end_tick {
                let drained = session.drain_events();
                order_applied_events += drained.len();
                order_applied_log.extend(drained);
                if confirmed_end_tick {
                    let reached_at = *end_tick_reached_at.get_or_insert(now);
                    // Keep polling briefly after reaching & confirming end_tick so the remote peer
                    // receives our final InputBatch / NACK repairs before this OS process terminates.
                    if now.saturating_duration_since(reached_at) >= Duration::from_millis(450) {
                        break;
                    }
                }
                last_step_at = now;
            } else {
                let raw_elapsed = now.saturating_duration_since(last_step_at);
                last_step_at = now;
                if is_lockstep_script || end_tick.is_some() {
                    // Step strictly 1 fixed tick per outer loop iteration (and pass Duration::ZERO
                    // while paused) so deterministic tick-indexed scripts and `--end-tick` runs
                    // NEVER accumulate pause backlog past `end_tick` or misalign
                    // `expected_apply_tick` across Lockstep and Rollback runs.
                    if session.is_lockstep_paused() {
                        if let Err(err) = session.advance(Duration::ZERO) {
                            err_text = Some(format!("{err:?}"));
                            break;
                        }
                    } else {
                        script_step_budget = (script_step_budget + raw_elapsed).min(fixed_dt);
                        if script_step_budget >= fixed_dt {
                            script_step_budget -= fixed_dt;
                            if !state13_corrupt_fired
                                && let Some(target_t) = state13_corrupt_tick
                                && calc_now + 1 == target_t
                                && let Some(my_id) = session.diagnostics().local_player_id
                            {
                                state13_corrupt_fired =
                                    session.corrupt_player_position_for_state13(
                                        my_id,
                                        state13_corrupt_delta_x,
                                    );
                            }
                            if let Err(err) = session.advance(fixed_dt) {
                                err_text = Some(format!("{err:?}"));
                                break;
                            }
                        }
                    }
                } else if let Err(err) = session.advance(raw_elapsed) {
                    err_text = Some(format!("{err:?}"));
                    break;
                }
                let drained = session.drain_events();
                order_applied_events += drained.len();
                order_applied_log.extend(drained);
            }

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

            // Stream bounded session diagnostic rings continuously so live session memory stays O(1)
            // while the harness captures every single tick, pause, and delivery event with 0 drops.
            let drained_ticks = session.drain_lockstep_tick_records();
            if !drained_ticks.is_empty() {
                streamed_tick_count += drained_ticks.len();
                if let Some(writer) = ticks_writer.as_mut() {
                    for rec in &drained_ticks {
                        if let Ok(line) = serde_json::to_string(rec) {
                            let _ = writeln!(writer, "{line}");
                        }
                    }
                }
            }
            if pauses_json.is_some() {
                streamed_pauses.extend(session.drain_lockstep_pauses());
            } else {
                let _ = session.drain_lockstep_pauses();
            }
            if delivery_json.is_some() {
                streamed_delivery.extend(session.drain_delivery_log());
            } else {
                let _ = session.drain_delivery_log();
            }
            if corrections_json.is_some() {
                streamed_corrections.extend(session.drain_rollback_corrections());
            } else {
                let _ = session.drain_rollback_corrections();
            }
            if effects_json.is_some() {
                streamed_effects.extend(session.drain_confirmed_effects());
            } else {
                let _ = session.drain_confirmed_effects();
            }
        }

        thread::sleep(POLL_SLEEP);
    }

    // Drain any final tail records before shutting down.
    let tail_events = session.drain_events();
    order_applied_events += tail_events.len();
    order_applied_log.extend(tail_events);
    let _ = &order_applied_log;
    let tail_ticks = session.drain_lockstep_tick_records();
    if !tail_ticks.is_empty() {
        streamed_tick_count += tail_ticks.len();
        if let Some(writer) = ticks_writer.as_mut() {
            for rec in &tail_ticks {
                if let Ok(line) = serde_json::to_string(rec) {
                    let _ = writeln!(writer, "{line}");
                }
            }
        }
    }
    if let Some(mut writer) = ticks_writer {
        let _ = writer.flush();
    }
    if pauses_json.is_some() {
        streamed_pauses.extend(session.drain_lockstep_pauses());
        // Include any still-active pause if the run ended mid-pause.
        for active in session.lockstep_pauses() {
            if active.end_wall_ms.is_none() {
                streamed_pauses.push(active);
            }
        }
    }
    if delivery_json.is_some() {
        streamed_delivery.extend(session.drain_delivery_log());
    }
    if corrections_json.is_some() {
        streamed_corrections.extend(session.drain_rollback_corrections());
    }
    if effects_json.is_some() {
        streamed_effects.extend(session.drain_confirmed_effects());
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
        room_seed: Some(effective_seed),
        initial_poses: initial_pose_records,
        initial_state_hash: diag.initial_state_hash,
        ch1_handshake_complete: diag.ch1_handshake_complete,
        p2p_started: diag.p2p_started,
        p2p_start_tick: diag.p2p_start_tick,
        substep_count: diag.substep_count,
        sim_unit_steps: diag.sim_unit_steps,
        sim_physics_steps: diag.sim_physics_steps,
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
        lockstep_pause_count: diag.lockstep_pause_count,
        lockstep_total_pause_ms: diag.lockstep_total_pause_ms,
        lockstep_polls_while_paused: diag.lockstep_polls_while_paused,
        lockstep_tick_count: streamed_tick_count,
        lockstep_tick_records_dropped: diag.lockstep_tick_records_dropped,
        lockstep_pauses_dropped: diag.lockstep_pauses_dropped,
        delivery_log_dropped: session.delivery_log_dropped(),
        rollback_count: diag.rollback_count,
        total_replayed_ticks: diag.total_replayed_ticks,
        max_rollback_depth: diag.max_rollback_depth,
        total_rollback_duration_us: diag.total_rollback_duration_us,
        max_rollback_duration_us: diag.max_rollback_duration_us,
        confirm_latency_samples: diag.confirm_latency_samples,
        max_confirm_latency_ms: diag.max_confirm_latency_ms,
        sum_confirm_latency_ms: diag.sum_confirm_latency_ms,
        cancelled_speculative_event_count: diag.cancelled_speculative_event_count,
        confirmed_effect_count: diag.confirmed_effect_count,
        rollback_corrections_dropped: diag.rollback_corrections_dropped,
        confirmed_effects_dropped: diag.confirmed_effects_dropped,
        prediction_window_pause_count: diag.prediction_window_pause_count,
        history_overflow_count: diag.history_overflow_count,
        ledger_stats: diag.ledger_stats,
        final_state_hash: diag.state_hash,
        extended_final_state_hash: diag.extended_state_hash,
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
    if let Some(path) = pauses_json {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let text = serde_json::to_string_pretty(&streamed_pauses)
            .unwrap_or_else(|_| "[]".to_string());
        let _ = fs::write(&path, text);
    }
    if let Some(path) = delivery_json {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let text = serde_json::to_string_pretty(&streamed_delivery)
            .unwrap_or_else(|_| "[]".to_string());
        let _ = fs::write(&path, text);
    }
    if let Some(path) = commands_json {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let text = serde_json::to_string_pretty(&submitted_commands)
            .unwrap_or_else(|_| "[]".to_string());
        let _ = fs::write(&path, text);
    }
    if let Some(path) = corrections_json {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let text = serde_json::to_string_pretty(&streamed_corrections)
            .unwrap_or_else(|_| "[]".to_string());
        let _ = fs::write(&path, text);
    }
    if let Some(path) = effects_json {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let text = serde_json::to_string_pretty(&streamed_effects)
            .unwrap_or_else(|_| "[]".to_string());
        let _ = fs::write(&path, text);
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

    let test_fault_injector = if id == "SESSION-03" {
        // Deterministically induce a short prediction gap within the actual configured
        // prediction window (ticks 1..=2 confirm first, then tick 3 waits until
        // `local_calc >= 2 + min(W, 3)`) so unmodified `Case::confirmation()` observes
        // `confirmed < calculated` and monotonic catch-up for any W >= 1 without altering W.
        let lead = u64::from(opts.prediction_window_ticks.clamp(1, 3));
        Some(TransportFaultConfig {
            rules: vec![TransportFaultRule::HoldUntilLocalCalculated {
                from_tick: 3,
                to_tick: 3,
                release_when_local_calc_ge: 2 + lead,
            }],
        })
    } else {
        None
    };

    let cfg = LightyearSessionConfig {
        signaling_url: signaling_url.to_string(),
        sync_mode: opts.sync_mode,
        tick_rate_hz: opts.tick_rate_hz,
        expected_peers: 2,
        input_delay_ticks: opts.input_delay_ticks,
        prediction_window_ticks: opts.prediction_window_ticks,
        p2p_start_delay_ticks: 10,
        handshake_timeout: Duration::from_secs(10),
        test_fault_injector,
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

    // Give companion a tiny moment to flush LIGHTYEAR_PEER_READY / LIGHTYEAR_PEER_HANDSHAKE.
    let ready_wait = Instant::now() + Duration::from_millis(250);
    while companion.ready_line().is_none() && Instant::now() < ready_wait {
        thread::sleep(Duration::from_millis(15));
    }
    let companion_ready = companion.ready_line();
    let companion_handshake = companion.handshake_line();
    companion.stop_and_reap();
    if opts.save_artifacts {
        companion.write_logs(iter_dir, &format!("{}_companion", id.to_ascii_lowercase()));
    }

    match outcome {
        Ok(()) => {
            let companion_proof = if id == "SESSION-01" {
                companion_ready.clone().or(companion_handshake)
            } else {
                companion_ready.clone()
            };
            if companion_proof.is_none() {
                return LightyearScenarioResult {
                    id: id.to_string(),
                    name: name.to_string(),
                    iteration,
                    passed: false,
                    duration_ms: started.elapsed().as_millis() as u64,
                    sync_mode: sync_mode_str(opts.sync_mode).to_string(),
                    detail: format!(
                        "Case returned Ok but companion process (pid={companion_pid:?}) never reported LIGHTYEAR_PEER_READY/HANDSHAKE"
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
                    "Case passed on live 2-process Lightyear+Avian pair (subject_pid={}, companion_pid={:?}, steps={}, post_case_state={:?}, post_case_progress={:?}, companion_proof={})",
                    std::process::id(),
                    companion_pid,
                    steps_taken,
                    diag.state,
                    prog,
                    companion_proof.as_deref().unwrap_or("")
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

#[derive(Clone, Debug, Serialize, Deserialize)]
struct FirstDiffArtifact {
    gameplay_tick: u64,
    peer_a_hash: String,
    peer_b_hash: String,
    max_pos_diff_m: f32,
    peer_a_inputs: BTreeMap<PlayerId, sr2_protocol::TickInput>,
    peer_b_inputs: BTreeMap<PlayerId, sr2_protocol::TickInput>,
    peer_a_snapshot: sr2_protocol::ArenaSnapshot,
    peer_b_snapshot: sr2_protocol::ArenaSnapshot,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct GoldenReferenceTick {
    gameplay_tick: u64,
    state_hash: String,
    unit_contact_ticks: u64,
    applied_orders: Vec<AppliedOrderSummary>,
    snapshot: sr2_protocol::ArenaSnapshot,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct GoldenReferenceArtifact {
    scenario: String,
    seed: u64,
    tick_rate_hz: u32,
    input_delay_ticks: u16,
    substep_count: u32,
    end_tick: u64,
    roster: Vec<PlayerId>,
    initial_poses: Vec<InitialPoseRecord>,
    initial_state_hash: String,
    commands: Vec<SubmittedCommandRecord>,
    ticks: Vec<GoldenReferenceTick>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct LockstepVerificationSummary {
    scenario: String,
    passed: bool,
    seed: u64,
    tick_rate_hz: u32,
    input_delay_ticks: u16,
    end_tick: u64,
    peer_a_pid: u32,
    peer_b_pid: u32,
    p2p_start_tick: Option<u32>,
    substep_count: u32,
    peer_a_ticks: usize,
    peer_b_ticks: usize,
    bit_exact_hash_matches: usize,
    hash_mismatches: usize,
    max_pos_diff_m: f32,
    unit_contact_ticks: u64,
    min_pair_dist_m: f32,
    final_pair_dist_m: f32,
    delayed_order_tick_a: Option<u64>,
    delayed_order_tick_b: Option<u64>,
    peer_a_pauses: usize,
    peer_a_total_pause_ms: u64,
    peer_a_polls_while_paused: u64,
    peer_a_ledger_stats: LedgerStats,
    peer_b_ledger_stats: LedgerStats,
    first_diff: Option<FirstDiffArtifact>,
    failures: Vec<String>,
}

struct LockstepPeerPaths {
    output_json: PathBuf,
    ticks_jsonl: PathBuf,
    pauses_json: PathBuf,
    delivery_json: PathBuf,
    commands_json: PathBuf,
    corrections_json: Option<PathBuf>,
    effects_json: Option<PathBuf>,
    fault_json: Option<PathBuf>,
}

#[allow(clippy::too_many_arguments)]
fn spawn_scripted_peer_process(
    harness_exe: &Path,
    name: &str,
    signaling_url: &str,
    room: &str,
    sync_mode: SyncMode,
    tick_rate_hz: u32,
    input_delay_ticks: u16,
    prediction_window_ticks: u16,
    seed: u64,
    player_id: PlayerId,
    script: &str,
    end_tick: u64,
    rollback_tick: Option<u64>,
    duration_ms: u64,
    paths: &LockstepPeerPaths,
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
        sync_mode_str(sync_mode),
        "--tick-rate",
        &tick_rate_hz.to_string(),
        "--input-delay",
        &input_delay_ticks.to_string(),
        "--prediction-window",
        &prediction_window_ticks.to_string(),
        "--expected-peers",
        "2",
        "--seed",
        &seed.to_string(),
        "--player-id",
        &player_id.to_string(),
        "--end-tick",
        &end_tick.to_string(),
        "--script",
        script,
        "--duration-ms",
        &duration_ms.to_string(),
        "--output-json",
        &paths.output_json.to_string_lossy(),
        "--ticks-jsonl",
        &paths.ticks_jsonl.to_string_lossy(),
        "--pauses-json",
        &paths.pauses_json.to_string_lossy(),
        "--delivery-json",
        &paths.delivery_json.to_string_lossy(),
        "--commands-json",
        &paths.commands_json.to_string_lossy(),
    ]);
    if let Some(t) = rollback_tick {
        cmd.args(["--rollback-tick", &t.to_string()]);
    }
    if let Some(path) = &paths.corrections_json {
        cmd.args(["--corrections-json", &path.to_string_lossy()]);
    }
    if let Some(path) = &paths.effects_json {
        cmd.args(["--effects-json", &path.to_string_lossy()]);
    }
    if let Some(fault_path) = &paths.fault_json {
        cmd.args(["--fault-json", &fault_path.to_string_lossy()]);
    }
    ManagedPeerChild::spawn(name, cmd)
}

#[allow(clippy::too_many_arguments)]
fn spawn_lockstep_peer_process(
    harness_exe: &Path,
    name: &str,
    signaling_url: &str,
    room: &str,
    opts: &LightyearSuiteOptions,
    player_id: PlayerId,
    script: &str,
    end_tick: u64,
    duration_ms: u64,
    paths: &LockstepPeerPaths,
) -> Result<ManagedPeerChild, String> {
    spawn_scripted_peer_process(
        harness_exe,
        name,
        signaling_url,
        room,
        SyncMode::Lockstep,
        opts.tick_rate_hz,
        opts.input_delay_ticks,
        0,
        opts.seed,
        player_id,
        script,
        end_tick,
        None,
        duration_ms,
        paths,
    )
}

fn read_ticks_jsonl(path: &Path) -> Result<Vec<LockstepTickRecord>, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed reading ticks JSONL {}: {e}", path.display()))?;
    let mut out = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec = serde_json::from_str::<LockstepTickRecord>(trimmed).map_err(|e| {
            format!(
                "invalid LockstepTickRecord at {} line {}: {e}",
                path.display(),
                idx + 1
            )
        })?;
        out.push(rec);
    }
    Ok(out)
}

fn read_json_vec<T: serde::de::DeserializeOwned>(path: &Path, label: &str) -> Result<Vec<T>, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed reading {label} {}: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("invalid {label} JSON: {e}"))
}

fn pair_distance_xz(snap: &sr2_protocol::ArenaSnapshot) -> Option<f32> {
    if snap.players.len() != 2 {
        return None;
    }
    let a = &snap.players[0];
    let b = &snap.players[1];
    Some(((a.position[0] - b.position[0]).powi(2) + (a.position[2] - b.position[2]).powi(2)).sqrt())
}

fn max_snapshot_pos_diff(
    a: &sr2_protocol::ArenaSnapshot,
    b: &sr2_protocol::ArenaSnapshot,
) -> f32 {
    let mut max_diff = 0.0f32;
    let b_map: BTreeMap<PlayerId, [f32; 3]> = b.players.iter().map(|p| (p.id, p.position)).collect();
    for ap in &a.players {
        if let Some(bp) = b_map.get(&ap.id) {
            let d = ((ap.position[0] - bp[0]).powi(2)
                + (ap.position[1] - bp[1]).powi(2)
                + (ap.position[2] - bp[2]).powi(2))
            .sqrt();
            max_diff = max_diff.max(d);
        }
    }
    max_diff
}

fn run_state_05_lockstep(
    harness_exe: &Path,
    signaling_url: &str,
    opts: &LightyearSuiteOptions,
    iteration: usize,
    iter_dir: &Path,
) -> LightyearScenarioResult {
    let started = Instant::now();
    let scen_dir = iter_dir.join("state05");
    let _ = fs::create_dir_all(&scen_dir);
    let room = format!("ly-state05-{}-{iteration}", opts.seed);
    let end_tick = (u64::from(opts.tick_rate_hz) * 4).max(60);
    let delayed_tick = 2 + u64::from(opts.input_delay_ticks);
    let delay_ms = 400u64;
    let duration_ms = ((end_tick * 1000) / u64::from(opts.tick_rate_hz.max(1))) + 8_000;
    let wait_budget = Duration::from_millis(duration_ms) + CHILD_WAIT_GRACE;

    let fault_cfg = TransportFaultConfig {
        rules: vec![TransportFaultRule::DelayTicks {
            from_tick: delayed_tick,
            to_tick: delayed_tick,
            delay_ms,
        }],
    };
    let fault_a_path = scen_dir.join("peer_a_fault.json");
    if let Ok(text) = serde_json::to_string_pretty(&fault_cfg) {
        let _ = fs::write(&fault_a_path, text);
    }

    let paths_a = LockstepPeerPaths {
        output_json: scen_dir.join("peer_a_report.json"),
        ticks_jsonl: scen_dir.join("peer_a_ticks.jsonl"),
        pauses_json: scen_dir.join("peer_a_pauses.json"),
        delivery_json: scen_dir.join("peer_a_delivery.json"),
        commands_json: scen_dir.join("peer_a_commands.json"),
        corrections_json: None,
        effects_json: None,
        fault_json: Some(fault_a_path),
    };
    let paths_b = LockstepPeerPaths {
        output_json: scen_dir.join("peer_b_report.json"),
        ticks_jsonl: scen_dir.join("peer_b_ticks.jsonl"),
        pauses_json: scen_dir.join("peer_b_pauses.json"),
        delivery_json: scen_dir.join("peer_b_delivery.json"),
        commands_json: scen_dir.join("peer_b_commands.json"),
        corrections_json: None,
        effects_json: None,
        fault_json: None,
    };

    let mut peer_reports = Vec::new();
    let mut child_a = match spawn_lockstep_peer_process(
        harness_exe,
        "peer-a",
        signaling_url,
        &room,
        opts,
        1001,
        "state05-a",
        end_tick,
        duration_ms,
        &paths_a,
    ) {
        Ok(c) => c,
        Err(detail) => {
            return LightyearScenarioResult {
                id: "STATE-05".to_string(),
                name: "lightyear-lockstep-state05".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "lockstep".to_string(),
                detail,
                peer_reports,
            };
        }
    };

    let mut child_b = match spawn_lockstep_peer_process(
        harness_exe,
        "peer-b",
        signaling_url,
        &room,
        opts,
        1002,
        "state05-b",
        end_tick,
        duration_ms,
        &paths_b,
    ) {
        Ok(c) => c,
        Err(detail) => {
            child_a.stop_and_reap();
            return LightyearScenarioResult {
                id: "STATE-05".to_string(),
                name: "lightyear-lockstep-state05".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "lockstep".to_string(),
                detail,
                peer_reports,
            };
        }
    };

    let wait_a = child_a.wait_with_timeout(wait_budget);
    let wait_b = child_b.wait_with_timeout(wait_budget);
    child_a.write_logs(&scen_dir, "peer_a");
    child_b.write_logs(&scen_dir, "peer_b");

    // Independent verifier: evaluates ONLY the artifact files produced by the two OS processes.
    let check = (|| -> Result<String, String> {
        wait_a?;
        wait_b?;
        let a = read_peer_report(&paths_a.output_json)?;
        let b = read_peer_report(&paths_b.output_json)?;
        let ticks_a = read_ticks_jsonl(&paths_a.ticks_jsonl)?;
        let ticks_b = read_ticks_jsonl(&paths_b.ticks_jsonl)?;
        let pauses_a: Vec<LockstepPauseRecord> = read_json_vec(&paths_a.pauses_json, "pauses_a")?;
        let delivery_a: Vec<FaultDeliveryEvent> =
            read_json_vec(&paths_a.delivery_json, "delivery_a")?;
        let cmds_a: Vec<SubmittedCommandRecord> =
            read_json_vec(&paths_a.commands_json, "commands_a")?;
        let cmds_b: Vec<SubmittedCommandRecord> =
            read_json_vec(&paths_b.commands_json, "commands_b")?;

        let mut failures = Vec::new();
        if a.pid == b.pid {
            failures.push("peers did not run in separate OS processes".to_string());
        }
        if a.final_state != "Ready" || b.final_state != "Ready" {
            failures.push(format!(
                "expected both peers Ready, got a={} b={}",
                a.final_state, b.final_state
            ));
        }
        if a.error.is_some() || b.error.is_some() {
            failures.push(format!("peer error: a={:?} b={:?}", a.error, b.error));
        }
        if !a.ch1_handshake_complete || !b.ch1_handshake_complete {
            failures.push("ch1 handshake incomplete".to_string());
        }
        if !a.p2p_started || !b.p2p_started {
            failures.push("P2PStarted incomplete".to_string());
        }
        if a.p2p_start_tick.is_none()
            || a.p2p_start_tick != b.p2p_start_tick
            || a.p2p_start_tick == Some(0)
        {
            failures.push(format!(
                "expected identical non-zero p2p_start_tick, got a={:?} b={:?}",
                a.p2p_start_tick, b.p2p_start_tick
            ));
        }
        if a.roster != vec![1001, 1002] || b.roster != vec![1001, 1002] {
            failures.push(format!(
                "unexpected roster: a={:?} b={:?}",
                a.roster, b.roster
            ));
        }
        if a.initial_state_hash.is_none() || a.initial_state_hash != b.initial_state_hash {
            failures.push(format!(
                "initial_state_hash mismatch: a={:?} b={:?}",
                a.initial_state_hash, b.initial_state_hash
            ));
        }
        if a.substep_count == 0 || a.substep_count != b.substep_count {
            failures.push(format!(
                "invalid substep_count: a={} b={}",
                a.substep_count, b.substep_count
            ));
        }
        if a.ch0_rx_packets == 0
            || b.ch0_rx_packets == 0
            || a.ch1_rx_messages < 2
            || b.ch1_rx_messages < 2
        {
            failures.push("missing real WebRTC ch0/ch1 traffic".to_string());
        }

        // Strict contiguous tick coverage 1..=end_tick, 1:1 real sim step counters, and bit-for-bit SHA-256 parity.
        let expected_len = end_tick as usize;
        if a.lockstep_tick_records_dropped != 0 || b.lockstep_tick_records_dropped != 0 {
            failures.push(format!(
                "unexpected dropped tick records: a={} b={}",
                a.lockstep_tick_records_dropped, b.lockstep_tick_records_dropped
            ));
        }
        if a.sim_unit_steps != end_tick
            || a.sim_physics_steps != end_tick
            || b.sim_unit_steps != end_tick
            || b.sim_physics_steps != end_tick
        {
            failures.push(format!(
                "1:1 sim step counter mismatch: a=({},{}) b=({},{}) expected={end_tick}",
                a.sim_unit_steps, a.sim_physics_steps, b.sim_unit_steps, b.sim_physics_steps
            ));
        }
        if ticks_a.len() != expected_len || ticks_b.len() != expected_len {
            failures.push(format!(
                "expected exactly {expected_len} contiguous ticks on both peers, got a={} b={}",
                ticks_a.len(),
                ticks_b.len()
            ));
        }
        let min_len = ticks_a.len().min(ticks_b.len());
        let mut hash_matches = 0usize;
        let mut max_pos_diff_m = 0.0f32;
        let mut first_diff: Option<FirstDiffArtifact> = None;
        let mut min_pair_dist_m = f32::INFINITY;
        let mut final_pair_dist_m = 0.0f32;
        let mut order_201_ticks_a: Vec<u64> = Vec::new();
        let mut order_201_ticks_b: Vec<u64> = Vec::new();

        for idx in 0..min_len {
            let expected_tick = (idx as u64) + 1;
            let ra = &ticks_a[idx];
            let rb = &ticks_b[idx];
            if ra.gameplay_tick != expected_tick || rb.gameplay_tick != expected_tick {
                failures.push(format!(
                    "non-contiguous gameplay_tick at index {idx}: a={} b={} expected={expected_tick}",
                    ra.gameplay_tick, rb.gameplay_tick
                ));
                break;
            }
            if ra.confirmed_tick != Some(expected_tick) || rb.confirmed_tick != Some(expected_tick) {
                failures.push(format!(
                    "Lockstep tick {expected_tick} was not confirmed on execution: a={:?} b={:?}",
                    ra.confirmed_tick, rb.confirmed_tick
                ));
                break;
            }
            if ra.sim_unit_steps != expected_tick
                || ra.sim_physics_steps != expected_tick
                || rb.sim_unit_steps != expected_tick
                || rb.sim_physics_steps != expected_tick
            {
                failures.push(format!(
                    "per-tick 1:1 sim step mismatch at tick {expected_tick}: a=({},{}) b=({},{})",
                    ra.sim_unit_steps, ra.sim_physics_steps, rb.sim_unit_steps, rb.sim_physics_steps
                ));
                break;
            }
            for o in &ra.applied_orders {
                if o.player == 1002 && o.order_id == 201 {
                    order_201_ticks_a.push(o.tick);
                }
            }
            for o in &rb.applied_orders {
                if o.player == 1002 && o.order_id == 201 {
                    order_201_ticks_b.push(o.tick);
                }
            }
            let pos_diff = max_snapshot_pos_diff(&ra.snapshot, &rb.snapshot);
            max_pos_diff_m = max_pos_diff_m.max(pos_diff);
            if let Some(dist) = pair_distance_xz(&ra.snapshot) {
                min_pair_dist_m = min_pair_dist_m.min(dist);
                final_pair_dist_m = dist;
            }
            if ra.state_hash == rb.state_hash {
                hash_matches += 1;
            } else if first_diff.is_none() {
                first_diff = Some(FirstDiffArtifact {
                    gameplay_tick: expected_tick,
                    peer_a_hash: ra.state_hash.clone(),
                    peer_b_hash: rb.state_hash.clone(),
                    max_pos_diff_m: pos_diff,
                    peer_a_inputs: ra.inputs_by_player.clone(),
                    peer_b_inputs: rb.inputs_by_player.clone(),
                    peer_a_snapshot: ra.snapshot.clone(),
                    peer_b_snapshot: rb.snapshot.clone(),
                });
            }
        }

        if let Some(diff) = &first_diff {
            failures.push(format!(
                "bit-exact hash mismatch at tick {}: a={} b={} max_pos_diff={:.6}m",
                diff.gameplay_tick,
                &diff.peer_a_hash[..12.min(diff.peer_a_hash.len())],
                &diff.peer_b_hash[..12.min(diff.peer_b_hash.len())],
                diff.max_pos_diff_m
            ));
            if let Ok(text) = serde_json::to_string_pretty(diff) {
                let _ = fs::write(scen_dir.join("first_diff.json"), text);
            }
        }

        // Verify deliberate B->A delay of order 201 at tick T caused pause at T-1 with active polling.
        if order_201_ticks_a != vec![delayed_tick] || order_201_ticks_b != vec![delayed_tick] {
            failures.push(format!(
                "delayed order 201 must apply exactly once at tick {delayed_tick} on both peers, got a={order_201_ticks_a:?} b={order_201_ticks_b:?}"
            ));
        }
        let matching_pause = pauses_a.iter().find(|p| {
            p.paused_at_tick == delayed_tick - 1
                && p.waiting_for_tick == delayed_tick
                && p.missing_peers == vec![1002]
                && p.duration_ms >= delay_ms.saturating_sub(120)
                && p.polls_during_pause >= 5
        });
        if matching_pause.is_none() {
            failures.push(format!(
                "expected Peer A Lockstep pause at T-1={} waiting for T={delayed_tick} (missing=[1002], >=280ms, >=5 polls); observed pauses={pauses_a:?}",
                delayed_tick - 1
            ));
        }
        let saw_delayed = delivery_a
            .iter()
            .any(|e| e.action == "delayed" && e.ticks.contains(&delayed_tick));
        let saw_released = delivery_a
            .iter()
            .any(|e| e.action == "released" && e.ticks.contains(&delayed_tick));
        if !saw_delayed || !saw_released {
            failures.push(format!(
                "expected delivery log delayed+released for tick {delayed_tick} on Peer A (delayed={saw_delayed}, released={saw_released})"
            ));
        }

        // Verify physical Avian 3D collision AND post-collision separation.
        if a.unit_contact_ticks == 0 || a.unit_contact_ticks != b.unit_contact_ticks {
            failures.push(format!(
                "expected identical positive Avian contact ticks, got a={} b={}",
                a.unit_contact_ticks, b.unit_contact_ticks
            ));
        }
        if !final_pair_dist_m.is_finite()
            || !min_pair_dist_m.is_finite()
            || final_pair_dist_m < min_pair_dist_m + 1.0
        {
            failures.push(format!(
                "expected post-collision separation >= 1.0m, got min={min_pair_dist_m:.2}m final={final_pair_dist_m:.2}m"
            ));
        }

        // Save reusable golden reference artifact for KP-3 (ROLLBACK-01 comparison).
        if failures.is_empty() {
            let mut merged_cmds = Vec::new();
            merged_cmds.extend(cmds_a);
            merged_cmds.extend(cmds_b);
            merged_cmds.sort_by_key(|c| (c.expected_apply_tick, c.player_id, c.order_id));
            let golden = GoldenReferenceArtifact {
                scenario: "STATE-05".to_string(),
                seed: opts.seed,
                tick_rate_hz: opts.tick_rate_hz,
                input_delay_ticks: opts.input_delay_ticks,
                substep_count: a.substep_count,
                end_tick,
                roster: a.roster.clone(),
                initial_poses: a.initial_poses.clone(),
                initial_state_hash: a.initial_state_hash.clone().unwrap_or_default(),
                commands: merged_cmds,
                ticks: ticks_a
                    .iter()
                    .map(|r| GoldenReferenceTick {
                        gameplay_tick: r.gameplay_tick,
                        state_hash: r.state_hash.clone(),
                        unit_contact_ticks: r.unit_contact_ticks,
                        applied_orders: r.applied_orders.clone(),
                        snapshot: r.snapshot.clone(),
                    })
                    .collect(),
            };
            if let Ok(text) = serde_json::to_string_pretty(&golden) {
                let _ = fs::write(scen_dir.join("golden_reference.json"), text);
            }
        }

        let summary_struct = LockstepVerificationSummary {
            scenario: "STATE-05".to_string(),
            passed: failures.is_empty(),
            seed: opts.seed,
            tick_rate_hz: opts.tick_rate_hz,
            input_delay_ticks: opts.input_delay_ticks,
            end_tick,
            peer_a_pid: a.pid,
            peer_b_pid: b.pid,
            p2p_start_tick: a.p2p_start_tick,
            substep_count: a.substep_count,
            peer_a_ticks: ticks_a.len(),
            peer_b_ticks: ticks_b.len(),
            bit_exact_hash_matches: hash_matches,
            hash_mismatches: min_len.saturating_sub(hash_matches),
            max_pos_diff_m,
            unit_contact_ticks: a.unit_contact_ticks,
            min_pair_dist_m,
            final_pair_dist_m,
            delayed_order_tick_a: order_201_ticks_a.first().copied(),
            delayed_order_tick_b: order_201_ticks_b.first().copied(),
            peer_a_pauses: pauses_a.len(),
            peer_a_total_pause_ms: a.lockstep_total_pause_ms,
            peer_a_polls_while_paused: a.lockstep_polls_while_paused,
            peer_a_ledger_stats: a.ledger_stats,
            peer_b_ledger_stats: b.ledger_stats,
            first_diff,
            failures: failures.clone(),
        };
        if let Ok(text) = serde_json::to_string_pretty(&summary_struct) {
            let _ = fs::write(scen_dir.join("verification.json"), text);
        }

        let pause_dur = matching_pause.map_or(0, |p| p.duration_ms);
        let pause_polls = matching_pause.map_or(0, |p| p.polls_during_pause);
        let detail = format!(
            "pids=({},{}) start_tick={:?} substeps={} ticks={}/{} hash_eq={}/{} max_pos_diff={:.6}m contacts={} dist=({:.2}m->{:.2}m) order201_tick=({:?},{:?}) pause_T{}={}ms/polls={}",
            a.pid,
            b.pid,
            a.p2p_start_tick,
            a.substep_count,
            ticks_a.len(),
            end_tick,
            hash_matches,
            end_tick,
            max_pos_diff_m,
            a.unit_contact_ticks,
            min_pair_dist_m,
            final_pair_dist_m,
            order_201_ticks_a.first().copied(),
            order_201_ticks_b.first().copied(),
            delayed_tick - 1,
            pause_dur,
            pause_polls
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
        id: "STATE-05".to_string(),
        name: "lightyear-lockstep-state05".to_string(),
        iteration,
        passed,
        duration_ms: started.elapsed().as_millis() as u64,
        sync_mode: "lockstep".to_string(),
        detail,
        peer_reports,
    }
}

/// STATE-05 under Lightyear Rollback (`--provider lightyear --sync rollback --scenario STATE-05`):
/// exact same head-on collision, separation, delayed B->A order, seed, poses, and END tick as
/// Lockstep STATE-05; verifies bit-exact post-replay `state_hash`, `extended_state_hash`,
/// `inputs_by_player`, `applied_orders`, real Avian contact, and clean separation.
fn run_state_05_rollback(
    harness_exe: &Path,
    signaling_url: &str,
    opts: &LightyearSuiteOptions,
    iteration: usize,
    iter_dir: &Path,
) -> LightyearScenarioResult {
    let started = Instant::now();
    let scen_dir = iter_dir.join("state05-rollback");
    let _ = fs::create_dir_all(&scen_dir);
    let room = format!("ly-state05-rb-{}-{iteration}", opts.seed);
    let end_tick = (u64::from(opts.tick_rate_hz) * 4).max(60);
    let delayed_tick = 2 + u64::from(opts.input_delay_ticks);
    let delay_ms = 250u64;
    let duration_ms = ((end_tick * 1000) / u64::from(opts.tick_rate_hz.max(1))) + 10_000;
    let wait_budget = Duration::from_millis(duration_ms) + CHILD_WAIT_GRACE;

    let fault_cfg = TransportFaultConfig {
        rules: vec![TransportFaultRule::DelayTicks {
            from_tick: delayed_tick,
            to_tick: delayed_tick,
            delay_ms,
        }],
    };
    let fault_a_path = scen_dir.join("peer_a_fault.json");
    if let Ok(text) = serde_json::to_string_pretty(&fault_cfg) {
        let _ = fs::write(&fault_a_path, text);
    }

    let paths_a = LockstepPeerPaths {
        output_json: scen_dir.join("peer_a_report.json"),
        ticks_jsonl: scen_dir.join("peer_a_ticks.jsonl"),
        pauses_json: scen_dir.join("peer_a_pauses.json"),
        delivery_json: scen_dir.join("peer_a_delivery.json"),
        commands_json: scen_dir.join("peer_a_commands.json"),
        corrections_json: Some(scen_dir.join("peer_a_corrections.json")),
        effects_json: Some(scen_dir.join("peer_a_effects.json")),
        fault_json: Some(fault_a_path),
    };
    let paths_b = LockstepPeerPaths {
        output_json: scen_dir.join("peer_b_report.json"),
        ticks_jsonl: scen_dir.join("peer_b_ticks.jsonl"),
        pauses_json: scen_dir.join("peer_b_pauses.json"),
        delivery_json: scen_dir.join("peer_b_delivery.json"),
        commands_json: scen_dir.join("peer_b_commands.json"),
        corrections_json: Some(scen_dir.join("peer_b_corrections.json")),
        effects_json: Some(scen_dir.join("peer_b_effects.json")),
        fault_json: None,
    };

    let mut peer_reports = Vec::new();
    let mut child_a = match spawn_scripted_peer_process(
        harness_exe,
        "peer-a",
        signaling_url,
        &room,
        SyncMode::Rollback,
        opts.tick_rate_hz,
        opts.input_delay_ticks,
        opts.prediction_window_ticks,
        opts.seed,
        1001,
        "state05-a",
        end_tick,
        None,
        duration_ms,
        &paths_a,
    ) {
        Ok(c) => c,
        Err(detail) => {
            return LightyearScenarioResult {
                id: "STATE-05".to_string(),
                name: "lightyear-rollback-state05".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "rollback".to_string(),
                detail,
                peer_reports,
            };
        }
    };

    let mut child_b = match spawn_scripted_peer_process(
        harness_exe,
        "peer-b",
        signaling_url,
        &room,
        SyncMode::Rollback,
        opts.tick_rate_hz,
        opts.input_delay_ticks,
        opts.prediction_window_ticks,
        opts.seed,
        1002,
        "state05-b",
        end_tick,
        None,
        duration_ms,
        &paths_b,
    ) {
        Ok(c) => c,
        Err(detail) => {
            child_a.stop_and_reap();
            return LightyearScenarioResult {
                id: "STATE-05".to_string(),
                name: "lightyear-rollback-state05".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "rollback".to_string(),
                detail,
                peer_reports,
            };
        }
    };

    let wait_a = child_a.wait_with_timeout(wait_budget);
    let wait_b = child_b.wait_with_timeout(wait_budget);
    child_a.write_logs(&scen_dir, "peer_a");
    child_b.write_logs(&scen_dir, "peer_b");

    let check = (|| -> Result<String, String> {
        wait_a?;
        wait_b?;
        let a = read_peer_report(&paths_a.output_json)?;
        let b = read_peer_report(&paths_b.output_json)?;
        let raw_a = read_ticks_jsonl(&paths_a.ticks_jsonl)?;
        let raw_b = read_ticks_jsonl(&paths_b.ticks_jsonl)?;

        let mut final_a: BTreeMap<u64, LockstepTickRecord> = BTreeMap::new();
        for rec in raw_a {
            final_a.insert(rec.gameplay_tick, rec);
        }
        let mut final_b: BTreeMap<u64, LockstepTickRecord> = BTreeMap::new();
        for rec in raw_b {
            final_b.insert(rec.gameplay_tick, rec);
        }

        let mut failures = Vec::new();
        if a.pid == b.pid {
            failures.push("expected two distinct OS processes".to_string());
        }
        if a.final_state != "Ready" || b.final_state != "Ready" {
            failures.push(format!("final states=({},{})", a.final_state, b.final_state));
        }
        if a.confirmed_tick != Some(end_tick) || b.confirmed_tick != Some(end_tick) {
            failures.push(format!(
                "incomplete confirmation: a={:?} b={:?} expected={end_tick}",
                a.confirmed_tick, b.confirmed_tick
            ));
        }
        if a.lockstep_tick_records_dropped > 0 || b.lockstep_tick_records_dropped > 0 {
            failures.push("dropped tick records".to_string());
        }

        let mut hash_matches = 0u64;
        let mut ext_matches = 0u64;
        let mut max_pos_diff_m = 0.0f32;
        let mut min_pair_dist_m = f32::INFINITY;
        let mut final_pair_dist_m = 0.0f32;
        let mut order_201_a = Vec::new();
        let mut order_201_b = Vec::new();

        for t in 1..=end_tick {
            let (Some(ra), Some(rb)) = (final_a.get(&t), final_b.get(&t)) else {
                failures.push(format!("missing tick {t} on peer A or B"));
                continue;
            };
            if ra.state_hash == rb.state_hash {
                hash_matches += 1;
            } else {
                failures.push(format!("state_hash mismatch at tick {t}"));
            }
            if ra.extended_state_hash == rb.extended_state_hash {
                ext_matches += 1;
            } else {
                failures.push(format!("extended_state_hash mismatch at tick {t}"));
            }
            if ra.inputs_by_player != rb.inputs_by_player {
                failures.push(format!("inputs_by_player mismatch at tick {t}"));
            }
            if ra.applied_orders != rb.applied_orders {
                failures.push(format!("applied_orders mismatch at tick {t}"));
            }
            max_pos_diff_m = max_pos_diff_m.max(max_snapshot_pos_diff(&ra.snapshot, &rb.snapshot));
            if let (Some(p1), Some(p2)) = (
                ra.snapshot.players.iter().find(|p| p.id == 1001),
                ra.snapshot.players.iter().find(|p| p.id == 1002),
            ) {
                let d = ((p1.position[0] - p2.position[0]).powi(2)
                    + (p1.position[2] - p2.position[2]).powi(2))
                .sqrt();
                min_pair_dist_m = min_pair_dist_m.min(d);
                if t == end_tick {
                    final_pair_dist_m = d;
                }
            }
            if ra.applied_orders.iter().any(|o| o.order_id == 201) {
                order_201_a.push(t);
            }
            if rb.applied_orders.iter().any(|o| o.order_id == 201) {
                order_201_b.push(t);
            }
        }

        if a.unit_contact_ticks == 0 || b.unit_contact_ticks == 0 {
            failures.push(format!(
                "expected physical Avian collision on both peers (a={}, b={})",
                a.unit_contact_ticks, b.unit_contact_ticks
            ));
        }
        if final_pair_dist_m < min_pair_dist_m + 2.0 {
            failures.push(format!(
                "expected clean separation after collision (min={min_pair_dist_m:.2}m final={final_pair_dist_m:.2}m)"
            ));
        }
        if order_201_a != vec![delayed_tick] || order_201_b != vec![delayed_tick] {
            failures.push(format!(
                "expected order 201 exact-once at tick {delayed_tick}, got a={order_201_a:?} b={order_201_b:?}"
            ));
        }

        let detail = format!(
            "pids=({},{}) W={} hash_eq={}/{} ext_eq={}/{} max_pos_diff={:.6}m contacts=({},{}) dist=({:.2}m->{:.2}m) rollbacks=({},{}) order201=({:?},{:?})",
            a.pid,
            b.pid,
            opts.prediction_window_ticks,
            hash_matches,
            end_tick,
            ext_matches,
            end_tick,
            max_pos_diff_m,
            a.unit_contact_ticks,
            b.unit_contact_ticks,
            min_pair_dist_m,
            final_pair_dist_m,
            a.rollback_count,
            b.rollback_count,
            order_201_a.first().copied(),
            order_201_b.first().copied()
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
        id: "STATE-05".to_string(),
        name: "lightyear-rollback-state05".to_string(),
        iteration,
        passed,
        duration_ms: started.elapsed().as_millis() as u64,
        sync_mode: "rollback".to_string(),
        detail,
        peer_reports,
    }
}

/// Negative control STATE-13 for Lightyear (both Lockstep & Rollback):
/// injects a 1.5m local Avian Position.x shift on Peer A immediately before tick 20 and verifies
/// that the unchanged pairwise comparator matches ticks 1..=19 bit-for-bit and detects exact
/// `first_diff == Some(20)` on BOTH `state_hash` and `extended_state_hash` without crashing.
fn run_state_13_lightyear(
    harness_exe: &Path,
    signaling_url: &str,
    opts: &LightyearSuiteOptions,
    iteration: usize,
    iter_dir: &Path,
) -> LightyearScenarioResult {
    let started = Instant::now();
    let mode_label = sync_mode_str(opts.sync_mode);
    let scen_dir = iter_dir.join(format!("state13-{mode_label}"));
    let _ = fs::create_dir_all(&scen_dir);
    let room = format!("ly-state13-{mode_label}-{}-{iteration}", opts.seed);
    let end_tick = 40u64;
    let corrupt_tick = 20u64;
    let duration_ms = 12_000u64;
    let wait_budget = Duration::from_millis(duration_ms) + CHILD_WAIT_GRACE;

    let paths_a = LockstepPeerPaths {
        output_json: scen_dir.join("peer_a_report.json"),
        ticks_jsonl: scen_dir.join("peer_a_ticks.jsonl"),
        pauses_json: scen_dir.join("peer_a_pauses.json"),
        delivery_json: scen_dir.join("peer_a_delivery.json"),
        commands_json: scen_dir.join("peer_a_commands.json"),
        corrections_json: None,
        effects_json: None,
        fault_json: None,
    };
    let paths_b = LockstepPeerPaths {
        output_json: scen_dir.join("peer_b_report.json"),
        ticks_jsonl: scen_dir.join("peer_b_ticks.jsonl"),
        pauses_json: scen_dir.join("peer_b_pauses.json"),
        delivery_json: scen_dir.join("peer_b_delivery.json"),
        commands_json: scen_dir.join("peer_b_commands.json"),
        corrections_json: None,
        effects_json: None,
        fault_json: None,
    };

    let build_cmd = |name: &str, pid: PlayerId, script: &str, paths: &LockstepPeerPaths, corrupt: bool| {
        let mut cmd = ProcessCommand::new(harness_exe);
        cmd.args([
            "lightyear-peer",
            "--name",
            name,
            "--signaling",
            signaling_url,
            "--room",
            &room,
            "--sync",
            mode_label,
            "--tick-rate",
            &opts.tick_rate_hz.to_string(),
            "--input-delay",
            &opts.input_delay_ticks.to_string(),
            "--prediction-window",
            &opts.prediction_window_ticks.to_string(),
            "--expected-peers",
            "2",
            "--seed",
            &opts.seed.to_string(),
            "--player-id",
            &pid.to_string(),
            "--end-tick",
            &end_tick.to_string(),
            "--script",
            script,
            "--duration-ms",
            &duration_ms.to_string(),
            "--output-json",
            &paths.output_json.to_string_lossy(),
            "--ticks-jsonl",
            &paths.ticks_jsonl.to_string_lossy(),
            "--pauses-json",
            &paths.pauses_json.to_string_lossy(),
            "--delivery-json",
            &paths.delivery_json.to_string_lossy(),
            "--commands-json",
            &paths.commands_json.to_string_lossy(),
        ]);
        if corrupt {
            cmd.args([
                "--state13-corrupt-tick",
                &corrupt_tick.to_string(),
                "--state13-corrupt-delta-x",
                "1.5",
            ]);
        }
        ManagedPeerChild::spawn(name, cmd)
    };

    let mut peer_reports = Vec::new();
    let mut child_a = match build_cmd("peer-a", 1001, "state05-a", &paths_a, true) {
        Ok(c) => c,
        Err(detail) => {
            return LightyearScenarioResult {
                id: "STATE-13".to_string(),
                name: format!("lightyear-{mode_label}-state13-neg"),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: mode_label.to_string(),
                detail,
                peer_reports,
            };
        }
    };
    let mut child_b = match build_cmd("peer-b", 1002, "state05-b", &paths_b, false) {
        Ok(c) => c,
        Err(detail) => {
            child_a.stop_and_reap();
            return LightyearScenarioResult {
                id: "STATE-13".to_string(),
                name: format!("lightyear-{mode_label}-state13-neg"),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: mode_label.to_string(),
                detail,
                peer_reports,
            };
        }
    };

    let wait_a = child_a.wait_with_timeout(wait_budget);
    let wait_b = child_b.wait_with_timeout(wait_budget);
    child_a.write_logs(&scen_dir, "peer_a");
    child_b.write_logs(&scen_dir, "peer_b");

    let check = (|| -> Result<String, String> {
        wait_a?;
        wait_b?;
        let a = read_peer_report(&paths_a.output_json)?;
        let b = read_peer_report(&paths_b.output_json)?;
        let raw_a = read_ticks_jsonl(&paths_a.ticks_jsonl)?;
        let raw_b = read_ticks_jsonl(&paths_b.ticks_jsonl)?;
        let mut final_a: BTreeMap<u64, LockstepTickRecord> = BTreeMap::new();
        for rec in raw_a {
            final_a.insert(rec.gameplay_tick, rec);
        }
        let mut final_b: BTreeMap<u64, LockstepTickRecord> = BTreeMap::new();
        for rec in raw_b {
            final_b.insert(rec.gameplay_tick, rec);
        }

        let mut failures = Vec::new();
        if a.final_state != "Ready" || b.final_state != "Ready" {
            failures.push(format!("final states=({},{})", a.final_state, b.final_state));
        }
        if a.confirmed_tick != Some(end_tick) || b.confirmed_tick != Some(end_tick) {
            failures.push(format!("incomplete run: a={:?} b={:?}", a.confirmed_tick, b.confirmed_tick));
        }
        let mut first_state_diff: Option<u64> = None;
        let mut first_ext_diff: Option<u64> = None;
        let mut diff_at_target_m = 0.0f32;
        for t in 1..=end_tick {
            let (Some(ra), Some(rb)) = (final_a.get(&t), final_b.get(&t)) else {
                failures.push(format!("missing tick {t}"));
                continue;
            };
            if ra.state_hash != rb.state_hash && first_state_diff.is_none() {
                first_state_diff = Some(t);
            }
            if ra.extended_state_hash != rb.extended_state_hash && first_ext_diff.is_none() {
                first_ext_diff = Some(t);
            }
            if t == corrupt_tick {
                diff_at_target_m = max_snapshot_pos_diff(&ra.snapshot, &rb.snapshot);
            }
        }
        if first_state_diff != Some(corrupt_tick) {
            failures.push(format!(
                "expected first state_hash divergence at tick {corrupt_tick}, got {first_state_diff:?}"
            ));
        }
        if first_ext_diff != Some(corrupt_tick) {
            failures.push(format!(
                "expected first extended_state_hash divergence at tick {corrupt_tick}, got {first_ext_diff:?}"
            ));
        }
        if diff_at_target_m < 1.0 {
            failures.push(format!(
                "expected position diff >= 1.0m at tick {corrupt_tick}, got {diff_at_target_m:.3}m"
            ));
        }
        let diff_artifact = serde_json::json!({
            "scenario": "STATE-13",
            "sync_mode": mode_label,
            "injected_tick": corrupt_tick,
            "first_state_diff_tick": first_state_diff,
            "first_extended_diff_tick": first_ext_diff,
            "pos_diff_at_target_m": diff_at_target_m,
        });
        let _ = fs::write(
            scen_dir.join("first-divergence.json"),
            serde_json::to_string_pretty(&diff_artifact).unwrap_or_default(),
        );
        let detail = format!(
            "NEGATIVE CONTROL VERIFIED (pids=({},{}), pre_match=1..={}, first_state_diff={first_state_diff:?}, first_ext_diff={first_ext_diff:?}, pos_diff@T={diff_at_target_m:.3}m)",
            a.pid,
            b.pid,
            corrupt_tick - 1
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
        id: "STATE-13".to_string(),
        name: format!("lightyear-{mode_label}-state13-neg"),
        iteration,
        passed,
        duration_ms: started.elapsed().as_millis() as u64,
        sync_mode: mode_label.to_string(),
        detail,
        peer_reports,
    }
}

fn run_lockstep_loss_reorder(
    harness_exe: &Path,
    signaling_url: &str,
    opts: &LightyearSuiteOptions,
    iteration: usize,
    iter_dir: &Path,
) -> LightyearScenarioResult {
    let started = Instant::now();
    let scen_dir = iter_dir.join("lockstep-loss");
    let _ = fs::create_dir_all(&scen_dir);
    let room = format!("ly-loss-{}-{iteration}", opts.seed);
    let end_tick = (u64::from(opts.tick_rate_hz) * 2).max(52);
    let duration_ms = ((end_tick * 1000) / u64::from(opts.tick_rate_hz.max(1))) + 10_000;
    let wait_budget = Duration::from_millis(duration_ms) + CHILD_WAIT_GRACE;

    // 15-tick burst loss (10..=24 > LOCKSTEP_INPUT_REDUNDANCY=10) + out-of-order reorder (30 after 32) + 3x dup on tick 30.
    let fault_cfg = TransportFaultConfig {
        rules: vec![
            TransportFaultRule::DropBurstTicks {
                from_tick: 10,
                to_tick: 24,
                max_drops: 45,
            },
            TransportFaultRule::ReorderHoldTick {
                hold_tick: 30,
                release_after_newer_tick: 32,
            },
            TransportFaultRule::DuplicateTick {
                tick: 30,
                extra_copies: 3,
            },
        ],
    };
    let fault_a_path = scen_dir.join("peer_a_fault.json");
    if let Ok(text) = serde_json::to_string_pretty(&fault_cfg) {
        let _ = fs::write(&fault_a_path, text);
    }

    let paths_a = LockstepPeerPaths {
        output_json: scen_dir.join("peer_a_report.json"),
        ticks_jsonl: scen_dir.join("peer_a_ticks.jsonl"),
        pauses_json: scen_dir.join("peer_a_pauses.json"),
        delivery_json: scen_dir.join("peer_a_delivery.json"),
        commands_json: scen_dir.join("peer_a_commands.json"),
        corrections_json: None,
        effects_json: None,
        fault_json: Some(fault_a_path),
    };
    let paths_b = LockstepPeerPaths {
        output_json: scen_dir.join("peer_b_report.json"),
        ticks_jsonl: scen_dir.join("peer_b_ticks.jsonl"),
        pauses_json: scen_dir.join("peer_b_pauses.json"),
        delivery_json: scen_dir.join("peer_b_delivery.json"),
        commands_json: scen_dir.join("peer_b_commands.json"),
        corrections_json: None,
        effects_json: None,
        fault_json: None,
    };

    let mut peer_reports = Vec::new();
    let mut child_a = match spawn_lockstep_peer_process(
        harness_exe,
        "peer-a",
        signaling_url,
        &room,
        opts,
        1001,
        "loss-a",
        end_tick,
        duration_ms,
        &paths_a,
    ) {
        Ok(c) => c,
        Err(detail) => {
            return LightyearScenarioResult {
                id: "LOCKSTEP-LOSS".to_string(),
                name: "lightyear-lockstep-burst-reorder-dup".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "lockstep".to_string(),
                detail,
                peer_reports,
            };
        }
    };

    let mut child_b = match spawn_lockstep_peer_process(
        harness_exe,
        "peer-b",
        signaling_url,
        &room,
        opts,
        1002,
        "loss-b",
        end_tick,
        duration_ms,
        &paths_b,
    ) {
        Ok(c) => c,
        Err(detail) => {
            child_a.stop_and_reap();
            return LightyearScenarioResult {
                id: "LOCKSTEP-LOSS".to_string(),
                name: "lightyear-lockstep-burst-reorder-dup".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "lockstep".to_string(),
                detail,
                peer_reports,
            };
        }
    };

    let wait_a = child_a.wait_with_timeout(wait_budget);
    let wait_b = child_b.wait_with_timeout(wait_budget);
    child_a.write_logs(&scen_dir, "peer_a");
    child_b.write_logs(&scen_dir, "peer_b");

    let check = (|| -> Result<String, String> {
        wait_a?;
        wait_b?;
        let a = read_peer_report(&paths_a.output_json)?;
        let b = read_peer_report(&paths_b.output_json)?;
        let ticks_a = read_ticks_jsonl(&paths_a.ticks_jsonl)?;
        let ticks_b = read_ticks_jsonl(&paths_b.ticks_jsonl)?;
        let pauses_a: Vec<LockstepPauseRecord> = read_json_vec(&paths_a.pauses_json, "pauses_a")?;
        let delivery_a: Vec<FaultDeliveryEvent> =
            read_json_vec(&paths_a.delivery_json, "delivery_a")?;

        let mut failures = Vec::new();
        if a.pid == b.pid {
            failures.push("peers did not run in separate OS processes".to_string());
        }
        if a.final_state != "Ready" || b.final_state != "Ready" {
            failures.push(format!(
                "expected both peers Ready, got a={} b={}",
                a.final_state, b.final_state
            ));
        }
        if a.error.is_some() || b.error.is_some() {
            failures.push(format!("peer error: a={:?} b={:?}", a.error, b.error));
        }

        let expected_len = end_tick as usize;
        if a.lockstep_tick_records_dropped != 0 || b.lockstep_tick_records_dropped != 0 {
            failures.push(format!(
                "unexpected dropped tick records: a={} b={}",
                a.lockstep_tick_records_dropped, b.lockstep_tick_records_dropped
            ));
        }
        if a.sim_unit_steps != end_tick
            || a.sim_physics_steps != end_tick
            || b.sim_unit_steps != end_tick
            || b.sim_physics_steps != end_tick
        {
            failures.push(format!(
                "1:1 sim step counter mismatch: a=({},{}) b=({},{}) expected={end_tick}",
                a.sim_unit_steps, a.sim_physics_steps, b.sim_unit_steps, b.sim_physics_steps
            ));
        }
        if ticks_a.len() != expected_len || ticks_b.len() != expected_len {
            failures.push(format!(
                "expected {expected_len} contiguous ticks on both peers, got a={} b={}",
                ticks_a.len(),
                ticks_b.len()
            ));
        }

        let min_len = ticks_a.len().min(ticks_b.len());
        let mut hash_matches = 0usize;
        let mut max_pos_diff_m = 0.0f32;
        let mut first_diff: Option<FirstDiffArtifact> = None;
        let mut applied_a: BTreeMap<(PlayerId, u64), Vec<u64>> = BTreeMap::new();
        let mut applied_b: BTreeMap<(PlayerId, u64), Vec<u64>> = BTreeMap::new();

        for idx in 0..min_len {
            let expected_tick = (idx as u64) + 1;
            let ra = &ticks_a[idx];
            let rb = &ticks_b[idx];
            if ra.gameplay_tick != expected_tick || rb.gameplay_tick != expected_tick {
                failures.push(format!(
                    "non-contiguous tick at index {idx}: a={} b={}",
                    ra.gameplay_tick, rb.gameplay_tick
                ));
                break;
            }
            if ra.confirmed_tick != Some(expected_tick) || rb.confirmed_tick != Some(expected_tick) {
                failures.push(format!(
                    "unconfirmed tick {expected_tick}: a={:?} b={:?}",
                    ra.confirmed_tick, rb.confirmed_tick
                ));
                break;
            }
            for o in &ra.applied_orders {
                applied_a.entry((o.player, o.order_id)).or_default().push(o.tick);
            }
            for o in &rb.applied_orders {
                applied_b.entry((o.player, o.order_id)).or_default().push(o.tick);
            }
            max_pos_diff_m = max_pos_diff_m.max(max_snapshot_pos_diff(&ra.snapshot, &rb.snapshot));
            if ra.state_hash == rb.state_hash {
                hash_matches += 1;
            } else if first_diff.is_none() {
                first_diff = Some(FirstDiffArtifact {
                    gameplay_tick: expected_tick,
                    peer_a_hash: ra.state_hash.clone(),
                    peer_b_hash: rb.state_hash.clone(),
                    max_pos_diff_m,
                    peer_a_inputs: ra.inputs_by_player.clone(),
                    peer_b_inputs: rb.inputs_by_player.clone(),
                    peer_a_snapshot: ra.snapshot.clone(),
                    peer_b_snapshot: rb.snapshot.clone(),
                });
            }
        }

        if let Some(diff) = &first_diff {
            failures.push(format!(
                "hash divergence at tick {}",
                diff.gameplay_tick
            ));
            if let Ok(text) = serde_json::to_string_pretty(diff) {
                let _ = fs::write(scen_dir.join("first_diff.json"), text);
            }
        }

        // Verify every scripted one-shot order (Move + Cancel, inside burst & on reordered+duplicated tick)
        // executed ONCE on the exact same tick on both peers.
        for &(player, order_id) in &[
            (1001u64, 101u64),
            (1001, 102),
            (1002, 301),
            (1002, 302),
            (1002, 303),
        ] {
            let ta = applied_a.get(&(player, order_id)).cloned().unwrap_or_default();
            let tb = applied_b.get(&(player, order_id)).cloned().unwrap_or_default();
            if ta.len() != 1 || ta != tb {
                failures.push(format!(
                    "order ({player},{order_id}) must apply once at identical tick, got a={ta:?} b={tb:?}"
                ));
            }
        }

        // Verify fault injection actually fired AND NACK/repair + duplicate/out-of-order paths worked.
        let drops = delivery_a.iter().filter(|e| e.action == "dropped").count();
        let reorders_held = delivery_a
            .iter()
            .filter(|e| e.action == "reordered_held")
            .count();
        let reorders_released = delivery_a
            .iter()
            .filter(|e| e.action == "reordered_released")
            .count();
        let dups = delivery_a
            .iter()
            .filter(|e| e.action == "duplicated")
            .count();
        if drops == 0 || reorders_held == 0 || reorders_released == 0 || dups == 0 {
            failures.push(format!(
                "fault injection incomplete: drops={drops} reorder_hold={reorders_held} reorder_rel={reorders_released} dups={dups}"
            ));
        }
        if a.ledger_stats.nacks_sent == 0 || a.ledger_stats.repairs_received == 0 {
            failures.push(format!(
                "expected NACK/repair recovery on Peer A, got {:?}",
                a.ledger_stats
            ));
        }
        if a.ledger_stats.holes_repaired == 0 {
            failures.push(format!(
                "expected holes_repaired > 0 on Peer A, got {:?}",
                a.ledger_stats
            ));
        }
        if a.ledger_stats.duplicate_inputs_ignored == 0 {
            failures.push("expected duplicate_inputs_ignored > 0 on Peer A".to_string());
        }
        if a.ledger_stats.out_of_order_inputs_accepted == 0 {
            failures.push("expected out_of_order_inputs_accepted > 0 on Peer A".to_string());
        }

        let summary_struct = LockstepVerificationSummary {
            scenario: "LOCKSTEP-LOSS".to_string(),
            passed: failures.is_empty(),
            seed: opts.seed,
            tick_rate_hz: opts.tick_rate_hz,
            input_delay_ticks: opts.input_delay_ticks,
            end_tick,
            peer_a_pid: a.pid,
            peer_b_pid: b.pid,
            p2p_start_tick: a.p2p_start_tick,
            substep_count: a.substep_count,
            peer_a_ticks: ticks_a.len(),
            peer_b_ticks: ticks_b.len(),
            bit_exact_hash_matches: hash_matches,
            hash_mismatches: min_len.saturating_sub(hash_matches),
            max_pos_diff_m,
            unit_contact_ticks: a.unit_contact_ticks,
            min_pair_dist_m: 0.0,
            final_pair_dist_m: 0.0,
            delayed_order_tick_a: applied_a.get(&(1002, 301)).and_then(|v| v.first().copied()),
            delayed_order_tick_b: applied_b.get(&(1002, 301)).and_then(|v| v.first().copied()),
            peer_a_pauses: pauses_a.len(),
            peer_a_total_pause_ms: a.lockstep_total_pause_ms,
            peer_a_polls_while_paused: a.lockstep_polls_while_paused,
            peer_a_ledger_stats: a.ledger_stats,
            peer_b_ledger_stats: b.ledger_stats,
            first_diff,
            failures: failures.clone(),
        };
        if let Ok(text) = serde_json::to_string_pretty(&summary_struct) {
            let _ = fs::write(scen_dir.join("verification.json"), text);
        }

        let detail = format!(
            "pids=({},{}) ticks={}/{} hash_eq={}/{} drops={} reorder=({}/{}) dups={} nacks_tx={} repairs_rx={} holes_rep={} ooo={} dup_ign={} o301={:?} o302={:?} o303={:?}",
            a.pid,
            b.pid,
            ticks_a.len(),
            end_tick,
            hash_matches,
            end_tick,
            drops,
            reorders_held,
            reorders_released,
            dups,
            a.ledger_stats.nacks_sent,
            a.ledger_stats.repairs_received,
            a.ledger_stats.holes_repaired,
            a.ledger_stats.out_of_order_inputs_accepted,
            a.ledger_stats.duplicate_inputs_ignored,
            applied_a.get(&(1002, 301)),
            applied_a.get(&(1002, 302)),
            applied_a.get(&(1002, 303))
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
        id: "LOCKSTEP-LOSS".to_string(),
        name: "lightyear-lockstep-burst-reorder-dup".to_string(),
        iteration,
        passed,
        duration_ms: started.elapsed().as_millis() as u64,
        sync_mode: "lockstep".to_string(),
        detail,
        peer_reports,
    }
}

/// Validates scenario-specific `--prediction-window` preconditions honestly without
/// ever silently rewriting a user-requested window (e.g. no hidden `.max(4)`).
fn validate_rollback_scenario_window(scenario_id: &str, window: u16) -> Result<u16, String> {
    match scenario_id {
        "ROLLBACK-01" | "ROLLBACK-01-NEG" => {
            if window < 3 {
                Err(format!(
                    "{scenario_id} requires --prediction-window >= 3 (manifest standard W=4) to predict T..=T+2 ahead of confirmed T-1; got --prediction-window {window}"
                ))
            } else {
                Ok(window)
            }
        }
        "ROLLBACK-WINDOW" | "ROLLBACK-LOSS" => {
            if window == 0 {
                Err(format!(
                    "{scenario_id} requires --prediction-window >= 1; got --prediction-window 0"
                ))
            } else {
                Ok(window)
            }
        }
        _ => Ok(window),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RollbackVerificationSummary {
    scenario: String,
    passed: bool,
    seed: u64,
    tick_rate_hz: u32,
    input_delay_ticks: u16,
    prediction_window_ticks: u16,
    rollback_tick: u64,
    end_tick: u64,
    peer_a_pid: u32,
    peer_b_pid: u32,
    p2p_start_tick: Option<u32>,
    substep_count: u32,
    provisional_diverged_ticks: Vec<u64>,
    provisional_contact_at_t_plus_2: Option<u64>,
    golden_contact_at_t_plus_2: Option<u64>,
    peer_a_rollback_count: u64,
    peer_a_replayed_ticks: u64,
    peer_a_max_rollback_depth: u64,
    peer_a_max_rollback_duration_us: u64,
    peer_a_max_confirm_latency_ms: u64,
    peer_a_cancelled_speculative_events: u64,
    inputs_and_orders_all_four_matched: bool,
    delivery_gated_after_t_plus_2: bool,
    replay_verified: bool,
    peer_b_matched_golden_all_ticks: bool,
    peer_a_matched_golden_before_t: bool,
    final_bit_exact_matches: usize,
    final_extended_hash_matches: usize,
    max_pos_diff_m: f32,
    golden_unit_contact_ticks: u64,
    peer_a_unit_contact_ticks: u64,
    peer_b_unit_contact_ticks: u64,
    first_diff: Option<FirstDiffArtifact>,
    failures: Vec<String>,
}

struct Rollback01VerificationInput<'a> {
    scenario_id: &'a str,
    seed: u64,
    tick_rate_hz: u32,
    input_delay_ticks: u16,
    prediction_window_ticks: u16,
    rollback_tick: u64,
    end_tick: u64,
    ref_a: &'a LightyearPeerReport,
    ref_b: &'a LightyearPeerReport,
    ref_ticks_a: &'a [LockstepTickRecord],
    ref_ticks_b: &'a [LockstepTickRecord],
    ref_effects_a: &'a [GameEffectRecord],
    ref_effects_b: &'a [GameEffectRecord],
    peer_a: &'a LightyearPeerReport,
    peer_b: &'a LightyearPeerReport,
    raw_ticks_a: &'a [LockstepTickRecord],
    raw_ticks_b: &'a [LockstepTickRecord],
    delivery_a: &'a [FaultDeliveryEvent],
    corrections_a: &'a [RollbackCorrectionRecord],
    effects_a: &'a [GameEffectRecord],
    effects_b: &'a [GameEffectRecord],
}

#[derive(Clone, Debug)]
struct Rollback01Evaluation {
    normal_passed: bool,
    lockstep_ref_valid: bool,
    rollback_peers_completed: bool,
    delivery_gated_after_t_plus_2: bool,
    prediction_diverged_and_contact_changed: bool,
    replay_verified: bool,
    inputs_and_orders_all_four_matched: bool,
    peer_b_matched_golden_all_ticks: bool,
    peer_a_matched_golden_before_t: bool,
    peer_a_first_diff: Option<FirstDiffArtifact>,
    non_corruption_failures: Vec<String>,
    all_failures: Vec<String>,
    summary: RollbackVerificationSummary,
    detail: String,
}

fn normalize_effect_tuples(src: &[GameEffectRecord]) -> Vec<(u64, PlayerId, u32, String)> {
    src.iter()
        .map(|e| {
            (
                e.tick,
                e.source,
                e.seq,
                serde_json::to_string(&e.effect).unwrap_or_default(),
            )
        })
        .collect()
}

/// Pure, independent `ROLLBACK-01` verifier operating strictly on the four processes'
/// artifact records (Lockstep ref A/B + Rollback A/B).
fn evaluate_rollback_01(input: &Rollback01VerificationInput<'_>) -> Rollback01Evaluation {
    let Rollback01VerificationInput {
        scenario_id,
        seed,
        tick_rate_hz,
        input_delay_ticks,
        prediction_window_ticks,
        rollback_tick,
        end_tick,
        ref_a,
        ref_b,
        ref_ticks_a,
        ref_ticks_b,
        ref_effects_a,
        ref_effects_b,
        peer_a: a,
        peer_b: b,
        raw_ticks_a,
        raw_ticks_b,
        delivery_a,
        corrections_a,
        effects_a,
        effects_b,
    } = *input;

    let mut non_corruption_failures = Vec::new();
    let mut peer_a_corruption_failures = Vec::new();

    // 1. Validate Lockstep golden reference itself (ref_a vs ref_b across 1..=end_tick).
    let expected_len = end_tick as usize;
    let mut ref_failures = Vec::new();
    if ref_a.pid == ref_b.pid {
        ref_failures.push("Lockstep reference peers did not run in separate OS processes".to_string());
    }
    if ref_a.final_state != "Ready" || ref_b.final_state != "Ready" {
        ref_failures.push(format!(
            "Lockstep reference not Ready: a={} b={}",
            ref_a.final_state, ref_b.final_state
        ));
    }
    if ref_a.error.is_some() || ref_b.error.is_some() {
        ref_failures.push(format!(
            "Lockstep reference peer error: a={:?} b={:?}",
            ref_a.error, ref_b.error
        ));
    }
    if ref_ticks_a.len() != expected_len || ref_ticks_b.len() != expected_len {
        ref_failures.push(format!(
            "Lockstep reference incomplete ticks: a={} b={} expected={expected_len}",
            ref_ticks_a.len(),
            ref_ticks_b.len()
        ));
    }
    let mut golden_a_by_tick: BTreeMap<u64, &LockstepTickRecord> = BTreeMap::new();
    let mut golden_b_by_tick: BTreeMap<u64, &LockstepTickRecord> = BTreeMap::new();
    for (idx, (ra, rb)) in ref_ticks_a.iter().zip(ref_ticks_b.iter()).enumerate() {
        let expected_t = (idx as u64) + 1;
        if ra.gameplay_tick != expected_t
            || rb.gameplay_tick != expected_t
            || ra.state_hash != rb.state_hash
            || ra.extended_state_hash != rb.extended_state_hash
            || ra.extended_state_hash.is_empty()
            || ra.inputs_by_player != rb.inputs_by_player
            || ra.applied_orders != rb.applied_orders
        {
            ref_failures.push(format!(
                "Lockstep reference diverged or non-contiguous at expected tick {expected_t} (a={}, b={})",
                ra.gameplay_tick, rb.gameplay_tick
            ));
            break;
        }
        golden_a_by_tick.insert(ra.gameplay_tick, ra);
        golden_b_by_tick.insert(rb.gameplay_tick, rb);
    }
    if ref_a.unit_contact_ticks == 0 || ref_a.unit_contact_ticks != ref_b.unit_contact_ticks {
        ref_failures.push(format!(
            "Lockstep reference expected real Avian contact > 0, got a={} b={}",
            ref_a.unit_contact_ticks, ref_b.unit_contact_ticks
        ));
    }
    if normalize_effect_tuples(ref_effects_a) != normalize_effect_tuples(ref_effects_b) {
        ref_failures.push("Lockstep reference effects diverged between ref_a and ref_b".to_string());
    }
    let lockstep_ref_valid = ref_failures.is_empty() && golden_a_by_tick.len() == expected_len;
    non_corruption_failures.extend(ref_failures);

    // 2. Validate Rollback peers' connectivity, completion, roster, initial hash, traffic, drops.
    let mut completion_failures = Vec::new();
    if a.pid == b.pid {
        completion_failures.push("Rollback peers did not run in separate OS processes".to_string());
    }
    if a.final_state != "Ready" || b.final_state != "Ready" {
        completion_failures.push(format!(
            "Rollback peers not Ready: a={} b={}",
            a.final_state, b.final_state
        ));
    }
    if a.error.is_some() || b.error.is_some() {
        completion_failures.push(format!("Rollback peer error: a={:?} b={:?}", a.error, b.error));
    }
    if !a.ch1_handshake_complete || !b.ch1_handshake_complete || !a.p2p_started || !b.p2p_started {
        completion_failures.push("Rollback ch1/P2PStart incomplete".to_string());
    }
    if a.p2p_start_tick.is_none()
        || a.p2p_start_tick != b.p2p_start_tick
        || a.p2p_start_tick == Some(0)
    {
        completion_failures.push(format!(
            "Rollback start_tick invalid: a={:?} b={:?}",
            a.p2p_start_tick, b.p2p_start_tick
        ));
    }
    if a.roster != vec![1001, 1002] || b.roster != vec![1001, 1002] {
        completion_failures.push(format!("Rollback roster mismatch: a={:?} b={:?}", a.roster, b.roster));
    }
    if a.initial_state_hash.is_none()
        || a.initial_state_hash != b.initial_state_hash
        || a.initial_state_hash != ref_a.initial_state_hash
    {
        completion_failures.push(format!(
            "initial_state_hash mismatch across Lockstep/Rollback: ref={:?} a={:?} b={:?}",
            ref_a.initial_state_hash, a.initial_state_hash, b.initial_state_hash
        ));
    }
    if a.ch0_rx_packets == 0
        || b.ch0_rx_packets == 0
        || a.ch1_rx_messages < 2
        || b.ch1_rx_messages < 2
    {
        completion_failures.push("Rollback missing real WebRTC ch0/ch1 traffic".to_string());
    }
    if a.lockstep_tick_records_dropped != 0
        || b.lockstep_tick_records_dropped != 0
        || a.rollback_corrections_dropped != 0
        || a.confirmed_effects_dropped != 0
        || b.confirmed_effects_dropped != 0
        || a.history_overflow_count != 0
        || b.history_overflow_count != 0
    {
        completion_failures.push(format!(
            "unexpected dropped telemetry or history overflow: a_ticks_drop={} b_ticks_drop={} corr_drop={} eff_drop=({},{}) hist_ovf=({},{})",
            a.lockstep_tick_records_dropped,
            b.lockstep_tick_records_dropped,
            a.rollback_corrections_dropped,
            a.confirmed_effects_dropped,
            b.confirmed_effects_dropped,
            a.history_overflow_count,
            b.history_overflow_count
        ));
    }
    if a.confirmed_tick.is_none_or(|c| c < end_tick)
        || b.confirmed_tick.is_none_or(|c| c < end_tick)
    {
        completion_failures.push(format!(
            "incomplete confirmation at end_tick={end_tick}: a={:?} b={:?}",
            a.confirmed_tick, b.confirmed_tick
        ));
    }

    // Build first (initial non-replay) and final (last-written) tick maps per peer.
    let mut first_a: BTreeMap<u64, &LockstepTickRecord> = BTreeMap::new();
    let mut final_a: BTreeMap<u64, &LockstepTickRecord> = BTreeMap::new();
    for rec in raw_ticks_a {
        first_a.entry(rec.gameplay_tick).or_insert(rec);
        final_a.insert(rec.gameplay_tick, rec);
    }
    let mut final_b: BTreeMap<u64, &LockstepTickRecord> = BTreeMap::new();
    for rec in raw_ticks_b {
        final_b.insert(rec.gameplay_tick, rec);
    }
    for t in 1..=end_tick {
        if !final_a.contains_key(&t) || !final_b.contains_key(&t) {
            completion_failures.push(format!(
                "missing final tick record at tick {t} (a_present={} b_present={})",
                final_a.contains_key(&t),
                final_b.contains_key(&t)
            ));
            break;
        }
    }
    let rollback_peers_completed = completion_failures.is_empty();
    non_corruption_failures.extend(completion_failures);

    // 3. Verify tick T was genuinely held AND delivered/released ONLY AFTER Peer A calculated T+2.
    let mut delivery_failures = Vec::new();
    // A NACK names the missing tick in the opposite direction. It contains no
    // gameplay input and cannot satisfy (or violate) the B -> A delivery gate.
    let carries_target = |e: &FaultDeliveryEvent| {
        matches!(e.msg_kind.as_str(), "input_batch" | "input_repair") && e.ticks.contains(&rollback_tick)
    };
    let saw_delayed = delivery_a
        .iter()
        .any(|e| e.action == "delayed" && carries_target(e));
    let saw_released = delivery_a
        .iter()
        .any(|e| e.action == "released" && carries_target(e));
    if !saw_delayed || !saw_released {
        delivery_failures.push(format!(
            "expected delivery timeline delayed+released for tick {rollback_tick} on Peer A (delayed={saw_delayed}, released={saw_released})"
        ));
    }
    let t_plus_2 = rollback_tick + 2;
    let t_plus_2_wall_ms = first_a.get(&t_plus_2).map(|r| r.wall_ms);
    let delivery_events_for_t: Vec<&FaultDeliveryEvent> = delivery_a
        .iter()
        .filter(|e| {
            matches!(
                e.action.as_str(),
                "delivered" | "released" | "reordered_released"
            ) && carries_target(e)
        })
        .collect();
    if delivery_events_for_t.is_empty() {
        delivery_failures.push(format!(
            "no delivered/released event observed for tick {rollback_tick} on Peer A"
        ));
    }
    for ev in &delivery_events_for_t {
        if ev.local_calc_tick < t_plus_2 {
            delivery_failures.push(format!(
                "tick {rollback_tick} was delivered/released prematurely at local_calc={} < T+2={t_plus_2} (action={}, wall_ms={})",
                ev.local_calc_tick, ev.action, ev.wall_ms
            ));
            break;
        }
        if let Some(calc_wall_ms) = t_plus_2_wall_ms
            && ev.wall_ms < calc_wall_ms
        {
            delivery_failures.push(format!(
                "tick {rollback_tick} delivery wall_ms={} precedes Peer A calculation of T+2 wall_ms={calc_wall_ms}",
                ev.wall_ms
            ));
            break;
        }
    }
    let delivery_gated_after_t_plus_2 = delivery_failures.is_empty();
    non_corruption_failures.extend(delivery_failures);

    // 4. Prove real misprediction on Peer A in T..=T+2, no premature confirmation of T,
    // and actual contact-outcome change in T..=T+2 vs Lockstep golden reference.
    let mut prediction_failures = Vec::new();
    let mut provisional_diverged_ticks = Vec::new();
    for t in rollback_tick..=t_plus_2 {
        if let (Some(prov), Some(gold)) = (first_a.get(&t), golden_a_by_tick.get(&t)) {
            if prov.is_replay {
                prediction_failures.push(format!(
                    "first tick record at tick {t} was already marked is_replay=true (missing provisional calculation)"
                ));
            }
            if prov.confirmed_tick.is_some_and(|c| c >= rollback_tick) {
                prediction_failures.push(format!(
                    "premature confirmation during prediction at tick {t}: confirmed_tick={:?} >= T={rollback_tick}",
                    prov.confirmed_tick
                ));
            }
            if !prov.is_provisional {
                prediction_failures.push(format!(
                    "expected tick {t} to be initially calculated provisionally on Peer A"
                ));
            }
            if prov.state_hash != gold.state_hash
                || prov.extended_state_hash != gold.extended_state_hash
            {
                provisional_diverged_ticks.push(t);
            }
        } else {
            prediction_failures.push(format!(
                "missing provisional tick record at tick {t} on Peer A (total raw records={})",
                raw_ticks_a.len()
            ));
        }
    }
    if provisional_diverged_ticks.is_empty() {
        prediction_failures.push(format!(
            "no prediction divergence observed on Peer A in {rollback_tick}..={t_plus_2}"
        ));
    }
    let provisional_contact_at_t_plus_2 = first_a.get(&t_plus_2).map(|r| r.unit_contact_ticks);
    let golden_contact_at_t_plus_2 = golden_a_by_tick.get(&t_plus_2).map(|r| r.unit_contact_ticks);
    if provisional_contact_at_t_plus_2.is_none()
        || golden_contact_at_t_plus_2.is_none()
        || provisional_contact_at_t_plus_2 == golden_contact_at_t_plus_2
    {
        prediction_failures.push(format!(
            "contact outcome did not change in T..=T+2 (predicted_contacts@T+2={provisional_contact_at_t_plus_2:?} vs golden_contacts@T+2={golden_contact_at_t_plus_2:?})"
        ));
    }
    let prediction_diverged_and_contact_changed = prediction_failures.is_empty();
    non_corruption_failures.extend(prediction_failures);

    // 5. Prove real stock Lightyear rollback occurred: matching correction record, continuous
    // `is_replay == true` records in `raw_ticks_a` AFTER initial non-replay records covering the
    // full replay range with monotonically increasing real sim/physics counters (detects skipped
    // replay EVEN IF final hashes happen to match!).
    let mut replay_failures = Vec::new();
    let matching_corr = corrections_a.iter().find(|c| {
        c.restore_tick < rollback_tick
            && c.replay_from_tick == c.restore_tick.saturating_add(1)
            && c.replay_from_tick <= rollback_tick
            && c.replay_to_tick >= t_plus_2
            && c.replayed_ticks == c.replay_to_tick - c.replay_from_tick + 1
            && c.replayed_ticks >= 3
    });
    if a.rollback_count == 0 || a.total_replayed_ticks < 3 || matching_corr.is_none() {
        replay_failures.push(format!(
            "expected real rollback restoring <= T-1 ({}) and replaying T..>=T+2 ({rollback_tick}..={t_plus_2}), got rollback_count={} total_replayed={} corrections={corrections_a:?}",
            rollback_tick - 1,
            a.rollback_count,
            a.total_replayed_ticks
        ));
    } else if let Some(corr) = matching_corr {
        if corr.pre_rollback_state_hash == corr.post_rollback_state_hash {
            replay_failures.push("rollback pre/post state hash did not change".to_string());
        }
        if corr.pre_rollback_contact_ticks == corr.post_rollback_contact_ticks {
            replay_failures.push(format!(
                "rollback did not restore Avian collision stats (pre={} post={})",
                corr.pre_rollback_contact_ticks, corr.post_rollback_contact_ticks
            ));
        }
        if corr.cancelled_speculative_events.is_empty() {
            replay_failures.push(
                "expected rollback to cancel at least one false speculative event (Task 1.6.5)"
                    .to_string(),
            );
        }

        // Verify continuous actual `is_replay == true` sequence in `raw_ticks_a` covering
        // `corr.replay_from_tick..=corr.replay_to_tick` AFTER initial calculation of `replay_to_tick`,
        // with strictly increasing real `sim_unit_steps` and `sim_physics_steps` (+1 per tick).
        let expected_range: Vec<u64> = (corr.replay_from_tick..=corr.replay_to_tick).collect();
        let initial_to_idx = raw_ticks_a
            .iter()
            .position(|r| !r.is_replay && r.gameplay_tick == corr.replay_to_tick);
        let mut found_contiguous_replay = false;
        if let Some(after_idx) = initial_to_idx {
            let tail = &raw_ticks_a[(after_idx + 1)..];
            let range_len = expected_range.len();
            if tail.len() >= range_len {
                for start in 0..=(tail.len() - range_len) {
                    let window = &tail[start..(start + range_len)];
                    let ticks_ok = window
                        .iter()
                        .zip(&expected_range)
                        .all(|(rec, &exp_t)| rec.is_replay && rec.gameplay_tick == exp_t);
                    let counters_ok = window.windows(2).all(|pair| {
                        pair[1].sim_unit_steps == pair[0].sim_unit_steps + 1
                            && pair[1].sim_physics_steps == pair[0].sim_physics_steps + 1
                    }) && window[0].sim_unit_steps > raw_ticks_a[after_idx].sim_unit_steps
                        && window[0].sim_physics_steps > raw_ticks_a[after_idx].sim_physics_steps;
                    if ticks_ok && counters_ok {
                        found_contiguous_replay = true;
                        break;
                    }
                }
            }
        }
        if !found_contiguous_replay {
            replay_failures.push(format!(
                "missing continuous real is_replay sequence with +1 sim/physics steps for {}..={} in peer_a_ticks.jsonl",
                corr.replay_from_tick, corr.replay_to_tick
            ));
        }
        if a.sim_unit_steps < end_tick + a.total_replayed_ticks
            || a.sim_physics_steps < end_tick + a.total_replayed_ticks
        {
            replay_failures.push(format!(
                "Peer A real sim/physics step counters ({},{}) are below end_tick({end_tick}) + total_replayed_ticks({})",
                a.sim_unit_steps, a.sim_physics_steps, a.total_replayed_ticks
            ));
        }
    }
    let replay_verified = replay_failures.is_empty();
    non_corruption_failures.extend(replay_failures);

    // 6. Verify final `inputs_by_player` & `applied_orders` across ALL FOUR journals for 1..=END,
    // plus separate Peer B vs golden integrity and Peer A vs golden/B parity.
    let mut inputs_orders_failures = Vec::new();
    let mut peer_b_failures = Vec::new();
    let mut final_hash_matches = 0usize;
    let mut final_ext_matches = 0usize;
    let mut max_pos_diff_m = 0.0f32;
    let mut peer_a_first_diff: Option<FirstDiffArtifact> = None;
    let mut peer_a_matched_golden_before_t = true;

    for t in 1..=end_tick {
        let (Some(ra), Some(rb), Some(rga), Some(rgb)) = (
            final_a.get(&t),
            final_b.get(&t),
            golden_a_by_tick.get(&t),
            golden_b_by_tick.get(&t),
        ) else {
            break;
        };

        if ra.inputs_by_player != rga.inputs_by_player
            || rb.inputs_by_player != rga.inputs_by_player
            || rgb.inputs_by_player != rga.inputs_by_player
        {
            inputs_orders_failures.push(format!(
                "inputs_by_player mismatch across the 4 journals at tick {t}"
            ));
            break;
        }
        if ra.applied_orders != rga.applied_orders
            || rb.applied_orders != rga.applied_orders
            || rgb.applied_orders != rga.applied_orders
        {
            inputs_orders_failures.push(format!(
                "applied_orders mismatch across the 4 journals at tick {t}"
            ));
            break;
        }

        let b_base_eq = rb.state_hash == rga.state_hash;
        let b_ext_eq = !rb.extended_state_hash.is_empty()
            && rb.extended_state_hash == rga.extended_state_hash;
        if (!b_base_eq || !b_ext_eq) && peer_b_failures.is_empty() {
            peer_b_failures.push(format!(
                "Peer B diverged from Lockstep golden at tick {t} (b_hash={} g_hash={})",
                rb.state_hash, rga.state_hash
            ));
        }

        let diff_ab = max_snapshot_pos_diff(&ra.snapshot, &rb.snapshot);
        let diff_ag = max_snapshot_pos_diff(&ra.snapshot, &rga.snapshot);
        let pos_diff = diff_ab.max(diff_ag);
        max_pos_diff_m = max_pos_diff_m.max(pos_diff);

        let a_base_eq = ra.state_hash == rga.state_hash && ra.state_hash == rb.state_hash;
        let a_ext_eq = !ra.extended_state_hash.is_empty()
            && ra.extended_state_hash == rga.extended_state_hash
            && ra.extended_state_hash == rb.extended_state_hash;

        if a_base_eq {
            final_hash_matches += 1;
        }
        if a_ext_eq {
            final_ext_matches += 1;
        }
        if !a_base_eq || !a_ext_eq {
            if t < rollback_tick {
                peer_a_matched_golden_before_t = false;
            }
            if peer_a_first_diff.is_none() {
                peer_a_first_diff = Some(FirstDiffArtifact {
                    gameplay_tick: t,
                    peer_a_hash: format!("{} / ext:{}", ra.state_hash, ra.extended_state_hash),
                    peer_b_hash: format!(
                        "b:{} / g:{} / ext_b:{} / ext_g:{}",
                        rb.state_hash,
                        rga.state_hash,
                        rb.extended_state_hash,
                        rga.extended_state_hash
                    ),
                    max_pos_diff_m: pos_diff,
                    peer_a_inputs: ra.inputs_by_player.clone(),
                    peer_b_inputs: rga.inputs_by_player.clone(),
                    peer_a_snapshot: ra.snapshot.clone(),
                    peer_b_snapshot: rga.snapshot.clone(),
                });
            }
        }
    }

    let inputs_and_orders_all_four_matched = inputs_orders_failures.is_empty()
        && lockstep_ref_valid
        && rollback_peers_completed;
    non_corruption_failures.extend(inputs_orders_failures);

    if let Some(diff) = &peer_a_first_diff {
        peer_a_corruption_failures.push(format!(
            "confirmed state/extended hash divergence at tick {} (max_pos_diff={:.6}m)",
            diff.gameplay_tick, diff.max_pos_diff_m
        ));
    }

    // 7. Exact-once confirmed OrderApplied + Task 1.6.5 confirmed effects & contact parity.
    let norm_ref = normalize_effect_tuples(ref_effects_a);
    let norm_a = normalize_effect_tuples(effects_a);
    let norm_b = normalize_effect_tuples(effects_b);
    if norm_b != norm_ref {
        peer_b_failures.push(format!(
            "Peer B confirmed effects mismatch vs Lockstep golden (ref={} b={})",
            norm_ref.len(),
            norm_b.len()
        ));
    }
    if b.unit_contact_ticks != ref_a.unit_contact_ticks {
        peer_b_failures.push(format!(
            "Peer B final Avian contact ticks mismatch vs golden: golden={} b={}",
            ref_a.unit_contact_ticks, b.unit_contact_ticks
        ));
    }

    for &(player, order_id) in &[
        (1001u64, 101u64),
        (1001, 102),
        (1001, 103),
        (1002, 201),
        (1002, 202),
        (1002, 203),
        (1002, 204),
        (1002, 205),
    ] {
        let count_a = effects_a
            .iter()
            .filter(|e| {
                e.source == player
                    && matches!(e.effect, GameEffectKind::OrderApplied { order_id: id, .. } if id == order_id)
            })
            .count();
        let count_b = effects_b
            .iter()
            .filter(|e| {
                e.source == player
                    && matches!(e.effect, GameEffectKind::OrderApplied { order_id: id, .. } if id == order_id)
            })
            .count();
        if count_b != 1 {
            peer_b_failures.push(format!(
                "Peer B order ({player},{order_id}) confirmed effect count must be 1, got {count_b}"
            ));
        }
        if count_a != 1 {
            // OrderApplied count MUST still be exact-once even under velocity corruption!
            non_corruption_failures.push(format!(
                "Peer A order ({player},{order_id}) confirmed effect count must be 1, got {count_a}"
            ));
        }
    }

    let peer_b_matched_golden_all_ticks =
        peer_b_failures.is_empty() && lockstep_ref_valid && rollback_peers_completed;
    non_corruption_failures.extend(peer_b_failures);

    if norm_a != norm_ref {
        // Under velocity corruption on Peer A, downstream UnitContact effects after T may
        // legitimately differ while OrderApplied effects remain exact-once.
        peer_a_corruption_failures.push(format!(
            "Peer A confirmed effects mismatch vs Lockstep golden (ref={} a={})",
            norm_ref.len(),
            norm_a.len()
        ));
    }
    if a.unit_contact_ticks != ref_a.unit_contact_ticks {
        peer_a_corruption_failures.push(format!(
            "Peer A final Avian contact ticks mismatch vs golden: golden={} a={}",
            ref_a.unit_contact_ticks, a.unit_contact_ticks
        ));
    }

    let mut all_failures = non_corruption_failures.clone();
    all_failures.extend(peer_a_corruption_failures);
    let normal_passed = all_failures.is_empty();

    let summary = RollbackVerificationSummary {
        scenario: scenario_id.to_string(),
        passed: normal_passed,
        seed,
        tick_rate_hz,
        input_delay_ticks,
        prediction_window_ticks,
        rollback_tick,
        end_tick,
        peer_a_pid: a.pid,
        peer_b_pid: b.pid,
        p2p_start_tick: a.p2p_start_tick,
        substep_count: a.substep_count,
        provisional_diverged_ticks: provisional_diverged_ticks.clone(),
        provisional_contact_at_t_plus_2,
        golden_contact_at_t_plus_2,
        peer_a_rollback_count: a.rollback_count,
        peer_a_replayed_ticks: a.total_replayed_ticks,
        peer_a_max_rollback_depth: a.max_rollback_depth,
        peer_a_max_rollback_duration_us: a.max_rollback_duration_us,
        peer_a_max_confirm_latency_ms: a.max_confirm_latency_ms,
        peer_a_cancelled_speculative_events: a.cancelled_speculative_event_count,
        inputs_and_orders_all_four_matched,
        delivery_gated_after_t_plus_2,
        replay_verified,
        peer_b_matched_golden_all_ticks,
        peer_a_matched_golden_before_t,
        final_bit_exact_matches: final_hash_matches,
        final_extended_hash_matches: final_ext_matches,
        max_pos_diff_m,
        golden_unit_contact_ticks: ref_a.unit_contact_ticks,
        peer_a_unit_contact_ticks: a.unit_contact_ticks,
        peer_b_unit_contact_ticks: b.unit_contact_ticks,
        first_diff: peer_a_first_diff.clone(),
        failures: all_failures.clone(),
    };

    let detail = format!(
        "pids=({},{}) T={rollback_tick} W={prediction_window_ticks} prov_div={provisional_diverged_ticks:?} contact@T+2=({provisional_contact_at_t_plus_2:?}->{golden_contact_at_t_plus_2:?}) rollbacks={} replayed={} max_dur={}us max_conf_lat={}ms cancelled_spec={} hash_eq={}/{end_tick} ext_eq={}/{end_tick} contacts=({},{},gold={})",
        a.pid,
        b.pid,
        a.rollback_count,
        a.total_replayed_ticks,
        a.max_rollback_duration_us,
        a.max_confirm_latency_ms,
        a.cancelled_speculative_event_count,
        final_hash_matches,
        final_ext_matches,
        a.unit_contact_ticks,
        b.unit_contact_ticks,
        ref_a.unit_contact_ticks
    );

    Rollback01Evaluation {
        normal_passed,
        lockstep_ref_valid,
        rollback_peers_completed,
        delivery_gated_after_t_plus_2,
        prediction_diverged_and_contact_changed,
        replay_verified,
        inputs_and_orders_all_four_matched,
        peer_b_matched_golden_all_ticks,
        peer_a_matched_golden_before_t,
        peer_a_first_diff,
        non_corruption_failures,
        all_failures,
        summary,
        detail,
    }
}

/// Structured negative-control verdict (zero text-matching `contains` heuristics):
/// Passes ONLY when the unmodified verifier rejected the run strictly because Peer A
/// diverged at exact tick `T = rollback_tick` after a real verified rollback, while
/// Lockstep reference, Peer B, all 4 input/order logs, delivery gating, and completion
/// remained 100% intact. Expected secondary contact/effect diffs on Peer A after `T` are allowed.
fn evaluate_rollback_01_neg(eval: &Rollback01Evaluation) -> (bool, String) {
    let target_t = eval.summary.rollback_tick;
    let first_diff_tick = eval.peer_a_first_diff.as_ref().map(|d| d.gameplay_tick);
    let mut neg_problems = Vec::new();

    if eval.normal_passed {
        neg_problems.push(
            "unmodified verifier unexpectedly PASSED despite velocity corruption".to_string(),
        );
    }
    if !eval.lockstep_ref_valid {
        neg_problems.push("Lockstep golden reference was not intact".to_string());
    }
    if !eval.rollback_peers_completed {
        neg_problems.push("Rollback run was incomplete or had dropped/missing data".to_string());
    }
    if !eval.delivery_gated_after_t_plus_2 {
        neg_problems.push("delivery gating of tick T until T+2 did not hold".to_string());
    }
    if !eval.prediction_diverged_and_contact_changed {
        neg_problems.push("prediction misprediction/contact change did not occur".to_string());
    }
    if !eval.replay_verified {
        neg_problems.push("real rollback restore & replay did not verify".to_string());
    }
    if !eval.inputs_and_orders_all_four_matched {
        neg_problems.push("inputs_by_player / applied_orders did not match across all 4 journals".to_string());
    }
    if !eval.peer_b_matched_golden_all_ticks {
        neg_problems.push("Peer B did not remain 100% intact against Lockstep golden".to_string());
    }
    if !eval.peer_a_matched_golden_before_t {
        neg_problems.push(format!("Peer A diverged BEFORE target tick T={target_t}"));
    }
    if first_diff_tick != Some(target_t) {
        neg_problems.push(format!(
            "expected structured first_diff at exact tick T={target_t}, got {first_diff_tick:?}"
        ));
    }
    if !eval.non_corruption_failures.is_empty() {
        neg_problems.push(format!(
            "unexpected non-corruption failures: {}",
            eval.non_corruption_failures.join("; ")
        ));
    }

    if neg_problems.is_empty() {
        let pos_diff = eval
            .peer_a_first_diff
            .as_ref()
            .map_or(0.0, |d| d.max_pos_diff_m);
        (
            true,
            format!(
                "NEGATIVE CONTROL VERIFIED (structured first_diff=Some({target_t}), max_pos_diff={pos_diff:.6}m, golden&B intact, real rollback verified) | {}",
                eval.detail
            ),
        )
    } else {
        (
            false,
            format!(
                "NEGATIVE CONTROL REJECTED: {} | {}",
                neg_problems.join("; "),
                eval.detail
            ),
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn run_rollback_01(
    harness_exe: &Path,
    signaling_url: &str,
    opts: &LightyearSuiteOptions,
    iteration: usize,
    iter_dir: &Path,
    negative_control: bool,
) -> LightyearScenarioResult {
    let started = Instant::now();
    let scen_id = if negative_control {
        "ROLLBACK-01-NEG"
    } else {
        "ROLLBACK-01"
    };
    let scen_name = if negative_control {
        "lightyear-rollback01-neg-control"
    } else {
        "lightyear-rollback01"
    };

    let prediction_window = match validate_rollback_scenario_window(scen_id, opts.prediction_window_ticks) {
        Ok(w) => w,
        Err(detail) => {
            return LightyearScenarioResult {
                id: scen_id.to_string(),
                name: scen_name.to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "rollback".to_string(),
                detail,
                peer_reports: Vec::new(),
            };
        }
    };

    let scen_dir = iter_dir.join(if negative_control {
        "rollback01-neg"
    } else {
        "rollback01"
    });
    let ref_dir = scen_dir.join("lockstep_ref");
    let rb_dir = scen_dir.join("rollback_run");
    let _ = fs::create_dir_all(&ref_dir);
    let _ = fs::create_dir_all(&rb_dir);

    let tick_rate_hz = opts.tick_rate_hz;
    let input_delay_ticks = opts.input_delay_ticks;
    // Give the approach three seconds to settle before B's lunge. With two
    // seconds (seed 54321 at 30 Hz), residual approach velocity caused a real
    // contact even on the evade branch. Keep the same delay and post-T checks.
    let rollback_tick = 3 * u64::from(tick_rate_hz) + 3;
    let end_tick = rollback_tick + 57;
    let duration_ms = ((end_tick * 1000) / u64::from(tick_rate_hz.max(1))) + 12_000;
    let wait_budget = Duration::from_millis(duration_ms) + CHILD_WAIT_GRACE;

    // Step 1: Separate real 2-process strict Lockstep golden reference run with identical
    // seed, roster [1001, 1002], tick_rate_hz, input_delay_ticks, command schedule, and end_tick.
    let ref_room = format!("ly-rb01-ref-{}-{iteration}-{}", opts.seed, negative_control as u8);
    let ref_paths_a = LockstepPeerPaths {
        output_json: ref_dir.join("peer_a_report.json"),
        ticks_jsonl: ref_dir.join("peer_a_ticks.jsonl"),
        pauses_json: ref_dir.join("peer_a_pauses.json"),
        delivery_json: ref_dir.join("peer_a_delivery.json"),
        commands_json: ref_dir.join("peer_a_commands.json"),
        corrections_json: None,
        effects_json: Some(ref_dir.join("peer_a_effects.json")),
        fault_json: None,
    };
    let ref_paths_b = LockstepPeerPaths {
        output_json: ref_dir.join("peer_b_report.json"),
        ticks_jsonl: ref_dir.join("peer_b_ticks.jsonl"),
        pauses_json: ref_dir.join("peer_b_pauses.json"),
        delivery_json: ref_dir.join("peer_b_delivery.json"),
        commands_json: ref_dir.join("peer_b_commands.json"),
        corrections_json: None,
        effects_json: Some(ref_dir.join("peer_b_effects.json")),
        fault_json: None,
    };

    let mut ref_a_child = match spawn_scripted_peer_process(
        harness_exe,
        "ref-a",
        signaling_url,
        &ref_room,
        SyncMode::Lockstep,
        tick_rate_hz,
        input_delay_ticks,
        0,
        opts.seed,
        1001,
        "rollback01-a",
        end_tick,
        Some(rollback_tick),
        duration_ms,
        &ref_paths_a,
    ) {
        Ok(c) => c,
        Err(detail) => {
            return LightyearScenarioResult {
                id: scen_id.to_string(),
                name: scen_name.to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "rollback".to_string(),
                detail,
                peer_reports: Vec::new(),
            };
        }
    };
    let mut ref_b_child = match spawn_scripted_peer_process(
        harness_exe,
        "ref-b",
        signaling_url,
        &ref_room,
        SyncMode::Lockstep,
        tick_rate_hz,
        input_delay_ticks,
        0,
        opts.seed,
        1002,
        "rollback01-b",
        end_tick,
        Some(rollback_tick),
        duration_ms,
        &ref_paths_b,
    ) {
        Ok(c) => c,
        Err(detail) => {
            ref_a_child.stop_and_reap();
            return LightyearScenarioResult {
                id: scen_id.to_string(),
                name: scen_name.to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "rollback".to_string(),
                detail,
                peer_reports: Vec::new(),
            };
        }
    };
    let ref_wait_a = ref_a_child.wait_with_timeout(wait_budget);
    let ref_wait_b = ref_b_child.wait_with_timeout(wait_budget);
    ref_a_child.write_logs(&ref_dir, "peer_a");
    ref_b_child.write_logs(&ref_dir, "peer_b");

    // Step 2: Real 2-process Rollback run (W = prediction_window, default 4).
    // Delay ALL copies of B->A input for tick T (including redundancy & NACK repairs)
    // until Peer A has calculated tick T+2.
    let rb_room = format!("ly-rb01-run-{}-{iteration}-{}", opts.seed, negative_control as u8);
    let mut fault_rules = vec![TransportFaultRule::HoldUntilLocalCalculated {
        from_tick: rollback_tick,
        to_tick: rollback_tick,
        release_when_local_calc_ge: rollback_tick + 2,
    }];
    if negative_control {
        fault_rules.push(TransportFaultRule::CorruptVelocityAfterRestore {
            target_player: 1002,
            at_restore_tick: rollback_tick - 1,
            delta_vx_mm_per_sec: 3_500,
        });
    }
    let fault_a_path = rb_dir.join("peer_a_fault.json");
    if let Ok(text) = serde_json::to_string_pretty(&TransportFaultConfig { rules: fault_rules }) {
        let _ = fs::write(&fault_a_path, text);
    }

    let rb_paths_a = LockstepPeerPaths {
        output_json: rb_dir.join("peer_a_report.json"),
        ticks_jsonl: rb_dir.join("peer_a_ticks.jsonl"),
        pauses_json: rb_dir.join("peer_a_pauses.json"),
        delivery_json: rb_dir.join("peer_a_delivery.json"),
        commands_json: rb_dir.join("peer_a_commands.json"),
        corrections_json: Some(rb_dir.join("peer_a_corrections.json")),
        effects_json: Some(rb_dir.join("peer_a_effects.json")),
        fault_json: Some(fault_a_path),
    };
    let rb_paths_b = LockstepPeerPaths {
        output_json: rb_dir.join("peer_b_report.json"),
        ticks_jsonl: rb_dir.join("peer_b_ticks.jsonl"),
        pauses_json: rb_dir.join("peer_b_pauses.json"),
        delivery_json: rb_dir.join("peer_b_delivery.json"),
        commands_json: rb_dir.join("peer_b_commands.json"),
        corrections_json: Some(rb_dir.join("peer_b_corrections.json")),
        effects_json: Some(rb_dir.join("peer_b_effects.json")),
        fault_json: None,
    };

    let mut peer_reports = Vec::new();
    let mut rb_a_child = match spawn_scripted_peer_process(
        harness_exe,
        "rb-a",
        signaling_url,
        &rb_room,
        SyncMode::Rollback,
        tick_rate_hz,
        input_delay_ticks,
        prediction_window,
        opts.seed,
        1001,
        "rollback01-a",
        end_tick,
        Some(rollback_tick),
        duration_ms,
        &rb_paths_a,
    ) {
        Ok(c) => c,
        Err(detail) => {
            return LightyearScenarioResult {
                id: scen_id.to_string(),
                name: scen_name.to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "rollback".to_string(),
                detail,
                peer_reports,
            };
        }
    };
    let mut rb_b_child = match spawn_scripted_peer_process(
        harness_exe,
        "rb-b",
        signaling_url,
        &rb_room,
        SyncMode::Rollback,
        tick_rate_hz,
        input_delay_ticks,
        prediction_window,
        opts.seed,
        1002,
        "rollback01-b",
        end_tick,
        Some(rollback_tick),
        duration_ms,
        &rb_paths_b,
    ) {
        Ok(c) => c,
        Err(detail) => {
            rb_a_child.stop_and_reap();
            return LightyearScenarioResult {
                id: scen_id.to_string(),
                name: scen_name.to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "rollback".to_string(),
                detail,
                peer_reports,
            };
        }
    };

    let rb_wait_a = rb_a_child.wait_with_timeout(wait_budget);
    let rb_wait_b = rb_b_child.wait_with_timeout(wait_budget);
    rb_a_child.write_logs(&rb_dir, "peer_a");
    rb_b_child.write_logs(&rb_dir, "peer_b");

    // Step 3: Unmodified independent verifier operating strictly on disk artifacts.
    let eval_result = (|| -> Result<Rollback01Evaluation, String> {
        ref_wait_a?;
        ref_wait_b?;
        rb_wait_a?;
        rb_wait_b?;

        let ref_a = read_peer_report(&ref_paths_a.output_json)?;
        let ref_b = read_peer_report(&ref_paths_b.output_json)?;
        let ref_ticks_a = read_ticks_jsonl(&ref_paths_a.ticks_jsonl)?;
        let ref_ticks_b = read_ticks_jsonl(&ref_paths_b.ticks_jsonl)?;
        let ref_effects_a: Vec<GameEffectRecord> = read_json_vec(
            ref_paths_a.effects_json.as_ref().unwrap(),
            "ref_effects_a",
        )?;
        let ref_effects_b: Vec<GameEffectRecord> = read_json_vec(
            ref_paths_b.effects_json.as_ref().unwrap(),
            "ref_effects_b",
        )?;

        let a = read_peer_report(&rb_paths_a.output_json)?;
        let b = read_peer_report(&rb_paths_b.output_json)?;
        let raw_ticks_a = read_ticks_jsonl(&rb_paths_a.ticks_jsonl)?;
        let raw_ticks_b = read_ticks_jsonl(&rb_paths_b.ticks_jsonl)?;
        let delivery_a: Vec<FaultDeliveryEvent> =
            read_json_vec(&rb_paths_a.delivery_json, "delivery_a")?;
        let corrections_a: Vec<RollbackCorrectionRecord> = read_json_vec(
            rb_paths_a.corrections_json.as_ref().unwrap(),
            "corrections_a",
        )?;
        let effects_a: Vec<GameEffectRecord> =
            read_json_vec(rb_paths_a.effects_json.as_ref().unwrap(), "effects_a")?;
        let effects_b: Vec<GameEffectRecord> =
            read_json_vec(rb_paths_b.effects_json.as_ref().unwrap(), "effects_b")?;

        let eval = evaluate_rollback_01(&Rollback01VerificationInput {
            scenario_id: scen_id,
            seed: opts.seed,
            tick_rate_hz,
            input_delay_ticks,
            prediction_window_ticks: prediction_window,
            rollback_tick,
            end_tick,
            ref_a: &ref_a,
            ref_b: &ref_b,
            ref_ticks_a: &ref_ticks_a,
            ref_ticks_b: &ref_ticks_b,
            ref_effects_a: &ref_effects_a,
            ref_effects_b: &ref_effects_b,
            peer_a: &a,
            peer_b: &b,
            raw_ticks_a: &raw_ticks_a,
            raw_ticks_b: &raw_ticks_b,
            delivery_a: &delivery_a,
            corrections_a: &corrections_a,
            effects_a: &effects_a,
            effects_b: &effects_b,
        });

        if let Some(diff) = &eval.peer_a_first_diff
            && let Ok(text) = serde_json::to_string_pretty(diff)
        {
            let _ = fs::write(scen_dir.join("first_diff.json"), text);
        }
        if let Ok(text) = serde_json::to_string_pretty(&eval.summary) {
            let _ = fs::write(scen_dir.join("verification.json"), text);
        }

        peer_reports.push(a);
        peer_reports.push(b);
        Ok(eval)
    })();

    let (passed, detail) = match eval_result {
        Err(infra_err) => (
            false,
            if negative_control {
                format!("NEGATIVE CONTROL REJECTED (process/artifact error, not divergence): {infra_err}")
            } else {
                infra_err
            },
        ),
        Ok(eval) => {
            if negative_control {
                evaluate_rollback_01_neg(&eval)
            } else if eval.normal_passed {
                (true, eval.detail)
            } else {
                (
                    false,
                    format!("{} | {}", eval.all_failures.join("; "), eval.detail),
                )
            }
        }
    };

    LightyearScenarioResult {
        id: scen_id.to_string(),
        name: scen_name.to_string(),
        iteration,
        passed,
        duration_ms: started.elapsed().as_millis() as u64,
        sync_mode: "rollback".to_string(),
        detail,
        peer_reports,
    }
}

fn run_rollback_window_exceeded(
    harness_exe: &Path,
    signaling_url: &str,
    opts: &LightyearSuiteOptions,
    iteration: usize,
    iter_dir: &Path,
) -> LightyearScenarioResult {
    let started = Instant::now();
    let prediction_window = match validate_rollback_scenario_window(
        "ROLLBACK-WINDOW",
        opts.prediction_window_ticks,
    ) {
        Ok(w) => w,
        Err(detail) => {
            return LightyearScenarioResult {
                id: "ROLLBACK-WINDOW".to_string(),
                name: "lightyear-rollback-window-exceeded".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "rollback".to_string(),
                detail,
                peer_reports: Vec::new(),
            };
        }
    };
    let scen_dir = iter_dir.join("rollback-window");
    let _ = fs::create_dir_all(&scen_dir);
    let room = format!("ly-rb-win-{}-{iteration}", opts.seed);
    let tick_rate_hz = opts.tick_rate_hz;
    let end_tick = (10 + u64::from(prediction_window) + 28).max(42);
    let delay_ms = (((u64::from(prediction_window) + 6) * 1000) / u64::from(tick_rate_hz.max(1))).max(500);
    let duration_ms = ((end_tick * 1000) / u64::from(tick_rate_hz.max(1))) + delay_ms + 10_000;
    let wait_budget = Duration::from_millis(duration_ms) + CHILD_WAIT_GRACE;

    let fault_cfg = TransportFaultConfig {
        rules: vec![TransportFaultRule::DelayTicks {
            from_tick: 10,
            to_tick: 10,
            delay_ms,
        }],
    };
    let fault_a_path = scen_dir.join("peer_a_fault.json");
    if let Ok(text) = serde_json::to_string_pretty(&fault_cfg) {
        let _ = fs::write(&fault_a_path, text);
    }

    let paths_a = LockstepPeerPaths {
        output_json: scen_dir.join("peer_a_report.json"),
        ticks_jsonl: scen_dir.join("peer_a_ticks.jsonl"),
        pauses_json: scen_dir.join("peer_a_pauses.json"),
        delivery_json: scen_dir.join("peer_a_delivery.json"),
        commands_json: scen_dir.join("peer_a_commands.json"),
        corrections_json: Some(scen_dir.join("peer_a_corrections.json")),
        effects_json: Some(scen_dir.join("peer_a_effects.json")),
        fault_json: Some(fault_a_path),
    };
    let paths_b = LockstepPeerPaths {
        output_json: scen_dir.join("peer_b_report.json"),
        ticks_jsonl: scen_dir.join("peer_b_ticks.jsonl"),
        pauses_json: scen_dir.join("peer_b_pauses.json"),
        delivery_json: scen_dir.join("peer_b_delivery.json"),
        commands_json: scen_dir.join("peer_b_commands.json"),
        corrections_json: Some(scen_dir.join("peer_b_corrections.json")),
        effects_json: Some(scen_dir.join("peer_b_effects.json")),
        fault_json: None,
    };

    let mut peer_reports = Vec::new();
    let mut child_a = match spawn_scripted_peer_process(
        harness_exe,
        "peer-a",
        signaling_url,
        &room,
        SyncMode::Rollback,
        tick_rate_hz,
        opts.input_delay_ticks,
        prediction_window,
        opts.seed,
        1001,
        "window-a",
        end_tick,
        None,
        duration_ms,
        &paths_a,
    ) {
        Ok(c) => c,
        Err(detail) => {
            return LightyearScenarioResult {
                id: "ROLLBACK-WINDOW".to_string(),
                name: "lightyear-rollback-window-exceeded".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "rollback".to_string(),
                detail,
                peer_reports,
            };
        }
    };
    let mut child_b = match spawn_scripted_peer_process(
        harness_exe,
        "peer-b",
        signaling_url,
        &room,
        SyncMode::Rollback,
        tick_rate_hz,
        opts.input_delay_ticks,
        prediction_window,
        opts.seed,
        1002,
        "window-b",
        end_tick,
        None,
        duration_ms,
        &paths_b,
    ) {
        Ok(c) => c,
        Err(detail) => {
            child_a.stop_and_reap();
            return LightyearScenarioResult {
                id: "ROLLBACK-WINDOW".to_string(),
                name: "lightyear-rollback-window-exceeded".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "rollback".to_string(),
                detail,
                peer_reports,
            };
        }
    };

    let wait_a = child_a.wait_with_timeout(wait_budget);
    let wait_b = child_b.wait_with_timeout(wait_budget);
    child_a.write_logs(&scen_dir, "peer_a");
    child_b.write_logs(&scen_dir, "peer_b");

    let check = (|| -> Result<String, String> {
        wait_a?;
        wait_b?;
        let a = read_peer_report(&paths_a.output_json)?;
        let b = read_peer_report(&paths_b.output_json)?;
        let raw_a = read_ticks_jsonl(&paths_a.ticks_jsonl)?;
        let raw_b = read_ticks_jsonl(&paths_b.ticks_jsonl)?;
        let pauses_a: Vec<LockstepPauseRecord> = read_json_vec(&paths_a.pauses_json, "pauses_a")?;
        let effects_a: Vec<GameEffectRecord> =
            read_json_vec(paths_a.effects_json.as_ref().unwrap(), "effects_a")?;
        let effects_b: Vec<GameEffectRecord> =
            read_json_vec(paths_b.effects_json.as_ref().unwrap(), "effects_b")?;

        let mut failures = Vec::new();
        if a.pid == b.pid {
            failures.push("peers did not run in separate OS processes".to_string());
        }
        if a.final_state != "Ready" || b.final_state != "Ready" || a.error.is_some() || b.error.is_some() {
            failures.push(format!(
                "unexpected peer state/error: a=({}, {:?}) b=({}, {:?})",
                a.final_state, a.error, b.final_state, b.error
            ));
        }
        if a.prediction_window_pause_count == 0 {
            failures.push("expected prediction_window_pause_count >= 1 on Peer A".to_string());
        }
        let win_pause = pauses_a
            .iter()
            .find(|p| p.reason == "prediction_window_exceeded" && p.polls_during_pause >= 3);
        if win_pause.is_none() {
            failures.push(format!(
                "expected prediction_window_exceeded pause with >=3 active polls, got {pauses_a:?}"
            ));
        }
        if let Some(p) = win_pause
            && p.paused_at_tick > p.waiting_for_tick.saturating_sub(1) + u64::from(prediction_window)
        {
            failures.push(format!(
                "Peer A paused at tick {} which exceeded confirmed {} + W({prediction_window})",
                p.paused_at_tick,
                p.waiting_for_tick.saturating_sub(1)
            ));
        }
        if a.rollback_count == 0 {
            failures.push("expected rollback_count >= 1 after delayed tick 10 released".to_string());
        }
        if a.confirmed_tick != Some(end_tick) || b.confirmed_tick != Some(end_tick) {
            failures.push(format!(
                "expected confirmed_tick == {end_tick}, got a={:?} b={:?}",
                a.confirmed_tick, b.confirmed_tick
            ));
        }

        let mut final_a = BTreeMap::new();
        for r in &raw_a {
            final_a.insert(r.gameplay_tick, r);
        }
        let mut final_b = BTreeMap::new();
        for r in &raw_b {
            final_b.insert(r.gameplay_tick, r);
        }
        let mut hash_eq = 0usize;
        for t in 1..=end_tick {
            if let (Some(ra), Some(rb)) = (final_a.get(&t), final_b.get(&t))
                && ra.state_hash == rb.state_hash
                && !ra.extended_state_hash.is_empty()
                && ra.extended_state_hash == rb.extended_state_hash
            {
                hash_eq += 1;
            } else {
                failures.push(format!("state/extended hash mismatch or gap at tick {t}"));
                break;
            }
        }
        for &(player, order_id) in &[(1001u64, 501u64), (1002, 601)] {
            let ca = effects_a
                .iter()
                .filter(|e| e.source == player && matches!(e.effect, GameEffectKind::OrderApplied { order_id: id, .. } if id == order_id))
                .count();
            let cb = effects_b
                .iter()
                .filter(|e| e.source == player && matches!(e.effect, GameEffectKind::OrderApplied { order_id: id, .. } if id == order_id))
                .count();
            if ca != 1 || cb != 1 {
                failures.push(format!(
                    "order ({player},{order_id}) must apply exact-once after window recovery, got a={ca} b={cb}"
                ));
            }
        }

        let detail = format!(
            "pids=({},{}) W={prediction_window} win_pauses={} pause_ms={} polls={} rollbacks={} hash_eq={}/{end_tick}",
            a.pid,
            b.pid,
            a.prediction_window_pause_count,
            win_pause.map_or(0, |p| p.duration_ms),
            win_pause.map_or(0, |p| p.polls_during_pause),
            a.rollback_count,
            hash_eq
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
        id: "ROLLBACK-WINDOW".to_string(),
        name: "lightyear-rollback-window-exceeded".to_string(),
        iteration,
        passed,
        duration_ms: started.elapsed().as_millis() as u64,
        sync_mode: "rollback".to_string(),
        detail,
        peer_reports,
    }
}

fn run_rollback_loss_reorder(
    harness_exe: &Path,
    signaling_url: &str,
    opts: &LightyearSuiteOptions,
    iteration: usize,
    iter_dir: &Path,
) -> LightyearScenarioResult {
    let started = Instant::now();
    let prediction_window = match validate_rollback_scenario_window(
        "ROLLBACK-LOSS",
        opts.prediction_window_ticks,
    ) {
        Ok(w) => w,
        Err(detail) => {
            return LightyearScenarioResult {
                id: "ROLLBACK-LOSS".to_string(),
                name: "lightyear-rollback-burst-reorder-dup".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "rollback".to_string(),
                detail,
                peer_reports: Vec::new(),
            };
        }
    };
    let scen_dir = iter_dir.join("rollback-loss");
    let _ = fs::create_dir_all(&scen_dir);
    let room = format!("ly-rb-loss-{}-{iteration}", opts.seed);
    let tick_rate_hz = opts.tick_rate_hz;
    let end_tick = (u64::from(tick_rate_hz) * 2).max(52);
    let duration_ms = ((end_tick * 1000) / u64::from(tick_rate_hz.max(1))) + 12_000;
    let wait_budget = Duration::from_millis(duration_ms) + CHILD_WAIT_GRACE;

    let fault_cfg = TransportFaultConfig {
        rules: vec![
            TransportFaultRule::DropBurstTicks {
                from_tick: 10,
                to_tick: 24,
                max_drops: 45,
            },
            TransportFaultRule::ReorderHoldTick {
                hold_tick: 30,
                release_after_newer_tick: 32,
            },
            TransportFaultRule::DuplicateTick {
                tick: 30,
                extra_copies: 3,
            },
        ],
    };
    let fault_a_path = scen_dir.join("peer_a_fault.json");
    if let Ok(text) = serde_json::to_string_pretty(&fault_cfg) {
        let _ = fs::write(&fault_a_path, text);
    }

    let paths_a = LockstepPeerPaths {
        output_json: scen_dir.join("peer_a_report.json"),
        ticks_jsonl: scen_dir.join("peer_a_ticks.jsonl"),
        pauses_json: scen_dir.join("peer_a_pauses.json"),
        delivery_json: scen_dir.join("peer_a_delivery.json"),
        commands_json: scen_dir.join("peer_a_commands.json"),
        corrections_json: Some(scen_dir.join("peer_a_corrections.json")),
        effects_json: Some(scen_dir.join("peer_a_effects.json")),
        fault_json: Some(fault_a_path),
    };
    let paths_b = LockstepPeerPaths {
        output_json: scen_dir.join("peer_b_report.json"),
        ticks_jsonl: scen_dir.join("peer_b_ticks.jsonl"),
        pauses_json: scen_dir.join("peer_b_pauses.json"),
        delivery_json: scen_dir.join("peer_b_delivery.json"),
        commands_json: scen_dir.join("peer_b_commands.json"),
        corrections_json: Some(scen_dir.join("peer_b_corrections.json")),
        effects_json: Some(scen_dir.join("peer_b_effects.json")),
        fault_json: None,
    };

    let mut peer_reports = Vec::new();
    let mut child_a = match spawn_scripted_peer_process(
        harness_exe,
        "peer-a",
        signaling_url,
        &room,
        SyncMode::Rollback,
        tick_rate_hz,
        opts.input_delay_ticks,
        prediction_window,
        opts.seed,
        1001,
        "rb-loss-a",
        end_tick,
        None,
        duration_ms,
        &paths_a,
    ) {
        Ok(c) => c,
        Err(detail) => {
            return LightyearScenarioResult {
                id: "ROLLBACK-LOSS".to_string(),
                name: "lightyear-rollback-burst-reorder-dup".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "rollback".to_string(),
                detail,
                peer_reports,
            };
        }
    };
    let mut child_b = match spawn_scripted_peer_process(
        harness_exe,
        "peer-b",
        signaling_url,
        &room,
        SyncMode::Rollback,
        tick_rate_hz,
        opts.input_delay_ticks,
        prediction_window,
        opts.seed,
        1002,
        "rb-loss-b",
        end_tick,
        None,
        duration_ms,
        &paths_b,
    ) {
        Ok(c) => c,
        Err(detail) => {
            child_a.stop_and_reap();
            return LightyearScenarioResult {
                id: "ROLLBACK-LOSS".to_string(),
                name: "lightyear-rollback-burst-reorder-dup".to_string(),
                iteration,
                passed: false,
                duration_ms: started.elapsed().as_millis() as u64,
                sync_mode: "rollback".to_string(),
                detail,
                peer_reports,
            };
        }
    };

    let wait_a = child_a.wait_with_timeout(wait_budget);
    let wait_b = child_b.wait_with_timeout(wait_budget);
    child_a.write_logs(&scen_dir, "peer_a");
    child_b.write_logs(&scen_dir, "peer_b");

    let check = (|| -> Result<String, String> {
        wait_a?;
        wait_b?;
        let a = read_peer_report(&paths_a.output_json)?;
        let b = read_peer_report(&paths_b.output_json)?;
        let raw_a = read_ticks_jsonl(&paths_a.ticks_jsonl)?;
        let raw_b = read_ticks_jsonl(&paths_b.ticks_jsonl)?;
        let delivery_a: Vec<FaultDeliveryEvent> =
            read_json_vec(&paths_a.delivery_json, "delivery_a")?;
        let effects_a: Vec<GameEffectRecord> =
            read_json_vec(paths_a.effects_json.as_ref().unwrap(), "effects_a")?;
        let effects_b: Vec<GameEffectRecord> =
            read_json_vec(paths_b.effects_json.as_ref().unwrap(), "effects_b")?;

        let mut failures = Vec::new();
        if a.pid == b.pid {
            failures.push("peers did not run in separate OS processes".to_string());
        }
        if a.final_state != "Ready" || b.final_state != "Ready" || a.error.is_some() || b.error.is_some() {
            failures.push(format!(
                "unexpected peer state/error: a=({}, {:?}) b=({}, {:?})",
                a.final_state, a.error, b.final_state, b.error
            ));
        }
        if a.confirmed_tick != Some(end_tick) || b.confirmed_tick != Some(end_tick) {
            failures.push(format!(
                "expected confirmed_tick == {end_tick}, got a={:?} b={:?}",
                a.confirmed_tick, b.confirmed_tick
            ));
        }

        let mut final_a = BTreeMap::new();
        let mut saw_held_only_prediction = false;
        for r in &raw_a {
            if r.is_provisional
                && let Some(inp_b) = r.inputs_by_player.get(&1002)
                && inp_b.held.forward == 1
                && inp_b.orders.is_empty()
            {
                saw_held_only_prediction = true;
            }
            final_a.insert(r.gameplay_tick, r);
        }
        let mut final_b = BTreeMap::new();
        for r in &raw_b {
            final_b.insert(r.gameplay_tick, r);
        }
        if !saw_held_only_prediction {
            failures.push("expected provisional ticks to predict held movement without repeating one-shot orders".to_string());
        }

        let mut hash_eq = 0usize;
        for t in 1..=end_tick {
            if let (Some(ra), Some(rb)) = (final_a.get(&t), final_b.get(&t))
                && ra.state_hash == rb.state_hash
                && !ra.extended_state_hash.is_empty()
                && ra.extended_state_hash == rb.extended_state_hash
            {
                hash_eq += 1;
            } else {
                failures.push(format!("state/extended hash mismatch or gap at tick {t}"));
                break;
            }
        }

        let drops = delivery_a.iter().filter(|e| e.action == "dropped").count();
        let reorders_held = delivery_a.iter().filter(|e| e.action == "reordered_held").count();
        let reorders_released = delivery_a.iter().filter(|e| e.action == "reordered_released").count();
        let dups = delivery_a.iter().filter(|e| e.action == "duplicated").count();
        if drops == 0 || reorders_held == 0 || reorders_released == 0 || dups == 0 {
            failures.push(format!(
                "fault injection incomplete: drops={drops} reorder=({reorders_held}/{reorders_released}) dups={dups}"
            ));
        }
        if a.ledger_stats.nacks_sent == 0
            || a.ledger_stats.repairs_received == 0
            || a.ledger_stats.holes_repaired == 0
            || a.ledger_stats.out_of_order_inputs_accepted == 0
            || a.ledger_stats.duplicate_inputs_ignored == 0
        {
            failures.push(format!("incomplete ledger recovery stats: {:?}", a.ledger_stats));
        }
        for &(player, order_id) in &[
            (1001u64, 101u64),
            (1001, 102),
            (1002, 301),
            (1002, 302),
            (1002, 303),
        ] {
            let ca = effects_a
                .iter()
                .filter(|e| e.source == player && matches!(e.effect, GameEffectKind::OrderApplied { order_id: id, .. } if id == order_id))
                .count();
            let cb = effects_b
                .iter()
                .filter(|e| e.source == player && matches!(e.effect, GameEffectKind::OrderApplied { order_id: id, .. } if id == order_id))
                .count();
            if ca != 1 || cb != 1 {
                failures.push(format!(
                    "order ({player},{order_id}) confirmed count must be 1 on both peers, got a={ca} b={cb}"
                ));
            }
        }
        if effects_a != effects_b {
            failures.push(format!(
                "confirmed effects diverged between Peer A ({}) and Peer B ({})",
                effects_a.len(),
                effects_b.len()
            ));
        }

        let detail = format!(
            "pids=({},{}) W={prediction_window} hash_eq={}/{end_tick} drops={} reorder=({}/{}) dups={} nacks={} repairs={} holes={} ooo={} dup_ign={} rollbacks={}",
            a.pid,
            b.pid,
            hash_eq,
            drops,
            reorders_held,
            reorders_released,
            dups,
            a.ledger_stats.nacks_sent,
            a.ledger_stats.repairs_received,
            a.ledger_stats.holes_repaired,
            a.ledger_stats.out_of_order_inputs_accepted,
            a.ledger_stats.duplicate_inputs_ignored,
            a.rollback_count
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
        id: "ROLLBACK-LOSS".to_string(),
        name: "lightyear-rollback-burst-reorder-dup".to_string(),
        iteration,
        passed,
        duration_ms: started.elapsed().as_millis() as u64,
        sync_mode: "rollback".to_string(),
        detail,
        peer_reports,
    }
}

pub fn run_lightyear_suite(opts: LightyearSuiteOptions) -> ExitCode {
    if opts.sync_mode == SyncMode::StateSync {
        eprintln!(
            "Unsupported combination: --provider lightyear does not support --sync state-sync (use rollback or lockstep)"
        );
        return ExitCode::FAILURE;
    }
    if opts.sync_mode == SyncMode::Lockstep && opts.prediction_window_ticks != 0 {
        eprintln!(
            "Unsupported combination: --provider lightyear --sync lockstep requires --prediction-window 0 (got {})",
            opts.prediction_window_ticks
        );
        return ExitCode::FAILURE;
    }
    if opts.sync_mode == SyncMode::Rollback && opts.prediction_window_ticks == 0 {
        eprintln!(
            "Unsupported combination: --provider lightyear --sync rollback requires --prediction-window >= 1 (got 0)"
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

    let all: Vec<(&str, &str)> = match opts.sync_mode {
        SyncMode::Lockstep => vec![
            ("STATE-05", "lightyear-lockstep-state05"),
            ("STATE-13", "lightyear-lockstep-state13-neg"),
            ("LOCKSTEP-LOSS", "lightyear-lockstep-burst-reorder-dup"),
            ("SEAM-02", "lightyear-incompatible-config"),
            ("SESSION-01", "session-01-lifecycle"),
            ("SESSION-02", "session-02-move-order"),
        ],
        SyncMode::Rollback | SyncMode::StateSync => vec![
            ("STATE-05", "lightyear-rollback-state05"),
            ("STATE-13", "lightyear-rollback-state13-neg"),
            ("ROLLBACK-01", "lightyear-rollback01"),
            ("ROLLBACK-01-NEG", "lightyear-rollback01-neg-control"),
            ("ROLLBACK-WINDOW", "lightyear-rollback-window-exceeded"),
            ("ROLLBACK-LOSS", "lightyear-rollback-burst-reorder-dup"),
            ("SEAM-01", "lightyear-seam-collision"),
            ("SEAM-02", "lightyear-incompatible-config"),
            ("SESSION-01", "session-01-lifecycle"),
            ("SESSION-02", "session-02-move-order"),
            ("SESSION-03", "session-03-confirmation"),
        ],
    };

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
                "ROLLBACK-01" => run_rollback_01(
                    &harness_exe,
                    &signaling.url,
                    &opts,
                    iteration,
                    &iter_dir,
                    false,
                ),
                "ROLLBACK-01-NEG" => run_rollback_01(
                    &harness_exe,
                    &signaling.url,
                    &opts,
                    iteration,
                    &iter_dir,
                    true,
                ),
                "ROLLBACK-WINDOW" => run_rollback_window_exceeded(
                    &harness_exe,
                    &signaling.url,
                    &opts,
                    iteration,
                    &iter_dir,
                ),
                "ROLLBACK-LOSS" => run_rollback_loss_reorder(
                    &harness_exe,
                    &signaling.url,
                    &opts,
                    iteration,
                    &iter_dir,
                ),
                "STATE-05" => match opts.sync_mode {
                    SyncMode::Lockstep => run_state_05_lockstep(
                        &harness_exe,
                        &signaling.url,
                        &opts,
                        iteration,
                        &iter_dir,
                    ),
                    SyncMode::Rollback | SyncMode::StateSync => run_state_05_rollback(
                        &harness_exe,
                        &signaling.url,
                        &opts,
                        iteration,
                        &iter_dir,
                    ),
                },
                "STATE-13" => run_state_13_lightyear(
                    &harness_exe,
                    &signaling.url,
                    &opts,
                    iteration,
                    &iter_dir,
                ),
                "LOCKSTEP-LOSS" => run_lockstep_loss_reorder(
                    &harness_exe,
                    &signaling.url,
                    &opts,
                    iteration,
                    &iter_dir,
                ),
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
                "SESSION-03" => run_contract_case(
                    id,
                    name,
                    &harness_exe,
                    &signaling.url,
                    &opts,
                    iteration,
                    &iter_dir,
                    |c| c.confirmation(),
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

#[cfg(test)]
mod tests {
    use sr2_protocol::{ArenaSnapshot, PlayerCubeState, TickInput};

    use super::*;

    struct SyntheticRollback01Fixture {
        rollback_tick: u64,
        end_tick: u64,
        ref_a: LightyearPeerReport,
        ref_b: LightyearPeerReport,
        ref_ticks_a: Vec<LockstepTickRecord>,
        ref_ticks_b: Vec<LockstepTickRecord>,
        ref_effects_a: Vec<GameEffectRecord>,
        ref_effects_b: Vec<GameEffectRecord>,
        peer_a: LightyearPeerReport,
        peer_b: LightyearPeerReport,
        raw_ticks_a: Vec<LockstepTickRecord>,
        raw_ticks_b: Vec<LockstepTickRecord>,
        delivery_a: Vec<FaultDeliveryEvent>,
        corrections_a: Vec<RollbackCorrectionRecord>,
        effects_a: Vec<GameEffectRecord>,
        effects_b: Vec<GameEffectRecord>,
    }

    impl SyntheticRollback01Fixture {
        fn valid() -> Self {
            let rollback_tick = 5u64;
            let end_tick = 10u64;
            let make_snap = |t: u64, x_offset: f32| ArenaSnapshot {
                tick: t,
                tick_rate_hz: 30,
                room_seed: 12345,
                arena_half_extent: 24.0,
                players: vec![
                    PlayerCubeState {
                        id: 1001,
                        color_index: 0,
                        position: [0.0, 0.6, 0.0],
                        velocity: [0.0, 0.0, 0.0],
                        yaw: 0.0,
                        input: MoveInput::default(),
                        move_target: None,
                    },
                    PlayerCubeState {
                        id: 1002,
                        color_index: 1,
                        position: [1.5 + x_offset, 0.6, 0.0],
                        velocity: [0.0, 0.0, 0.0],
                        yaw: 0.0,
                        input: MoveInput::default(),
                        move_target: None,
                    },
                ],
            };
            let make_inputs = |t: u64| {
                let mut m = BTreeMap::new();
                m.insert(1001, TickInput::empty());
                let mut b_in = TickInput::empty();
                if t == rollback_tick {
                    b_in.orders.push(TickOrder::move_primary(203, [5.0, 0.0]));
                }
                m.insert(1002, b_in);
                m
            };
            let make_orders = |t: u64| {
                if t == rollback_tick {
                    vec![AppliedOrderSummary {
                        tick: t,
                        player: 1002,
                        order_id: 203,
                        kind: OneShotOrderKind::Move { target: [5.0, 0.0] },
                    }]
                } else {
                    Vec::new()
                }
            };
            let make_rec = |t: u64,
                            steps: u64,
                            confirmed: Option<u64>,
                            wall_ms: u64,
                            is_replay: bool,
                            is_provisional: bool,
                            hash_tag: &str,
                            contacts: u64,
                            x_offset: f32| LockstepTickRecord {
                epoch: 1,
                gameplay_tick: t,
                network_tick: 20 + t as u32,
                substep_count: 6,
                sim_unit_steps: steps,
                sim_physics_steps: steps,
                confirmed_tick: confirmed,
                wall_ms,
                state_hash: format!("state-{hash_tag}-{t}"),
                extended_state_hash: format!("ext-{hash_tag}-{t}"),
                is_replay,
                is_provisional,
                unit_contact_ticks: contacts,
                applied_orders: make_orders(t),
                inputs_by_player: make_inputs(t),
                snapshot: make_snap(t, x_offset),
            };

            let mut ref_ticks_a = Vec::new();
            let mut ref_ticks_b = Vec::new();
            for t in 1..=end_tick {
                let contacts = if t >= 9 { t - 8 } else { 0 };
                let rec = make_rec(t, t, Some(t), t * 33, false, false, "gold", contacts, 0.0);
                ref_ticks_a.push(rec.clone());
                ref_ticks_b.push(rec);
            }

            let mut raw_ticks_a = Vec::new();
            let mut raw_ticks_b = Vec::new();
            // Ticks 1..=4 normal on A.
            for t in 1..rollback_tick {
                raw_ticks_a.push(make_rec(t, t, Some(t), t * 33, false, false, "gold", 0, 0.0));
            }
            // Provisional T..=T+2 (5, 6, 7) on A with mispredicted contact at T+2=7.
            raw_ticks_a.push(make_rec(5, 5, Some(4), 165, false, true, "prov", 0, -0.1));
            raw_ticks_a.push(make_rec(6, 6, Some(4), 198, false, true, "prov", 0, -0.2));
            raw_ticks_a.push(make_rec(7, 7, Some(4), 231, false, true, "prov", 1, -0.35));
            // Real continuous replay of 5, 6, 7 with monotonically increasing sim/physics steps 8, 9, 10!
            raw_ticks_a.push(make_rec(5, 8, Some(4), 240, true, false, "gold", 0, 0.0));
            raw_ticks_a.push(make_rec(6, 9, Some(4), 240, true, false, "gold", 0, 0.0));
            raw_ticks_a.push(make_rec(7, 10, Some(4), 240, true, false, "gold", 0, 0.0));
            // Remaining ticks 8..=10 on A (steps 11, 12, 13).
            for t in 8..=end_tick {
                let contacts = if t >= 9 { t - 8 } else { 0 };
                raw_ticks_a.push(make_rec(
                    t,
                    t + 3,
                    Some(t),
                    t * 33 + 10,
                    false,
                    false,
                    "gold",
                    contacts,
                    0.0,
                ));
            }
            for t in 1..=end_tick {
                let contacts = if t >= 9 { t - 8 } else { 0 };
                raw_ticks_b.push(make_rec(t, t, Some(t), t * 33, false, false, "gold", contacts, 0.0));
            }

            let all_order_effects: Vec<GameEffectRecord> = [
                (1001u64, 101u64, 1u64),
                (1001, 102, 8),
                (1001, 103, 10),
                (1002, 201, 1),
                (1002, 202, 4),
                (1002, 203, rollback_tick),
                (1002, 204, 8),
                (1002, 205, 10),
            ]
            .into_iter()
            .enumerate()
            .map(|(seq, (src, oid, t))| GameEffectRecord {
                epoch: 1,
                tick: t,
                source: src,
                seq: seq as u32,
                effect: GameEffectKind::OrderApplied {
                    order_id: oid,
                    order_kind: OneShotOrderKind::Move { target: [0.0, 0.0] },
                },
            })
            .collect();
            let mut effects = all_order_effects;
            for t in 9..=10u64 {
                effects.push(GameEffectRecord {
                    epoch: 1,
                    tick: t,
                    source: 1001,
                    seq: 10,
                    effect: GameEffectKind::UnitContact {
                        peer_a: 1001,
                        peer_b: 1002,
                    },
                });
            }

            let make_report = |name: &str,
                               pid: u32,
                               local_id: PlayerId,
                               sim_steps: u64,
                               rollbacks: u64,
                               replayed: u64,
                               cancelled: u64| LightyearPeerReport {
                name: name.to_string(),
                pid,
                script: name.to_string(),
                room: "test-room".to_string(),
                final_state: "Ready".to_string(),
                local_player_id: Some(local_id),
                local_player_id_str: Some(local_id.to_string()),
                roster: vec![1001, 1002],
                roster_str: vec!["1001".to_string(), "1002".to_string()],
                room_seed: Some(12345),
                initial_poses: Vec::new(),
                initial_state_hash: Some("init-hash".to_string()),
                ch1_handshake_complete: true,
                p2p_started: true,
                p2p_start_tick: Some(20),
                substep_count: 6,
                sim_unit_steps: sim_steps,
                sim_physics_steps: sim_steps,
                calculated_tick: Some(end_tick),
                confirmed_tick: Some(end_tick),
                unit_contact_ticks: 2,
                unit_contact_events: 2,
                last_contact_tick: Some(10),
                ch0_tx_packets: 50,
                ch0_rx_packets: 50,
                ch1_tx_messages: 2,
                ch1_rx_messages: 2,
                local_displacement_m: 2.0,
                remote_displacement_m: 2.0,
                order_applied_events: 8,
                lockstep_pause_count: 0,
                lockstep_total_pause_ms: 0,
                lockstep_polls_while_paused: 0,
                lockstep_tick_count: end_tick as usize,
                lockstep_tick_records_dropped: 0,
                lockstep_pauses_dropped: 0,
                delivery_log_dropped: 0,
                rollback_count: rollbacks,
                total_replayed_ticks: replayed,
                max_rollback_depth: replayed,
                total_rollback_duration_us: 900,
                max_rollback_duration_us: 900,
                confirm_latency_samples: end_tick,
                max_confirm_latency_ms: 80,
                sum_confirm_latency_ms: 200,
                cancelled_speculative_event_count: cancelled,
                confirmed_effect_count: effects.len() as u64,
                rollback_corrections_dropped: 0,
                confirmed_effects_dropped: 0,
                prediction_window_pause_count: 0,
                history_overflow_count: 0,
                ledger_stats: LedgerStats::default(),
                final_state_hash: Some("state-gold-10".to_string()),
                extended_final_state_hash: Some("ext-gold-10".to_string()),
                error: None,
            };

            let delivery_a = vec![
                FaultDeliveryEvent {
                    wall_ms: 170,
                    local_calc_tick: 5,
                    from_player: 1002,
                    action: "delayed".to_string(),
                    msg_kind: "input_batch".to_string(),
                    ticks: vec![5],
                    detail: "held".to_string(),
                },
                FaultDeliveryEvent {
                    wall_ms: 238,
                    local_calc_tick: 7,
                    from_player: 1002,
                    action: "released".to_string(),
                    msg_kind: "input_batch".to_string(),
                    ticks: vec![5, 6, 7],
                    detail: "released at local_calc=7".to_string(),
                },
            ];
            let corrections_a = vec![RollbackCorrectionRecord {
                rollback_index: 1,
                wall_ms: 240,
                restore_tick: 4,
                replay_from_tick: 5,
                replay_to_tick: 7,
                replayed_ticks: 3,
                duration_us: 900,
                pre_rollback_state_hash: "state-prov-7".to_string(),
                post_rollback_state_hash: "state-gold-7".to_string(),
                pre_rollback_extended_hash: "ext-prov-7".to_string(),
                post_rollback_extended_hash: "ext-gold-7".to_string(),
                pre_rollback_contact_ticks: 1,
                post_rollback_contact_ticks: 0,
                cancelled_speculative_events: vec![GameEffectRecord {
                    epoch: 1,
                    tick: 7,
                    source: 1001,
                    seq: 0,
                    effect: GameEffectKind::UnitContact {
                        peer_a: 1001,
                        peer_b: 1002,
                    },
                }],
            }];

            Self {
                rollback_tick,
                end_tick,
                ref_a: make_report("ref-a", 101, 1001, end_tick, 0, 0, 0),
                ref_b: make_report("ref-b", 102, 1002, end_tick, 0, 0, 0),
                ref_ticks_a,
                ref_ticks_b,
                ref_effects_a: effects.clone(),
                ref_effects_b: effects.clone(),
                peer_a: make_report("rb-a", 201, 1001, end_tick + 3, 1, 3, 1),
                peer_b: make_report("rb-b", 202, 1002, end_tick, 0, 0, 0),
                raw_ticks_a,
                raw_ticks_b,
                delivery_a,
                corrections_a,
                effects_a: effects.clone(),
                effects_b: effects,
            }
        }

        fn eval(&self, scenario_id: &str) -> Rollback01Evaluation {
            evaluate_rollback_01(&Rollback01VerificationInput {
                scenario_id,
                seed: 12345,
                tick_rate_hz: 30,
                input_delay_ticks: 1,
                prediction_window_ticks: 4,
                rollback_tick: self.rollback_tick,
                end_tick: self.end_tick,
                ref_a: &self.ref_a,
                ref_b: &self.ref_b,
                ref_ticks_a: &self.ref_ticks_a,
                ref_ticks_b: &self.ref_ticks_b,
                ref_effects_a: &self.ref_effects_a,
                ref_effects_b: &self.ref_effects_b,
                peer_a: &self.peer_a,
                peer_b: &self.peer_b,
                raw_ticks_a: &self.raw_ticks_a,
                raw_ticks_b: &self.raw_ticks_b,
                delivery_a: &self.delivery_a,
                corrections_a: &self.corrections_a,
                effects_a: &self.effects_a,
                effects_b: &self.effects_b,
            })
        }
    }

    #[test]
    fn rollback01_verifier_passes_valid_fixture_and_rejects_skipped_replay_with_matching_hashes() {
        let base = SyntheticRollback01Fixture::valid();
        let ok = base.eval("ROLLBACK-01");
        assert!(ok.normal_passed, "valid fixture must pass: {:?}", ok.all_failures);
        assert!(ok.replay_verified);
        assert!(ok.delivery_gated_after_t_plus_2);
        assert!(ok.inputs_and_orders_all_four_matched);

        // Remove `is_replay` flag on tick 6 while keeping EVERY final hash 100% identical to golden:
        // verifier MUST detect skipped/incomplete replay even when final hashes match!
        let mut skipped = SyntheticRollback01Fixture::valid();
        let idx = skipped
            .raw_ticks_a
            .iter()
            .position(|r| r.is_replay && r.gameplay_tick == 6)
            .unwrap();
        skipped.raw_ticks_a[idx].is_replay = false;
        let res = skipped.eval("ROLLBACK-01");
        assert!(!res.normal_passed, "skipped replay MUST fail even with matching hashes");
        assert!(!res.replay_verified);

        // Also reject when real `sim_unit_steps` / `sim_physics_steps` do not reflect replayed ticks!
        let mut fake_steps = SyntheticRollback01Fixture::valid();
        fake_steps.peer_a.sim_unit_steps = fake_steps.end_tick;
        fake_steps.peer_a.sim_physics_steps = fake_steps.end_tick;
        let res_steps = fake_steps.eval("ROLLBACK-01");
        assert!(!res_steps.normal_passed);
        assert!(!res_steps.replay_verified);
    }

    #[test]
    fn rollback01_repair_request_is_not_early_input_delivery() {
        let mut fixture = SyntheticRollback01Fixture::valid();
        let mut event = fixture.delivery_a[0].clone();
        event.action = "delivered".into();
        event.msg_kind = "input_nack".into();
        fixture.delivery_a.push(event);
        assert!(fixture.eval("ROLLBACK-01").normal_passed);
        fixture.delivery_a.last_mut().unwrap().msg_kind = "input_repair".into();
        assert!(!fixture.eval("ROLLBACK-01").delivery_gated_after_t_plus_2);
    }

    #[test]
    fn rollback01_verifier_rejects_early_delivery_and_four_journal_input_order_mismatches() {
        // Early delivery of tick T at local_calc = T+1 (before T+2): MUST FAIL!
        let mut early = SyntheticRollback01Fixture::valid();
        early.delivery_a[1].local_calc_tick = early.rollback_tick + 1;
        let res = early.eval("ROLLBACK-01");
        assert!(!res.normal_passed, "early delivery before T+2 MUST fail");
        assert!(!res.delivery_gated_after_t_plus_2);

        // `inputs_by_player` mismatch on Peer B at tick 3: MUST FAIL!
        let mut bad_inputs = SyntheticRollback01Fixture::valid();
        bad_inputs.raw_ticks_b[2]
            .inputs_by_player
            .get_mut(&1001)
            .unwrap()
            .held
            .forward = 1;
        let res_in = bad_inputs.eval("ROLLBACK-01");
        assert!(!res_in.normal_passed);
        assert!(!res_in.inputs_and_orders_all_four_matched);

        // `applied_orders` mismatch on Lockstep ref_b at tick 5: MUST FAIL!
        let mut bad_orders = SyntheticRollback01Fixture::valid();
        bad_orders.ref_ticks_b[4].applied_orders.clear();
        let res_ord = bad_orders.eval("ROLLBACK-01");
        assert!(!res_ord.normal_passed);
        assert!(!res_ord.lockstep_ref_valid);
    }

    #[test]
    fn rollback01_neg_verdict_is_structured_and_rejects_broken_runs_wrong_tick_and_corrupt_peer_b() {
        // Helper: inject genuine Peer A divergence at exact tick `diff_tick` with allowable
        // secondary contact/effect differences on Peer A.
        let make_corrupt_a = |diff_tick: u64| {
            let mut f = SyntheticRollback01Fixture::valid();
            for r in &mut f.raw_ticks_a {
                if r.gameplay_tick >= diff_tick
                    && (r.gameplay_tick < f.rollback_tick
                        || r.is_replay
                        || r.gameplay_tick > f.rollback_tick + 2)
                {
                    r.state_hash = format!("corrupt-state-{}", r.gameplay_tick);
                    r.extended_state_hash = format!("corrupt-ext-{}", r.gameplay_tick);
                    r.snapshot.players[1].position[0] += 0.12;
                }
            }
            // Secondary contact/effect difference on Peer A after corruption (allowed for NEG!).
            f.peer_a.unit_contact_ticks = 1;
            f.effects_a.pop();
            f
        };

        // 1. Genuine corruption of Peer A at exact tick T=5 -> NEG PASS!
        let valid_neg = make_corrupt_a(5);
        let eval_ok = valid_neg.eval("ROLLBACK-01-NEG");
        let (neg_pass, msg) = evaluate_rollback_01_neg(&eval_ok);
        assert!(neg_pass, "genuine NEG at exact tick T must pass: {msg}");

        // 2. Clean (uncorrupted) run -> NEG MUST FAIL!
        let clean = SyntheticRollback01Fixture::valid();
        let (neg_clean, _) = evaluate_rollback_01_neg(&clean.eval("ROLLBACK-01-NEG"));
        assert!(!neg_clean, "uncorrupted run must NOT pass NEG");

        // 3. Divergence at WRONG tick (T+1=6 or T-1=4) -> NEG MUST FAIL!
        let wrong_late = make_corrupt_a(6);
        let (neg_late, _) = evaluate_rollback_01_neg(&wrong_late.eval("ROLLBACK-01-NEG"));
        assert!(!neg_late, "divergence at T+1 must NOT pass NEG");
        let wrong_early = make_corrupt_a(4);
        let (neg_early, _) = evaluate_rollback_01_neg(&wrong_early.eval("ROLLBACK-01-NEG"));
        assert!(!neg_early, "divergence at T-1 must NOT pass NEG");

        // 4. Incomplete run / missing data -> NEG MUST FAIL even if first_diff == T!
        let mut incomplete = make_corrupt_a(5);
        incomplete.peer_a.confirmed_tick = Some(8);
        let (neg_inc, _) = evaluate_rollback_01_neg(&incomplete.eval("ROLLBACK-01-NEG"));
        assert!(!neg_inc, "incomplete run must NOT pass NEG");

        // 5. Broken/skipped rollback -> NEG MUST FAIL even if first_diff == T!
        let mut no_rb = make_corrupt_a(5);
        no_rb.peer_a.rollback_count = 0;
        let (neg_norb, _) = evaluate_rollback_01_neg(&no_rb.eval("ROLLBACK-01-NEG"));
        assert!(!neg_norb, "broken rollback must NOT pass NEG");

        // 6. Corrupted Peer B -> NEG MUST FAIL even if Peer A also diverged at T!
        let mut corrupt_b = make_corrupt_a(5);
        corrupt_b.raw_ticks_b[7].state_hash = "corrupt-b-8".to_string();
        let (neg_b, _) = evaluate_rollback_01_neg(&corrupt_b.eval("ROLLBACK-01-NEG"));
        assert!(!neg_b, "corrupted Peer B must NOT pass NEG");
    }

    #[test]
    fn validate_scenario_prediction_window_never_silently_overrides() {
        // ROLLBACK-01 / NEG must explicitly reject W < 3 instead of silently raising to 4!
        assert!(validate_rollback_scenario_window("ROLLBACK-01", 0).is_err());
        assert!(validate_rollback_scenario_window("ROLLBACK-01", 2).is_err());
        assert!(validate_rollback_scenario_window("ROLLBACK-01-NEG", 2).is_err());
        assert_eq!(validate_rollback_scenario_window("ROLLBACK-01", 3), Ok(3));
        assert_eq!(validate_rollback_scenario_window("ROLLBACK-01", 4), Ok(4));
        assert_eq!(validate_rollback_scenario_window("ROLLBACK-01", 8), Ok(8));

        // ROLLBACK-WINDOW / ROLLBACK-LOSS must reject W=0 and preserve W=1, 2, 4, 8 verbatim!
        assert!(validate_rollback_scenario_window("ROLLBACK-WINDOW", 0).is_err());
        assert!(validate_rollback_scenario_window("ROLLBACK-LOSS", 0).is_err());
        assert_eq!(validate_rollback_scenario_window("ROLLBACK-WINDOW", 2), Ok(2));
        assert_eq!(validate_rollback_scenario_window("ROLLBACK-LOSS", 2), Ok(2));
        assert_eq!(validate_rollback_scenario_window("ROLLBACK-WINDOW", 8), Ok(8));
    }
}
