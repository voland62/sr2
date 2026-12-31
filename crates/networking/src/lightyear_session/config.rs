use std::time::Duration;

use serde::{Deserialize, Serialize};
use sr2_arena_avian::ArenaWorldCheckpoint;
use sr2_protocol::session::{SessionError, SyncMode};
use sr2_protocol::{DEFAULT_SIGNALING_URL, PlayerId, TickInput, fnv1a_64};

/// JSON-safe per-tick inputs entry `(tick, [(player_id, TickInput)])` for internally tagged
/// `ControlMessage` variants (avoids `serde_json`'s string-map-key limitation under `#[serde(tag)]`).
pub type WireTickInputsEntry = (u64, Vec<(PlayerId, TickInput)>);

#[cfg(any(test, feature = "test-hooks"))]
use super::fault_injector::TransportFaultConfig;
use super::ledger::{
    DEFAULT_LEDGER_HISTORY_WINDOW, DEFAULT_PAUSE_RECORD_CAP, DEFAULT_TICK_RECORD_RING_CAP,
    LOCKSTEP_INPUT_REDUNDANCY,
};

/// Wire protocol version for SR2's `ch1` pre-game control handshake.
/// Bumped to `2` in Phase 2.2.1 (spherical robot chassis, quantized horizontal aim target,
/// and independent upper-body yaw state in checkpoints/extended hashes).
pub const SR2_LIGHTYEAR_PROTOCOL_VERSION: u32 = 2;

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
    /// Enable Task 1.6.3 dynamic room membership (late join with catch-up, graceful leave,
    /// crash recovery, host migration, rejoin, and epoch-tagged `ch0`/`ch1` isolation).
    /// Defaults to `false` so fixed-roster KP-1/2/3 modes remain 100% wire-compatible.
    pub dynamic_membership: bool,
    /// Timeout waiting for an in-flight dynamic epoch transition (late-join activation or
    /// crash/host-migration recovery) before failing explicitly with diagnostics.
    pub epoch_transition_timeout: Duration,
    /// Bounded sliding history window (in confirmed & executed ticks) retained per player
    /// inside `ContiguousInputLedger` for late NACK recovery.
    pub lockstep_history_window: usize,
    /// Bounded live ring capacity for `LockstepTickRecord` entries before oldest records
    /// are evicted (consumers drain continuously so 0 ticks are lost).
    pub lockstep_tick_record_cap: usize,
    /// Bounded live ring capacity for `LockstepPauseRecord` entries.
    pub lockstep_pause_record_cap: usize,
    /// Stock Lightyear `PredictionHistory` retention horizon in ticks (default `32`, preserving
    /// baseline Phase 1.6 behavior; benchmarks may set `16` or `32` explicitly).
    pub state_history_ticks: u16,
    /// Opt-in per-tick CPU, rollback, and monotonic command latency collection (default `false`
    /// so normal game sessions incur zero telemetry allocation or pending-command retention).
    pub enable_perf_metrics: bool,
    /// Additional deterministic dynamic Avian unit cubes spawned at match start (owned cyclically
    /// by active players) to separate unit-count load scaling from peer count (Task 1.6.6).
    /// Defaults to `0` so all existing scenarios and canonical hashes remain unchanged.
    pub extra_units: usize,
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
            dynamic_membership: false,
            epoch_transition_timeout: Duration::from_secs(12),
            lockstep_history_window: DEFAULT_LEDGER_HISTORY_WINDOW,
            lockstep_tick_record_cap: DEFAULT_TICK_RECORD_RING_CAP,
            lockstep_pause_record_cap: DEFAULT_PAUSE_RECORD_CAP,
            state_history_ticks: 32,
            enable_perf_metrics: false,
            extra_units: 0,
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
        let min_peers = if self.dynamic_membership { 1 } else { 2 };
        if self.expected_peers < min_peers {
            return Err(SessionError::Rejected(format!(
                "lightyear P2P session requires expected_peers >= {min_peers}, got {}",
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
            dynamic_membership: self.dynamic_membership,
            in_progress_epoch: None,
            active_roster: Vec::new(),
            host_id: None,
            extra_units: self.extra_units,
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
    /// Whether dynamic room membership & epoch-tagged `ch0` framing are enabled.
    #[serde(default)]
    pub dynamic_membership: bool,
    /// When `Some(epoch)`, advertises that the sender is ALREADY active in a running room
    /// so a connecting peer enters late-join catch-up instead of fixed initial start.
    #[serde(default)]
    pub in_progress_epoch: Option<u64>,
    /// Current active roster (populated when `in_progress_epoch.is_some()`).
    #[serde(default)]
    pub active_roster: Vec<PlayerId>,
    /// Current room coordinator / host (populated when `in_progress_epoch.is_some()`).
    #[serde(default)]
    pub host_id: Option<PlayerId>,
    /// Extra deterministic controlled Avian unit count (default 0).
    #[serde(default)]
    pub extra_units: usize,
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
        if self.dynamic_membership != other.dynamic_membership {
            diffs.push(format!(
                "dynamic_membership local={} remote={}",
                self.dynamic_membership, other.dynamic_membership
            ));
        }
        if !self.dynamic_membership && self.expected_peers != other.expected_peers {
            diffs.push(format!(
                "expected_peers local={} remote={}",
                self.expected_peers, other.expected_peers
            ));
        }
        if self.extra_units != other.extra_units {
            diffs.push(format!(
                "extra_units local={} remote={}",
                self.extra_units, other.extra_units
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
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlMessage {
    /// Step 1: Advertise local config and deterministic `PlayerId` immediately upon peer connect.
    Hello(ControlHandshake),
    /// Step 2: Confirm sorted roster, stable slot assignment, and initial arena snapshot hash.
    RosterConfirm {
        roster: Vec<PlayerId>,
        initial_state_hash: String,
    },
    /// Explicit rejection emitted when a peer's configuration, roster, or checkpoint disagrees.
    Reject { reason: String },
    /// Late-joiner requests catch-up snapshot + command tail from the active room coordinator.
    JoinRequest {
        player_id: PlayerId,
        known_epoch: u64,
    },
    /// Coordinator sends a confirmed checkpoint + immutable command tail so the late-joiner
    /// catches up deterministically while existing peers keep playing uninterrupted.
    JoinCatchupBundle {
        epoch: u64,
        coordinator: PlayerId,
        active_roster: Vec<PlayerId>,
        snapshot_tick: u64,
        checkpoint: ArenaWorldCheckpoint,
        command_tail: Vec<WireTickInputsEntry>,
        tail_tick: u64,
        tail_state_hash: String,
        tail_extended_state_hash: String,
    },
    /// Late-joiner confirms it replayed the command tail and matched both canonical hashes.
    JoinCatchupReady {
        epoch: u64,
        player_id: PlayerId,
        caught_up_tick: u64,
        state_hash: String,
        extended_state_hash: String,
    },
    /// Coordinator proposes a single agreed activation tick for the next epoch.
    EpochProposal {
        from_epoch: u64,
        target_epoch: u64,
        coordinator: PlayerId,
        activation_tick: u64,
        next_roster: Vec<PlayerId>,
        added_players: Vec<PlayerId>,
        removed_players: Vec<PlayerId>,
        reason: String,
    },
    /// Active peer already advanced past `activation_tick` and requests a higher activation tick.
    EpochRepropose {
        from_epoch: u64,
        target_epoch: u64,
        player_id: PlayerId,
        min_activation_tick: u64,
    },
    /// Active peer reached & confirmed `activation_tick` and reports its canonical hashes.
    EpochReady {
        from_epoch: u64,
        target_epoch: u64,
        player_id: PlayerId,
        activation_tick: u64,
        state_hash: String,
        extended_state_hash: String,
    },
    /// Coordinator commits the validated transition to `target_epoch` with the agreed
    /// base checkpoint and any final confirmed command tail needed for catch-up / alignment.
    EpochCommit {
        from_epoch: u64,
        target_epoch: u64,
        coordinator: PlayerId,
        activation_tick: u64,
        next_roster: Vec<PlayerId>,
        next_host_id: PlayerId,
        added_players: Vec<PlayerId>,
        removed_players: Vec<PlayerId>,
        reason: String,
        pre_change_state_hash: String,
        pre_change_extended_state_hash: String,
        base_checkpoint: ArenaWorldCheckpoint,
        catchup_delta_tail: Vec<WireTickInputsEntry>,
    },
    /// Graceful departure notification sent on `ch1` before closing the local session.
    Leaving {
        epoch: u64,
        player_id: PlayerId,
    },
    /// Survivor recovery state exchanged upon leave, crash, or host migration so the
    /// deterministically elected successor validates common confirmed prefix and commits `epoch + 1`.
    RecoveryState {
        from_epoch: u64,
        target_epoch: u64,
        player_id: PlayerId,
        departed_players: Vec<PlayerId>,
        max_confirmed_tick: u64,
        recent_hashes: Vec<(u64, String, String)>,
        checkpoint_at_max: Option<ArenaWorldCheckpoint>,
        recent_confirmed_inputs: Vec<WireTickInputsEntry>,
    },
}
