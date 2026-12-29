use std::time::Duration;

use serde::{Deserialize, Serialize};
use sr2_protocol::session::{SessionError, SyncMode};
use sr2_protocol::{DEFAULT_SIGNALING_URL, PlayerId, fnv1a_64};

#[cfg(any(test, feature = "test-hooks"))]
use super::fault_injector::TransportFaultConfig;
use super::ledger::{
    DEFAULT_LEDGER_HISTORY_WINDOW, DEFAULT_PAUSE_RECORD_CAP, DEFAULT_TICK_RECORD_RING_CAP,
    LOCKSTEP_INPUT_REDUNDANCY,
};

/// Wire protocol version for SR2's `ch1` pre-game control handshake.
pub const SR2_LIGHTYEAR_PROTOCOL_VERSION: u32 = 1;

/// Transport/networking provider identifier negotiated on `ch1`.
pub const LIGHTYEAR_PROVIDER_NAME: &str = "lightyear";

/// Serializable mirror of `sr2_protocol::session::SyncMode` for `ch1` handshake messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WireSyncMode {
    StateSync,
    Lockstep,
    Rollback,
}

impl From<SyncMode> for WireSyncMode {
    fn from(value: SyncMode) -> Self {
        match value {
            SyncMode::StateSync => Self::StateSync,
            SyncMode::Lockstep => Self::Lockstep,
            SyncMode::Rollback => Self::Rollback,
        }
    }
}

impl From<WireSyncMode> for SyncMode {
    fn from(value: WireSyncMode) -> Self {
        match value {
            WireSyncMode::StateSync => Self::StateSync,
            WireSyncMode::Lockstep => Self::Lockstep,
            WireSyncMode::Rollback => Self::Rollback,
        }
    }
}

/// Configuration for [`crate::lightyear_session::LightyearAvianSession`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LightyearSessionConfig {
    pub signaling_url: String,
    pub sync_mode: SyncMode,
    pub tick_rate_hz: u32,
    pub expected_peers: usize,
    pub input_delay_ticks: u16,
    pub prediction_window_ticks: u16,
    /// Optional explicit room seed override (defaults to `fnv1a_64(room.as_bytes())`).
    pub room_seed_override: Option<u64>,
    /// Optional explicit stable gameplay `PlayerId` override (decouples comparative tests
    /// from random Matchbox transport UUIDs while keeping `ch1` duplicate detection active).
    pub player_id_override: Option<PlayerId>,
    /// Optional explicit protocol version override (used by negative compatibility tests).
    pub protocol_version_override: Option<u32>,
    /// Lead ticks added by `P2PSession` when choosing a shared future start tick.
    pub p2p_start_delay_ticks: u16,
    /// Timeout waiting for all peers to finish `ch1` handshake + `P2PStarted`.
    pub handshake_timeout: Duration,
    /// Bounded sliding history window (in confirmed & executed ticks) retained per player
    /// inside `ContiguousInputLedger` for late NACK recovery.
    pub lockstep_history_window: usize,
    /// Bounded live ring capacity for `LockstepTickRecord` entries before oldest records
    /// are evicted (consumers drain continuously so 0 ticks are lost).
    pub lockstep_tick_record_cap: usize,
    /// Bounded live ring capacity for `LockstepPauseRecord` entries.
    pub lockstep_pause_record_cap: usize,
    /// Opt-in, test-only `ch0` delivery fault injector (compiled only under `test` or `test-hooks`).
    #[cfg(any(test, feature = "test-hooks"))]
    pub test_fault_injector: Option<TransportFaultConfig>,
}

impl Default for LightyearSessionConfig {
    fn default() -> Self {
        Self {
            signaling_url: DEFAULT_SIGNALING_URL.to_string(),
            sync_mode: SyncMode::Rollback,
            tick_rate_hz: 15,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 8,
            room_seed_override: None,
            player_id_override: None,
            protocol_version_override: None,
            p2p_start_delay_ticks: 12,
            handshake_timeout: Duration::from_secs(12),
            lockstep_history_window: DEFAULT_LEDGER_HISTORY_WINDOW,
            lockstep_tick_record_cap: DEFAULT_TICK_RECORD_RING_CAP,
            lockstep_pause_record_cap: DEFAULT_PAUSE_RECORD_CAP,
            #[cfg(any(test, feature = "test-hooks"))]
            test_fault_injector: None,
        }
    }
}

impl LightyearSessionConfig {
    /// Validates configuration before starting any network I/O or session negotiation.
    pub fn validate(&self) -> Result<(), SessionError> {
        if self.sync_mode == SyncMode::StateSync {
            return Err(SessionError::Rejected(
                "lightyear provider does not support sync mode 'state-sync' (use 'rollback' or 'lockstep')"
                    .to_string(),
            ));
        }
        if self.sync_mode == SyncMode::Lockstep && self.prediction_window_ticks != 0 {
            return Err(SessionError::Rejected(format!(
                "lightyear lockstep mode requires prediction_window_ticks == 0, got {}",
                self.prediction_window_ticks
            )));
        }
        if self.sync_mode == SyncMode::Rollback && self.prediction_window_ticks == 0 {
            return Err(SessionError::Rejected(
                "lightyear rollback mode requires prediction_window_ticks >= 1, got 0".to_string(),
            ));
        }
        if self.expected_peers < 2 {
            return Err(SessionError::Rejected(format!(
                "lightyear P2P session requires expected_peers >= 2, got {}",
                self.expected_peers
            )));
        }
        if self.tick_rate_hz == 0 || self.tick_rate_hz > 240 {
            return Err(SessionError::Rejected(format!(
                "tick_rate_hz must be in 1..=240, got {}",
                self.tick_rate_hz
            )));
        }
        if self.signaling_url.trim().is_empty() {
            return Err(SessionError::Rejected(
                "signaling_url must not be empty".to_string(),
            ));
        }
        if self.player_id_override == Some(0) {
            return Err(SessionError::Rejected(
                "player_id_override must be non-zero".to_string(),
            ));
        }
        if self.lockstep_history_window < LOCKSTEP_INPUT_REDUNDANCY {
            return Err(SessionError::Rejected(format!(
                "lockstep_history_window must be >= {} (LOCKSTEP_INPUT_REDUNDANCY), got {}",
                LOCKSTEP_INPUT_REDUNDANCY, self.lockstep_history_window
            )));
        }
        if self.lockstep_tick_record_cap == 0 {
            return Err(SessionError::Rejected(
                "lockstep_tick_record_cap must be >= 1".to_string(),
            ));
        }
        if self.lockstep_pause_record_cap == 0 {
            return Err(SessionError::Rejected(
                "lockstep_pause_record_cap must be >= 1".to_string(),
            ));
        }
        Ok(())
    }

    pub fn effective_protocol_version(&self) -> u32 {
        self.protocol_version_override
            .unwrap_or(SR2_LIGHTYEAR_PROTOCOL_VERSION)
    }

    pub fn effective_room_seed(&self, room: &str) -> u64 {
        self.room_seed_override
            .unwrap_or_else(|| fnv1a_64(room.trim().as_bytes()))
    }

    pub fn build_handshake(&self, room: &str, player_id: PlayerId) -> ControlHandshake {
        ControlHandshake {
            protocol_version: self.effective_protocol_version(),
            provider: LIGHTYEAR_PROVIDER_NAME.to_string(),
            sync_mode: self.sync_mode.into(),
            tick_rate_hz: self.tick_rate_hz,
            input_delay_ticks: self.input_delay_ticks,
            prediction_window_ticks: self.prediction_window_ticks,
            room_seed: self.effective_room_seed(room),
            expected_peers: self.expected_peers,
            player_id,
        }
    }
}

/// Pre-game session parameters exchanged on Matchbox `ch1` (reliable ordered) before `P2PStart`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlHandshake {
    pub protocol_version: u32,
    pub provider: String,
    pub sync_mode: WireSyncMode,
    pub tick_rate_hz: u32,
    pub input_delay_ticks: u16,
    pub prediction_window_ticks: u16,
    pub room_seed: u64,
    pub expected_peers: usize,
    pub player_id: PlayerId,
}

impl ControlHandshake {
    /// Checks strict equality of every shared session parameter against `other`.
    pub fn check_compatible(&self, other: &Self) -> Result<(), String> {
        let mut diffs = Vec::new();
        if self.protocol_version != other.protocol_version {
            diffs.push(format!(
                "protocol_version local={} remote={}",
                self.protocol_version, other.protocol_version
            ));
        }
        if self.provider != other.provider {
            diffs.push(format!(
                "provider local={} remote={}",
                self.provider, other.provider
            ));
        }
        if self.sync_mode != other.sync_mode {
            diffs.push(format!(
                "sync_mode local={:?} remote={:?}",
                self.sync_mode, other.sync_mode
            ));
        }
        if self.tick_rate_hz != other.tick_rate_hz {
            diffs.push(format!(
                "tick_rate_hz local={} remote={}",
                self.tick_rate_hz, other.tick_rate_hz
            ));
        }
        if self.input_delay_ticks != other.input_delay_ticks {
            diffs.push(format!(
                "input_delay_ticks local={} remote={}",
                self.input_delay_ticks, other.input_delay_ticks
            ));
        }
        if self.prediction_window_ticks != other.prediction_window_ticks {
            diffs.push(format!(
                "prediction_window_ticks local={} remote={}",
                self.prediction_window_ticks, other.prediction_window_ticks
            ));
        }
        if self.room_seed != other.room_seed {
            diffs.push(format!(
                "room_seed local={:#x} remote={:#x}",
                self.room_seed, other.room_seed
            ));
        }
        if self.expected_peers != other.expected_peers {
            diffs.push(format!(
                "expected_peers local={} remote={}",
                self.expected_peers, other.expected_peers
            ));
        }
        if diffs.is_empty() {
            Ok(())
        } else {
            Err(format!("incompatible session config: {}", diffs.join(", ")))
        }
    }
}

/// Control plane messages sent over Matchbox `ch1` (reliable ordered).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlMessage {
    /// Step 1: Advertise local config and deterministic `PlayerId` immediately upon peer connect.
    Hello(ControlHandshake),
    /// Step 2: Confirm sorted roster, stable slot assignment, and initial arena snapshot hash.
    RosterConfirm {
        roster: Vec<PlayerId>,
        initial_state_hash: String,
    },
    /// Explicit rejection emitted when a peer's configuration or roster disagrees.
    Reject { reason: String },
}
