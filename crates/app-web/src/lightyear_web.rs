//! Feature-gated (`net-lightyear`) Web WASM bindings exposing the real
//! [`sr2_networking::LightyearAvianSession`] (Lightyear 0.31 + Avian 3D 0.8 + dual-channel
//! Matchbox WebRTC) behind [`sr2_protocol::session::GameSession`].

use std::time::Duration;

use serde::{Deserialize, Serialize};
use sr2_networking::{LedgerStats, LightyearAvianSession, LightyearSessionConfig};
use sr2_protocol::MoveInput;
use sr2_protocol::session::{Command, GameEvent, GameSession, SyncMode};
use wasm_bindgen::prelude::*;

#[derive(Debug, Deserialize)]
#[serde(default)]
struct WebLightyearConfig {
    signaling_url: String,
    sync_mode: String,
    tick_rate_hz: u32,
    expected_peers: usize,
    input_delay_ticks: u16,
    prediction_window_ticks: u16,
    p2p_start_delay_ticks: u16,
    handshake_timeout_ms: u64,
    protocol_version_override: Option<u32>,
    room_seed_override: Option<u64>,
    player_id_override: Option<String>,
}

impl Default for WebLightyearConfig {
    fn default() -> Self {
        Self {
            signaling_url: sr2_protocol::DEFAULT_SIGNALING_URL.to_string(),
            sync_mode: "rollback".to_string(),
            tick_rate_hz: 15,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 8,
            p2p_start_delay_ticks: 10,
            handshake_timeout_ms: 12_000,
            protocol_version_override: None,
            room_seed_override: None,
            player_id_override: None,
        }
    }
}

#[derive(Debug, Serialize)]
struct ObservedPlayer {
    id: String,
    slot: usize,
    color_index: u8,
    position: [f32; 3],
    velocity: [f32; 3],
    yaw: f32,
    move_target: Option<[f32; 2]>,
}

#[derive(Debug, Serialize)]
struct ObservedSessionState {
    state: String,
    room_id: String,
    local_player_id: Option<String>,
    roster: Vec<String>,
    initial_state_hash: Option<String>,
    ch1_handshake_complete: bool,
    p2p_started: bool,
    p2p_start_tick: Option<u32>,
    epoch: Option<u64>,
    calculated_tick: Option<u64>,
    confirmed_tick: Option<u64>,
    peer_count: usize,
    signaling_status: String,
    signaling_error: Option<String>,
    last_error: Option<String>,
    unit_contact_ticks: u64,
    unit_contact_events: u64,
    last_contact_tick: Option<u64>,
    ch0_tx_packets: u64,
    ch0_rx_packets: u64,
    ch0_tx_bytes: u64,
    ch0_rx_bytes: u64,
    ch1_tx_messages: u64,
    ch1_rx_messages: u64,
    ch1_tx_bytes: u64,
    ch1_rx_bytes: u64,
    substep_count: u32,
    sim_unit_steps: u64,
    sim_physics_steps: u64,
    lockstep_paused: bool,
    lockstep_waiting_for_tick: Option<u64>,
    lockstep_pause_count: u64,
    lockstep_total_pause_ms: u64,
    lockstep_polls_while_paused: u64,
    lockstep_tick_records_dropped: u64,
    lockstep_pauses_dropped: u64,
    ledger_stats: LedgerStats,
    state_hash: Option<String>,
    players: Vec<ObservedPlayer>,
}

#[derive(Debug, Serialize)]
struct ObservedEvent {
    kind: &'static str,
    epoch: u64,
    tick: Option<u64>,
    player_id: Option<String>,
    order_id: Option<u64>,
}

fn parse_sync_mode(raw: &str) -> Result<SyncMode, JsValue> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "rollback" => Ok(SyncMode::Rollback),
        "lockstep" => Ok(SyncMode::Lockstep),
        other => Err(JsValue::from_str(&format!(
            "unsupported sync_mode '{other}' for net-lightyear (expected: rollback, lockstep)"
        ))),
    }
}

/// Real browser-side WASM handle to [`LightyearAvianSession`] (`GameSession`).
///
/// All networking, dual-channel Matchbox WebRTC transport, Lightyear P2P sync/prediction,
/// and Avian 3D physics run inside Rust/WASM — JS only drives the browser frame loop and
/// reads JSON telemetry snapshots.
#[wasm_bindgen]
pub struct WebLightyearSession {
    session: LightyearAvianSession,
}

#[wasm_bindgen]
impl WebLightyearSession {
    #[wasm_bindgen(constructor)]
    pub fn new(config_json: String) -> Result<WebLightyearSession, JsValue> {
        let cfg: WebLightyearConfig = if config_json.trim().is_empty() {
            WebLightyearConfig::default()
        } else {
            serde_json::from_str(&config_json).map_err(|err| {
                JsValue::from_str(&format!("Invalid WebLightyearConfig JSON: {err}"))
            })?
        };
        let sync_mode = parse_sync_mode(&cfg.sync_mode)?;
        let player_id_override = match cfg.player_id_override.as_deref() {
            Some(raw) if !raw.trim().is_empty() => Some(raw.trim().parse::<u64>().map_err(|e| {
                JsValue::from_str(&format!("Invalid player_id_override '{raw}': {e}"))
            })?),
            _ => None,
        };
        let session_config = LightyearSessionConfig {
            signaling_url: cfg.signaling_url,
            sync_mode,
            tick_rate_hz: cfg.tick_rate_hz,
            expected_peers: cfg.expected_peers,
            input_delay_ticks: cfg.input_delay_ticks,
            prediction_window_ticks: cfg.prediction_window_ticks,
            p2p_start_delay_ticks: cfg.p2p_start_delay_ticks,
            handshake_timeout: Duration::from_millis(cfg.handshake_timeout_ms),
            protocol_version_override: cfg.protocol_version_override,
            room_seed_override: cfg.room_seed_override,
            player_id_override,
            ..Default::default()
        };
        Ok(Self {
            session: LightyearAvianSession::new(session_config),
        })
    }

    pub fn join(&mut self, room: String) -> Result<(), JsValue> {
        self.session
            .join(&room)
            .map_err(|err| JsValue::from_str(&format!("{err:?}")))
    }

    pub fn poll(&mut self) -> Result<(), JsValue> {
        self.session
            .poll()
            .map_err(|err| JsValue::from_str(&format!("{err:?}")))
    }

    pub fn flush_transport(&mut self) {
        self.session.flush_transport();
    }

    pub fn advance_ms(&mut self, elapsed_ms: f64) -> Result<(), JsValue> {
        let clamped_ms = if elapsed_ms.is_finite() && elapsed_ms > 0.0 {
            elapsed_ms
        } else {
            0.0
        };
        self.session
            .advance(Duration::from_secs_f64(clamped_ms / 1000.0))
            .map_err(|err| JsValue::from_str(&format!("{err:?}")))
    }

    pub fn submit_move_order(&mut self, id: u32, target_x: f32, target_z: f32) -> Result<(), JsValue> {
        self.session
            .submit(Command::MoveOrder {
                id: u64::from(id),
                target: [target_x, target_z],
            })
            .map_err(|err| JsValue::from_str(&format!("{err:?}")))
    }

    pub fn submit_input(
        &mut self,
        forward: i8,
        strafe: i8,
        turn: i8,
        world_relative: bool,
    ) -> Result<(), JsValue> {
        self.session
            .submit(Command::Input(MoveInput {
                forward,
                strafe,
                turn,
                world_relative,
                aim_yaw_q: None,
            }))
            .map_err(|err| JsValue::from_str(&format!("{err:?}")))
    }

    pub fn drain_events_json(&mut self) -> String {
        let events: Vec<ObservedEvent> = self
            .session
            .drain_events()
            .into_iter()
            .map(|ev| match ev {
                GameEvent::OrderApplied {
                    epoch,
                    tick,
                    player,
                    id,
                } => ObservedEvent {
                    kind: "OrderApplied",
                    epoch,
                    tick: Some(tick),
                    player_id: Some(player.to_string()),
                    order_id: Some(id),
                },
            })
            .collect();
        serde_json::to_string(&events).unwrap_or_else(|_| "[]".to_string())
    }

    pub fn observe_json(&self) -> String {
        let diag = self.session.diagnostics();
        let progress = self.session.progress();
        let local_id = self.session.local_player_id().or(diag.local_player_id);
        let roster: Vec<String> = diag.roster.iter().map(|id| id.to_string()).collect();

        let players: Vec<ObservedPlayer> = self
            .session
            .snapshot()
            .map(|snap| {
                snap.players
                    .iter()
                    .enumerate()
                    .map(|(slot, p)| ObservedPlayer {
                        id: p.id.to_string(),
                        slot,
                        color_index: p.color_index,
                        position: p.position,
                        velocity: p.velocity,
                        yaw: p.yaw,
                        move_target: p.move_target,
                    })
                    .collect()
            })
            .unwrap_or_default();

        let observed = ObservedSessionState {
            state: format!("{:?}", self.session.state()),
            room_id: diag.room_id,
            local_player_id: local_id.map(|id| id.to_string()),
            roster,
            initial_state_hash: diag.initial_state_hash,
            ch1_handshake_complete: diag.ch1_handshake_complete,
            p2p_started: diag.p2p_started,
            p2p_start_tick: diag.p2p_start_tick,
            epoch: progress.map(|p| p.epoch),
            calculated_tick: progress.map(|p| p.calculated),
            confirmed_tick: progress.and_then(|p| p.confirmed),
            peer_count: diag.peer_count,
            signaling_status: format!("{:?}", diag.signaling_status),
            signaling_error: diag.signaling_error,
            last_error: diag.last_error,
            unit_contact_ticks: diag.collision_stats.unit_contact_ticks,
            unit_contact_events: diag.collision_stats.unit_contact_events,
            last_contact_tick: diag.collision_stats.last_contact_tick,
            ch0_tx_packets: diag.traffic.ch0_tx_packets,
            ch0_rx_packets: diag.traffic.ch0_rx_packets,
            ch0_tx_bytes: diag.traffic.ch0_tx_bytes,
            ch0_rx_bytes: diag.traffic.ch0_rx_bytes,
            ch1_tx_messages: diag.traffic.ch1_tx_messages,
            ch1_rx_messages: diag.traffic.ch1_rx_messages,
            ch1_tx_bytes: diag.traffic.ch1_tx_bytes,
            ch1_rx_bytes: diag.traffic.ch1_rx_bytes,
            substep_count: diag.substep_count,
            sim_unit_steps: diag.sim_unit_steps,
            sim_physics_steps: diag.sim_physics_steps,
            lockstep_paused: diag.lockstep_paused,
            lockstep_waiting_for_tick: diag.lockstep_waiting_for_tick,
            lockstep_pause_count: diag.lockstep_pause_count,
            lockstep_total_pause_ms: diag.lockstep_total_pause_ms,
            lockstep_polls_while_paused: diag.lockstep_polls_while_paused,
            lockstep_tick_records_dropped: diag.lockstep_tick_records_dropped,
            lockstep_pauses_dropped: diag.lockstep_pauses_dropped,
            ledger_stats: diag.ledger_stats,
            state_hash: diag.state_hash,
            players,
        };
        serde_json::to_string(&observed).unwrap_or_else(|_| "{}".to_string())
    }

    pub fn lockstep_tick_records_json(&self) -> String {
        serde_json::to_string(self.session.lockstep_tick_records())
            .unwrap_or_else(|_| "[]".to_string())
    }

    pub fn drain_lockstep_tick_records_json(&mut self) -> String {
        serde_json::to_string(&self.session.drain_lockstep_tick_records())
            .unwrap_or_else(|_| "[]".to_string())
    }

    pub fn lockstep_pauses_json(&self) -> String {
        serde_json::to_string(&self.session.lockstep_pauses()).unwrap_or_else(|_| "[]".to_string())
    }

    pub fn drain_lockstep_pauses_json(&mut self) -> String {
        serde_json::to_string(&self.session.drain_lockstep_pauses())
            .unwrap_or_else(|_| "[]".to_string())
    }

    pub fn leave(&mut self) {
        self.session.leave();
    }
}

/// Replays an `ArenaJournalSpec` JSON deterministically in browser WebAssembly using the exact
/// same `sr2_arena_avian` ECS + Avian 3D world as Native Linux (Phase 1.6 acceptance check).
#[wasm_bindgen]
pub fn replay_arena_avian_journal_json(journal_json: &str) -> Result<String, JsValue> {
    let spec: sr2_networking::ArenaJournalSpec = serde_json::from_str(journal_json)
        .map_err(|e| JsValue::from_str(&format!("invalid ArenaJournalSpec JSON: {e}")))?;
    spec.validate().map_err(|e| JsValue::from_str(&e))?;
    let result = sr2_networking::replay_arena_journal("wasm32-web", &spec);
    serde_json::to_string(&result)
        .map_err(|e| JsValue::from_str(&format!("serialize ArenaJournalReplayResult: {e}")))
}
