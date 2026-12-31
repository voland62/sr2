use std::collections::BTreeMap;
use std::io::{self, BufRead, BufWriter, Write};
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sr2_networking::{ArenaNetSession, HashCheckResolution, NetTrafficStats, SessionEvent};
use sr2_protocol::{
    ArenaSnapshot, DEFAULT_ROOM_ID, DEFAULT_SIGNALING_URL, MoveInput, NetConnectionState, PlayerId,
    SignalingStatus, SyncDiagnostics, SyncStatus,
};

use crate::bot::DEFAULT_TICK_RATE_HZ;

/// Wire protocol version for JSONL stdin/stdout control between orchestrator and `peer`.
pub const PEER_PROTOCOL_VERSION: u32 = 1;
const DEFAULT_POLL_MS: u64 = 15;
const MAX_FRAME_DT: f32 = 0.1;

/// Request envelope read as a single JSON line from `stdin`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerRequest {
    pub version: u32,
    pub req_id: u64,
    #[serde(flatten)]
    pub command: PeerCommand,
}

/// Supported control commands for `sr2-p2p-harness peer` (Task 1.5.2).
///
/// Contract notes:
/// - `join` / `leave`: ack confirms command acceptance immediately; network readiness is reported
///   via asynchronous `local_assigned` / `peer_connected` / `peer_disconnected` events.
/// - `stop`: zeroes manual `MoveInput` (matching releasing movement keys in the client). It does
///   NOT cancel an active RTS `move_target`, because `ArenaSim::set_player_input` only cancels a
///   move target on non-zero manual input (or arrival). Use non-zero `input` to cancel an RTS order.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum PeerCommand {
    Join {
        room: String,
        signaling: String,
    },
    Leave,
    Input {
        input: MoveInput,
    },
    MoveTo {
        x: f32,
        z: f32,
    },
    Stop {
        #[serde(default = "default_true")]
        world_relative: bool,
    },
    Snapshot,
    Status,
    Metrics,
    Pause,
    Resume,
    /// Test-only fault injection (rejected unless `--allow-fault-injection` is passed).
    InjectPositionDelta {
        target_player: PlayerId,
        dx: f32,
        dz: f32,
    },
    Shutdown,
}

fn default_true() -> bool {
    true
}

/// Serializable mirror of [`HashCheckResolution`] for JSONL artifacts and peer streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerHashResolution {
    MatchedEqual,
    MatchedDiverged,
    QueuedEarly,
    Duplicate,
    ExpiredOutOfWindow,
    IgnoredWrongHost,
    IgnoredStaleEpoch,
    IgnoredSelf,
}

impl From<HashCheckResolution> for PeerHashResolution {
    fn from(value: HashCheckResolution) -> Self {
        match value {
            HashCheckResolution::MatchedEqual => Self::MatchedEqual,
            HashCheckResolution::MatchedDiverged => Self::MatchedDiverged,
            HashCheckResolution::QueuedEarly => Self::QueuedEarly,
            HashCheckResolution::Duplicate => Self::Duplicate,
            HashCheckResolution::ExpiredOutOfWindow => Self::ExpiredOutOfWindow,
            HashCheckResolution::IgnoredWrongHost => Self::IgnoredWrongHost,
            HashCheckResolution::IgnoredStaleEpoch => Self::IgnoredStaleEpoch,
            HashCheckResolution::IgnoredSelf => Self::IgnoredSelf,
        }
    }
}

/// Synchronous acknowledgment emitted on `stdout` for each `PeerRequest`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerResponse {
    pub version: u32,
    pub req_id: u64,
    pub ok: bool,
    pub tick: u64,
    pub wall_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<PeerResponsePayload>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "payload_type", rename_all = "snake_case")]
pub enum PeerResponsePayload {
    Snapshot {
        snapshot: ArenaSnapshot,
        state_hash: String,
    },
    Status(PeerStatusSnapshot),
    Metrics(PeerMetricsSnapshot),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerStatusSnapshot {
    pub peer_name: String,
    pub pid: u32,
    pub paused: bool,
    pub room_id: String,
    pub signaling_url: String,
    pub net_state: NetConnectionState,
    pub net_error: Option<String>,
    #[serde(default)]
    pub signaling_status: SignalingStatus,
    #[serde(default)]
    pub signaling_error: Option<String>,
    pub local_peer_id: Option<String>,
    pub local_player_id: Option<PlayerId>,
    pub host_player_id: Option<PlayerId>,
    pub is_host: bool,
    pub peer_count: usize,
    pub connected_peers: Vec<(String, PlayerId)>,
    pub tick: u64,
    pub tick_rate_hz: u32,
    pub sync_ok: bool,
    pub sync_status: SyncStatus,
    pub sync_diagnostics: SyncDiagnostics,
    pub synced_from_host: bool,
    pub state_hash: String,
    pub player_count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PeerTrafficRecord {
    pub tx_messages: u64,
    pub rx_messages: u64,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerMetricsSnapshot {
    pub tick: u64,
    pub ticks_executed: u64,
    pub wall_ms: u64,
    pub paused: bool,
    pub traffic_layer: String,
    pub tx_messages: u64,
    pub rx_messages: u64,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub per_peer_traffic: BTreeMap<PlayerId, PeerTrafficRecord>,
    pub sync_diagnostics: SyncDiagnostics,
    pub rss_kb: Option<u64>,
}

/// Asynchronous observational events streamed as JSONL on `stdout`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum PeerEvent {
    Ready {
        peer_name: String,
        pid: u32,
        tick_rate_hz: u32,
        wall_ms: u64,
    },
    TickSnapshot {
        wall_ms: u64,
        room_id: String,
        local_peer_id: Option<String>,
        local_player_id: Option<PlayerId>,
        host_player_id: Option<PlayerId>,
        is_host: bool,
        net_state: NetConnectionState,
        #[serde(default)]
        signaling_status: SignalingStatus,
        #[serde(default)]
        signaling_error: Option<String>,
        peer_count: usize,
        connected_player_ids: Vec<PlayerId>,
        sync_ok: bool,
        sync_status: SyncStatus,
        sync_diagnostics: SyncDiagnostics,
        synced_from_host: bool,
        state_hash: String,
        snapshot: ArenaSnapshot,
    },
    LocalAssigned {
        wall_ms: u64,
        tick: u64,
        peer_id: Option<String>,
        player_id: PlayerId,
    },
    PeerConnected {
        wall_ms: u64,
        tick: u64,
        peer_id: String,
        player_id: PlayerId,
    },
    PeerDisconnected {
        wall_ms: u64,
        tick: u64,
        peer_id: String,
        player_id: PlayerId,
    },
    RoomStateSyncSent {
        wall_ms: u64,
        tick: u64,
        target_player: PlayerId,
        snapshot_tick: u64,
        player_count: usize,
    },
    RoomStateSyncApplied {
        wall_ms: u64,
        tick: u64,
        from_player: PlayerId,
        snapshot_tick: u64,
        prev_local_tick: u64,
        player_count: usize,
    },
    MoveOrderReceived {
        wall_ms: u64,
        tick: u64,
        from_player: PlayerId,
        player_id: PlayerId,
        target: [f32; 2],
    },
    PlayerLeftReceived {
        wall_ms: u64,
        tick: u64,
        player_id: PlayerId,
    },
    StateHashCheckSent {
        wall_ms: u64,
        tick: u64,
        check_tick: u64,
        state_hash: String,
    },
    StateHashCheckReceived {
        wall_ms: u64,
        tick: u64,
        from_player: PlayerId,
        remote_tick: u64,
        local_tick: u64,
        remote_hash: String,
        local_hash_if_matched: Option<String>,
        resolution: PeerHashResolution,
        status_after: SyncStatus,
    },
    StateHashCheckResolved {
        wall_ms: u64,
        tick: u64,
        from_player: PlayerId,
        remote_tick: u64,
        local_tick: u64,
        remote_hash: String,
        local_hash_if_matched: Option<String>,
        resolution: PeerHashResolution,
        status_after: SyncStatus,
    },
    HostChanged {
        wall_ms: u64,
        tick: u64,
        previous: Option<PlayerId>,
        current: Option<PlayerId>,
    },
    SignalingStatusChanged {
        wall_ms: u64,
        tick: u64,
        status: SignalingStatus,
        error: Option<String>,
    },
    NetError {
        wall_ms: u64,
        tick: u64,
        error: String,
    },
}

/// Top-level JSONL line emitted by `peer` on `stdout`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PeerStdoutLine {
    Response(PeerResponse),
    Event(PeerEvent),
}

pub fn session_event_to_peer_event(ev: SessionEvent, wall_ms: u64, tick: u64) -> PeerEvent {
    match ev {
        SessionEvent::LocalAssigned { peer_id, player_id } => PeerEvent::LocalAssigned {
            wall_ms,
            tick,
            peer_id: peer_id.map(|p| p.0.to_string()),
            player_id,
        },
        SessionEvent::PeerConnected { peer_id, player_id } => PeerEvent::PeerConnected {
            wall_ms,
            tick,
            peer_id: peer_id.0.to_string(),
            player_id,
        },
        SessionEvent::PeerDisconnected { peer_id, player_id } => PeerEvent::PeerDisconnected {
            wall_ms,
            tick,
            peer_id: peer_id.0.to_string(),
            player_id,
        },
        SessionEvent::RoomStateSyncSent {
            target_player,
            tick: snapshot_tick,
            player_count,
        } => PeerEvent::RoomStateSyncSent {
            wall_ms,
            tick,
            target_player,
            snapshot_tick,
            player_count,
        },
        SessionEvent::RoomStateSyncApplied {
            from_player,
            snapshot_tick,
            prev_local_tick,
            player_count,
        } => PeerEvent::RoomStateSyncApplied {
            wall_ms,
            tick,
            from_player,
            snapshot_tick,
            prev_local_tick,
            player_count,
        },
        SessionEvent::MoveOrderReceived {
            from_player,
            player_id,
            target,
        } => PeerEvent::MoveOrderReceived {
            wall_ms,
            tick,
            from_player,
            player_id,
            target,
        },
        SessionEvent::PlayerLeftReceived { player_id } => PeerEvent::PlayerLeftReceived {
            wall_ms,
            tick,
            player_id,
        },
        SessionEvent::StateHashCheckSent {
            tick: check_tick,
            state_hash,
        } => PeerEvent::StateHashCheckSent {
            wall_ms,
            tick,
            check_tick,
            state_hash,
        },
        SessionEvent::StateHashCheckReceived {
            from_player,
            remote_tick,
            local_tick,
            remote_hash,
            local_hash_if_matched,
            resolution,
            status_after,
        } => PeerEvent::StateHashCheckReceived {
            wall_ms,
            tick,
            from_player,
            remote_tick,
            local_tick,
            remote_hash,
            local_hash_if_matched,
            resolution: resolution.into(),
            status_after,
        },
        SessionEvent::StateHashCheckResolved {
            from_player,
            remote_tick,
            local_tick,
            remote_hash,
            local_hash_if_matched,
            resolution,
            status_after,
        } => PeerEvent::StateHashCheckResolved {
            wall_ms,
            tick,
            from_player,
            remote_tick,
            local_tick,
            remote_hash,
            local_hash_if_matched,
            resolution: resolution.into(),
            status_after,
        },
        SessionEvent::HostChanged { previous, current } => PeerEvent::HostChanged {
            wall_ms,
            tick,
            previous,
            current,
        },
        SessionEvent::SignalingStatusChanged { status, error } => {
            PeerEvent::SignalingStatusChanged {
                wall_ms,
                tick,
                status,
                error,
            }
        }
        SessionEvent::NetError(error) => PeerEvent::NetError {
            wall_ms,
            tick,
            error,
        },
    }
}

pub fn build_tick_snapshot_event(session: &ArenaNetSession, wall_ms: u64) -> PeerEvent {
    let connected_player_ids = session
        .connected_peers()
        .into_iter()
        .map(|(_, pid)| pid)
        .collect();
    PeerEvent::TickSnapshot {
        wall_ms,
        room_id: session.room_id().to_string(),
        local_peer_id: session.local_peer_id().map(|p| p.0.to_string()),
        local_player_id: session.local_player_id(),
        host_player_id: session.host_player_id(),
        is_host: session.is_host(),
        net_state: session.net_state(),
        signaling_status: session.signaling_status(),
        signaling_error: session.signaling_error().map(str::to_string),
        peer_count: session.peer_count(),
        connected_player_ids,
        sync_ok: session.sync_ok(),
        sync_status: session.sync_status(),
        sync_diagnostics: session.sync_diagnostics(),
        synced_from_host: session.synced_from_host(),
        state_hash: session.sim().state_hash_hex(),
        snapshot: session.sim().to_snapshot(),
    }
}

pub fn build_status_snapshot(
    peer_name: &str,
    paused: bool,
    session: &ArenaNetSession,
) -> PeerStatusSnapshot {
    let connected_peers = session
        .connected_peers()
        .into_iter()
        .map(|(peer, player)| (peer.0.to_string(), player))
        .collect();
    PeerStatusSnapshot {
        peer_name: peer_name.to_string(),
        pid: std::process::id(),
        paused,
        room_id: session.room_id().to_string(),
        signaling_url: session.signaling_url().to_string(),
        net_state: session.net_state(),
        net_error: session.net_error().map(str::to_string),
        signaling_status: session.signaling_status(),
        signaling_error: session.signaling_error().map(str::to_string),
        local_peer_id: session.local_peer_id().map(|p| p.0.to_string()),
        local_player_id: session.local_player_id(),
        host_player_id: session.host_player_id(),
        is_host: session.is_host(),
        peer_count: session.peer_count(),
        connected_peers,
        tick: session.sim().tick,
        tick_rate_hz: session.sim().tick_rate_hz,
        sync_ok: session.sync_ok(),
        sync_status: session.sync_status(),
        sync_diagnostics: session.sync_diagnostics(),
        synced_from_host: session.synced_from_host(),
        state_hash: session.sim().state_hash_hex(),
        player_count: session.players().len(),
    }
}

pub fn build_metrics_snapshot(
    session: &ArenaNetSession,
    ticks_executed: u64,
    wall_ms: u64,
    paused: bool,
) -> PeerMetricsSnapshot {
    let traffic = session
        .traffic_stats()
        .cloned()
        .unwrap_or_else(NetTrafficStats::default);
    let per_peer_traffic = traffic
        .per_peer
        .into_iter()
        .map(|(pid, st)| {
            (
                pid,
                PeerTrafficRecord {
                    tx_messages: st.tx_messages,
                    rx_messages: st.rx_messages,
                    tx_bytes: st.tx_bytes,
                    rx_bytes: st.rx_bytes,
                },
            )
        })
        .collect();
    PeerMetricsSnapshot {
        tick: session.sim().tick,
        ticks_executed,
        wall_ms,
        paused,
        traffic_layer: "application_json_payload".to_string(),
        tx_messages: traffic.tx_messages,
        rx_messages: traffic.rx_messages,
        tx_bytes: traffic.tx_bytes,
        rx_bytes: traffic.rx_bytes,
        per_peer_traffic,
        sync_diagnostics: session.sync_diagnostics(),
        rss_kb: read_self_rss_kb(),
    }
}

/// Reads Linux `/proc/self/status` `VmRSS` in KiB when available.
pub fn read_self_rss_kb() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let token = rest.split_whitespace().next()?;
            return token.parse::<u64>().ok();
        }
    }
    None
}

enum StdinMsg {
    Line(String),
    Eof,
}

fn emit_line(out: &mut BufWriter<io::StdoutLock<'_>>, line: &PeerStdoutLine) -> io::Result<()> {
    serde_json::to_writer(&mut *out, line)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    out.write_all(b"\n")?;
    out.flush()
}

pub fn run_peer(args: &[String]) -> ExitCode {
    let mut peer_name = String::from("peer");
    let mut tick_rate_hz = DEFAULT_TICK_RATE_HZ;
    let mut poll_ms = DEFAULT_POLL_MS;
    let mut allow_fault_injection = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--name" => {
                i += 1;
                if let Some(val) = args.get(i) {
                    peer_name = val.clone();
                } else {
                    eprintln!("Missing value for --name");
                    return ExitCode::FAILURE;
                }
            }
            "--tick-rate" => {
                i += 1;
                if let Some(val) = args.get(i) {
                    match val.parse::<u32>() {
                        Ok(hz) if hz > 0 => tick_rate_hz = hz,
                        _ => {
                            eprintln!("Invalid --tick-rate: {val}");
                            return ExitCode::FAILURE;
                        }
                    }
                } else {
                    eprintln!("Missing value for --tick-rate");
                    return ExitCode::FAILURE;
                }
            }
            "--poll-ms" => {
                i += 1;
                if let Some(val) = args.get(i) {
                    match val.parse::<u64>() {
                        Ok(ms) if ms > 0 => poll_ms = ms,
                        _ => {
                            eprintln!("Invalid --poll-ms: {val}");
                            return ExitCode::FAILURE;
                        }
                    }
                } else {
                    eprintln!("Missing value for --poll-ms");
                    return ExitCode::FAILURE;
                }
            }
            "--allow-fault-injection" => {
                allow_fault_injection = true;
            }
            "-h" | "--help" => {
                print_peer_usage();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("Unknown peer argument: {other}");
                print_peer_usage();
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    let (cmd_tx, cmd_rx) = mpsc::channel::<StdinMsg>();
    thread::Builder::new()
        .name(format!("peer-stdin-{peer_name}"))
        .spawn(move || {
            let stdin = io::stdin();
            let locked = stdin.lock();
            for line in locked.lines() {
                match line {
                    Ok(text) => {
                        if cmd_tx.send(StdinMsg::Line(text)).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = cmd_tx.send(StdinMsg::Eof);
        })
        .expect("spawn peer stdin reader thread");

    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    let start = Instant::now();
    let mut last_step = Instant::now();
    let poll_interval = Duration::from_millis(poll_ms);

    let mut session =
        ArenaNetSession::new_solo(tick_rate_hz, DEFAULT_ROOM_ID, DEFAULT_SIGNALING_URL);
    let mut current_input = MoveInput {
        world_relative: true,
        ..MoveInput::default()
    };
    let mut paused = false;
    let mut ticks_executed = 0u64;

    let ready = PeerStdoutLine::Event(PeerEvent::Ready {
        peer_name: peer_name.clone(),
        pid: std::process::id(),
        tick_rate_hz,
        wall_ms: start.elapsed().as_millis() as u64,
    });
    if emit_line(&mut out, &ready).is_err() {
        return ExitCode::FAILURE;
    }

    let mut should_exit = false;

    while !should_exit {
        // 1. Drain all queued JSONL commands without blocking.
        loop {
            match cmd_rx.try_recv() {
                Ok(StdinMsg::Line(raw)) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let wall_ms = start.elapsed().as_millis() as u64;
                    let req: PeerRequest = match serde_json::from_str(trimmed) {
                        Ok(req) => req,
                        Err(err) => {
                            eprintln!("[peer:{peer_name}] invalid JSONL request: {err}");
                            let resp = PeerStdoutLine::Response(PeerResponse {
                                version: PEER_PROTOCOL_VERSION,
                                req_id: 0,
                                ok: false,
                                tick: session.sim().tick,
                                wall_ms,
                                error: Some(format!("malformed request: {err}")),
                                payload: None,
                            });
                            if emit_line(&mut out, &resp).is_err() {
                                return ExitCode::FAILURE;
                            }
                            continue;
                        }
                    };

                    if req.version != PEER_PROTOCOL_VERSION {
                        let resp = PeerStdoutLine::Response(PeerResponse {
                            version: PEER_PROTOCOL_VERSION,
                            req_id: req.req_id,
                            ok: false,
                            tick: session.sim().tick,
                            wall_ms,
                            error: Some(format!(
                                "unsupported protocol version {} (expected {PEER_PROTOCOL_VERSION})",
                                req.version
                            )),
                            payload: None,
                        });
                        if emit_line(&mut out, &resp).is_err() {
                            return ExitCode::FAILURE;
                        }
                        continue;
                    }

                    let mut payload = None;
                    let mut cmd_error: Option<String> = None;
                    match req.command {
                        PeerCommand::Join { room, signaling } => {
                            current_input = MoveInput {
                                world_relative: true,
                                ..MoveInput::default()
                            };
                            session.join_room(room, signaling);
                            last_step = Instant::now();
                        }
                        PeerCommand::Leave => {
                            current_input = MoveInput {
                                world_relative: true,
                                ..MoveInput::default()
                            };
                            session.leave_room();
                        }
                        PeerCommand::Input { input } => {
                            current_input = input;
                            session.set_local_input(current_input, 0.0);
                        }
                        PeerCommand::MoveTo { x, z } => {
                            current_input = MoveInput {
                                world_relative: true,
                                ..MoveInput::default()
                            };
                            session.issue_local_move_order(x, z);
                        }
                        PeerCommand::Stop { world_relative } => {
                            current_input = MoveInput {
                                forward: 0,
                                strafe: 0,
                                turn: 0,
                                world_relative,
                                aim_yaw_q: None,
                            };
                            session.set_local_input(current_input, 0.0);
                        }
                        PeerCommand::Snapshot => {
                            payload = Some(PeerResponsePayload::Snapshot {
                                snapshot: session.sim().to_snapshot(),
                                state_hash: session.sim().state_hash_hex(),
                            });
                        }
                        PeerCommand::Status => {
                            payload = Some(PeerResponsePayload::Status(build_status_snapshot(
                                &peer_name, paused, &session,
                            )));
                        }
                        PeerCommand::Metrics => {
                            payload = Some(PeerResponsePayload::Metrics(build_metrics_snapshot(
                                &session,
                                ticks_executed,
                                wall_ms,
                                paused,
                            )));
                        }
                        PeerCommand::Pause => {
                            paused = true;
                        }
                        PeerCommand::Resume => {
                            paused = false;
                            last_step = Instant::now();
                        }
                        PeerCommand::InjectPositionDelta {
                            target_player,
                            dx,
                            dz,
                        } => {
                            if !allow_fault_injection {
                                cmd_error = Some(
                                    "fault injection disabled (pass --allow-fault-injection)"
                                        .to_string(),
                                );
                            } else if !session.test_inject_position_delta(target_player, dx, dz) {
                                cmd_error = Some(format!(
                                    "target player {target_player} not found for fault injection"
                                ));
                            }
                        }
                        PeerCommand::Shutdown => {
                            should_exit = true;
                        }
                    }

                    let resp = PeerStdoutLine::Response(PeerResponse {
                        version: PEER_PROTOCOL_VERSION,
                        req_id: req.req_id,
                        ok: cmd_error.is_none(),
                        tick: session.sim().tick,
                        wall_ms: start.elapsed().as_millis() as u64,
                        error: cmd_error,
                        payload,
                    });
                    if emit_line(&mut out, &resp).is_err() {
                        return ExitCode::FAILURE;
                    }
                    if should_exit {
                        break;
                    }
                }
                Ok(StdinMsg::Eof) => {
                    should_exit = true;
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    should_exit = true;
                    break;
                }
            }
        }

        if should_exit {
            break;
        }

        // 2. Step network & fixed-timestep simulation unless paused.
        let now = Instant::now();
        let dt = now.duration_since(last_step).as_secs_f32().min(MAX_FRAME_DT);
        last_step = now;

        if !paused {
            let (_, events) = session.poll_network_observed();
            let wall_ms = start.elapsed().as_millis() as u64;
            let tick = session.sim().tick;
            for ev in events {
                let peer_ev = session_event_to_peer_event(ev, wall_ms, tick);
                if emit_line(&mut out, &PeerStdoutLine::Event(peer_ev)).is_err() {
                    return ExitCode::FAILURE;
                }
            }

            session.set_local_input(current_input, dt);

            let mut tick_events: Vec<PeerEvent> = Vec::new();
            session.step_fixed_observed(dt, MAX_FRAME_DT, |sess, step_evs| {
                ticks_executed += 1;
                let w_ms = start.elapsed().as_millis() as u64;
                for ev in step_evs {
                    tick_events.push(session_event_to_peer_event(ev, w_ms, sess.sim().tick));
                }
                tick_events.push(build_tick_snapshot_event(sess, w_ms));
            });

            for ev in tick_events {
                if emit_line(&mut out, &PeerStdoutLine::Event(ev)).is_err() {
                    return ExitCode::FAILURE;
                }
            }
        }

        thread::sleep(poll_interval);
    }

    ExitCode::SUCCESS
}

pub fn print_peer_usage() {
    println!("  sr2-p2p-harness peer [--name <label>] [--tick-rate <hz>] [--poll-ms <ms>]");
    println!("      Controlled headless peer communicating over JSON Lines (stdin/stdout).");
    println!("      Protocol v{PEER_PROTOCOL_VERSION}; diagnostics go to stderr.");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_jsonl_commands_roundtrip() {
        let commands = [
            PeerCommand::Join {
                room: "arena-test".to_string(),
                signaling: DEFAULT_SIGNALING_URL.to_string(),
            },
            PeerCommand::Leave,
            PeerCommand::Input {
                input: MoveInput {
                    forward: 1,
                    strafe: -1,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
            },
            PeerCommand::MoveTo { x: 4.5, z: -3.25 },
            PeerCommand::Stop {
                world_relative: true,
            },
            PeerCommand::Snapshot,
            PeerCommand::Status,
            PeerCommand::Metrics,
            PeerCommand::Pause,
            PeerCommand::Resume,
            PeerCommand::Shutdown,
        ];

        for (idx, cmd) in commands.into_iter().enumerate() {
            let req = PeerRequest {
                version: PEER_PROTOCOL_VERSION,
                req_id: idx as u64 + 1,
                command: cmd,
            };
            let line = serde_json::to_string(&req).expect("serialize PeerRequest");
            assert!(!line.contains('\n'), "JSONL line must not contain newline");
            let decoded: PeerRequest = serde_json::from_str(&line).expect("deserialize PeerRequest");
            assert_eq!(decoded.version, PEER_PROTOCOL_VERSION);
            assert_eq!(decoded.req_id, req.req_id);
        }
    }
}
