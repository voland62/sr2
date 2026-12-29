//! Phase 1.6 Task 1.6.3 — Dynamic Room Membership, Late-Join Catch-Up, Epoch Transitions,
//! and Room Coordinator Migration for [`crate::lightyear_session::LightyearAvianSession`].
//!
//! Design highlights:
//! - Lightyear `0.31.0` `P2PSession` increments an internal `generation` counter on `P2PStart`
//!   and never resets it on `P2PStop`, dropping packets from mismatched generations. Therefore,
//!   on every membership change (late join, leave, crash, rejoin, host migration), all peers in
//!   the new epoch synchronously recreate their headless Bevy ECS + Avian 3D + Lightyear `App`
//!   from a verified [`ArenaWorldCheckpoint`] while keeping the live Matchbox WebRTC
//!   `ch0`/`ch1` DataChannels open.
//! - Every `ch0` datagram in dynamic rooms is framed with `[b'S', b'E', epoch_le_u64]` so
//!   stale packets from obsolete epochs can NEVER enter the new epoch's Lightyear `Link`.
//! - Coordinator authority is strictly bound to `min(active_roster)` (or `min(surviving_roster)`
//!   during crash/leave recovery). A connecting newcomer can NEVER usurp the coordinator role or
//!   inject commands for another player.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use bevy_app::App;
use bevy_time::{Fixed, Time, TimeUpdateStrategy, Virtual};
use bytes::{BufMut, Bytes, BytesMut};
use lightyear_core::time::Instant;
use serde::{Deserialize, Serialize};
use sr2_arena_avian::{
    AppliedOrderLog, AppliedOrderRecord, ArenaAvianConfig, ArenaAvianPlugin, ArenaStepTick,
    ArenaUnitInput, ArenaWorldCheckpoint, LockstepTickGate, PlayerUnit, capture_world_checkpoint,
    restore_world_from_checkpoint, set_physics_paused,
};
use sr2_protocol::{PlayerId, TickInput};

/// 2-byte magic prefix for epoch-framed `ch0` datagrams in dynamic rooms.
const CH0_EPOCH_MAGIC: [u8; 2] = *b"SE";
const CH0_EPOCH_HEADER_LEN: usize = 10;

/// Dense confirmed checkpoints kept for instant O(1) crash recovery across rollback windows.
pub const MAX_DENSE_CONFIRMED_CHECKPOINTS: usize = 32;
/// Sparse checkpoint cadence behind the dense window (every N confirmed ticks).
pub const SPARSE_CHECKPOINT_STRIDE: u64 = 4;
/// Maximum recent confirmed hashes sent in `RecoveryState` for prefix validation.
pub const MAX_RECOVERY_HASHES: usize = 32;
/// Maximum buffered future-epoch (`epoch + 1`) `ch0` packets per peer during a transition race.
pub const MAX_NEXT_EPOCH_CH0_BUFFER_PER_PEER: usize = 64;
/// Default bounded ring capacity for [`EpochTransitionRecord`] telemetry.
pub const DEFAULT_EPOCH_TRANSITION_CAP: usize = 64;
/// Maximum grace period to hold an incoming removal `EpochCommit` that arrived slightly before
/// local WebRTC reported `PeerDisconnected` for `removed_players`. If any removed peer remains
/// locally connected past this window, the commit is dropped as unauthorized (never evicting a
/// live host or active peer on hearsay).
pub const DEFERRED_EPOCH_COMMIT_GRACE: Duration = Duration::from_secs(2);

/// Result of evaluating whether a surviving subset can safely form `epoch + 1` without
/// risking split-brain across a network partition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecoveryQuorumOutcome {
    /// Every departed player is locally proven to have exited gracefully (`ControlMessage::Leaving`
    /// for the current epoch). Any non-empty surviving set (including solo `2 -> 1`) is safe.
    GracefulOnly,
    /// At least one departure is ungraceful / unclear link loss, and the surviving group holds a
    /// strict majority of the non-gracefully-departed roster (`surviving * 2 > effective_base`).
    StrictMajority {
        surviving_count: usize,
        effective_base_count: usize,
    },
    /// Cannot safely migrate without risking two independent diverging epochs (e.g. `1+1`,
    /// `2+2`, or a strict minority). Must fail closed with explicit diagnostics.
    InsufficientQuorum {
        surviving_count: usize,
        effective_base_count: usize,
        ungraceful_departed: Vec<PlayerId>,
    },
}

/// Evaluates split-brain safety for a departure/crash recovery transition from `previous_roster`.
///
/// - Proven graceful exits (`graceful_departures`) are excluded from the quorum denominator
///   because those peers voluntarily left and cannot form a competing epoch.
/// - If all departed peers exited gracefully, even solo continuation (`2 -> 1`) is permitted.
/// - If any departed peer disappeared ungracefully (crash or unclear network partition), a strict
///   majority (`surviving_count * 2 > effective_base_count`) is required so at most one connected
///   component can ever advance to `epoch + 1`.
pub fn evaluate_recovery_quorum(
    previous_roster: &[PlayerId],
    departed: &BTreeSet<PlayerId>,
    graceful_departures: &BTreeSet<PlayerId>,
) -> RecoveryQuorumOutcome {
    let roster_set: BTreeSet<PlayerId> = previous_roster.iter().copied().collect();
    let effective_departed: BTreeSet<PlayerId> =
        departed.intersection(&roster_set).copied().collect();
    let surviving_count = roster_set.len().saturating_sub(effective_departed.len());

    let ungraceful_departed: Vec<PlayerId> = effective_departed
        .iter()
        .copied()
        .filter(|id| !graceful_departures.contains(id))
        .collect();

    if surviving_count == 0 {
        return RecoveryQuorumOutcome::InsufficientQuorum {
            surviving_count: 0,
            effective_base_count: roster_set.len(),
            ungraceful_departed,
        };
    }

    if ungraceful_departed.is_empty() {
        return RecoveryQuorumOutcome::GracefulOnly;
    }

    let graceful_count = effective_departed
        .len()
        .saturating_sub(ungraceful_departed.len());
    let effective_base_count = roster_set.len().saturating_sub(graceful_count);

    if surviving_count * 2 > effective_base_count {
        RecoveryQuorumOutcome::StrictMajority {
            surviving_count,
            effective_base_count,
        }
    } else {
        RecoveryQuorumOutcome::InsufficientQuorum {
            surviving_count,
            effective_base_count,
            ungraceful_departed,
        }
    }
}

/// Incoming removal `EpochCommit` deferred briefly while waiting for local WebRTC/control
/// confirmation that every player in `removed_players` actually departed.
#[derive(Clone, Debug)]
pub struct DeferredEpochCommit {
    pub received_at: Instant,
    pub from_player: PlayerId,
    pub from_epoch: u64,
    pub target_epoch: u64,
    pub coordinator: PlayerId,
    pub activation_tick: u64,
    pub next_roster: Vec<PlayerId>,
    pub next_host_id: PlayerId,
    pub added_players: Vec<PlayerId>,
    pub removed_players: Vec<PlayerId>,
    pub reason: String,
    pub pre_change_state_hash: String,
    pub pre_change_extended_state_hash: String,
    pub base_checkpoint: ArenaWorldCheckpoint,
    pub catchup_delta_tail: Vec<(u64, BTreeMap<PlayerId, TickInput>)>,
}

/// Wraps a raw Lightyear `ch0` datagram with `[b'S', b'E', epoch_le_u64]`.
pub fn wrap_ch0_epoch_packet(epoch: u64, payload: Bytes) -> Bytes {
    let mut buf = BytesMut::with_capacity(CH0_EPOCH_HEADER_LEN + payload.len());
    buf.put_slice(&CH0_EPOCH_MAGIC);
    buf.put_u64_le(epoch);
    buf.put_slice(&payload);
    buf.freeze()
}

/// Unwraps an epoch-framed `ch0` datagram, returning `(epoch, raw_lightyear_payload)`.
pub fn unwrap_ch0_epoch_packet(raw: Bytes) -> Option<(u64, Bytes)> {
    if raw.len() < CH0_EPOCH_HEADER_LEN || raw[0..2] != CH0_EPOCH_MAGIC {
        return None;
    }
    let epoch = u64::from_le_bytes(raw[2..10].try_into().ok()?);
    Some((epoch, raw.slice(CH0_EPOCH_HEADER_LEN..)))
}

/// Deterministic room coordinator (host) election over an active roster: smallest `PlayerId`.
pub fn elect_room_coordinator(roster: &[PlayerId]) -> Option<PlayerId> {
    roster.iter().copied().min()
}

/// Structured telemetry emitted whenever a dynamic room epoch starts or transitions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpochTransitionRecord {
    pub from_epoch: u64,
    pub to_epoch: u64,
    pub reason: String,
    pub activation_tick: u64,
    pub previous_roster: Vec<PlayerId>,
    pub new_roster: Vec<PlayerId>,
    pub previous_host: Option<PlayerId>,
    pub new_host: Option<PlayerId>,
    pub added_players: Vec<PlayerId>,
    pub removed_players: Vec<PlayerId>,
    pub base_state_hash: String,
    pub base_extended_state_hash: String,
    pub catchup_snapshot_tick: Option<u64>,
    pub catchup_replayed_ticks: u64,
    pub wait_ms: u64,
    pub recovery_ms: u64,
    pub wall_ms: u64,
}

/// Cumulative dynamic-room counters exposed via [`crate::lightyear_session::LightyearSessionDiagnostics`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DynamicRoomStats {
    pub epoch_transitions: u64,
    pub host_migrations: u64,
    pub late_joins_admitted: u64,
    pub catchup_replayed_ticks: u64,
    pub stale_epoch_ch0_dropped: u64,
    pub stale_epoch_ch1_dropped: u64,
    pub unauthorized_ch0_dropped: u64,
    pub unauthorized_ch1_dropped: u64,
    pub stale_disconnected_packets_dropped: u64,
}

/// Catch-up package produced by the active coordinator for a late-joining peer.
#[derive(Clone, Debug)]
pub struct CatchupBundleData {
    pub snapshot_tick: u64,
    pub checkpoint: ArenaWorldCheckpoint,
    pub command_tail: Vec<(u64, BTreeMap<PlayerId, TickInput>)>,
    pub tail_tick: u64,
    pub tail_state_hash: String,
    pub tail_extended_state_hash: String,
}

/// Bounded sliding store of confirmed [`ArenaWorldCheckpoint`]s and immutable confirmed
/// per-tick inputs across the active epoch, used for late-join catch-up and crash recovery.
#[derive(Clone, Debug)]
pub struct ConfirmedWorldHistory {
    history_window: usize,
    checkpoints: BTreeMap<u64, ArenaWorldCheckpoint>,
    confirmed_inputs: BTreeMap<u64, BTreeMap<PlayerId, TickInput>>,
    latest_confirmed_tick: Option<u64>,
}

impl ConfirmedWorldHistory {
    pub fn new(history_window: usize) -> Self {
        Self {
            history_window: history_window.max(16),
            checkpoints: BTreeMap::new(),
            confirmed_inputs: BTreeMap::new(),
            latest_confirmed_tick: None,
        }
    }

    pub fn clear_with_base(&mut self, base_checkpoint: ArenaWorldCheckpoint) {
        let base_tick = base_checkpoint.tick;
        self.checkpoints.clear();
        self.confirmed_inputs.clear();
        self.checkpoints.insert(base_tick, base_checkpoint);
        self.latest_confirmed_tick = Some(base_tick);
    }

    pub fn record_confirmed(
        &mut self,
        tick: u64,
        checkpoint: ArenaWorldCheckpoint,
        inputs_by_player: BTreeMap<PlayerId, TickInput>,
    ) {
        self.checkpoints.insert(tick, checkpoint);
        if !inputs_by_player.is_empty() {
            self.confirmed_inputs.insert(tick, inputs_by_player);
        }
        self.latest_confirmed_tick = Some(
            self.latest_confirmed_tick
                .map_or(tick, |prev| prev.max(tick)),
        );
        self.prune_bounded();
    }

    fn prune_bounded(&mut self) {
        let Some(latest) = self.latest_confirmed_tick else {
            return;
        };
        let window = self.history_window as u64;
        if latest > window {
            let keep_from = latest - window;
            let retained_inputs = self.confirmed_inputs.split_off(&keep_from);
            self.confirmed_inputs = retained_inputs;
            let retained_cps = self.checkpoints.split_off(&keep_from);
            self.checkpoints = retained_cps;
        }
        // Keep dense checkpoints for the latest MAX_DENSE_CONFIRMED_CHECKPOINTS ticks,
        // and sparse checkpoints (every SPARSE_CHECKPOINT_STRIDE ticks) behind that.
        let dense_from = latest.saturating_sub(MAX_DENSE_CONFIRMED_CHECKPOINTS as u64);
        let earliest = self.checkpoints.keys().next().copied();
        self.checkpoints.retain(|&t, _| {
            t >= dense_from
                || Some(t) == earliest
                || (SPARSE_CHECKPOINT_STRIDE > 0 && t % SPARSE_CHECKPOINT_STRIDE == 0)
        });
    }

    pub fn latest_confirmed_tick(&self) -> Option<u64> {
        self.latest_confirmed_tick
    }

    pub fn latest_checkpoint(&self) -> Option<&ArenaWorldCheckpoint> {
        let latest = self.latest_confirmed_tick?;
        self.checkpoints.get(&latest)
    }

    pub fn len(&self) -> usize {
        self.checkpoints.len()
    }

    pub fn is_empty(&self) -> bool {
        self.checkpoints.is_empty()
    }

    pub fn checkpoint_at(&self, tick: u64) -> Option<&ArenaWorldCheckpoint> {
        self.checkpoints.get(&tick)
    }

    /// Returns an immutable contiguous command tail for `(from_tick_exclusive + 1)..=to_tick_inclusive`.
    pub fn command_tail(
        &self,
        from_tick_exclusive: u64,
        to_tick_inclusive: u64,
    ) -> Option<Vec<(u64, BTreeMap<PlayerId, TickInput>)>> {
        if to_tick_inclusive <= from_tick_exclusive {
            return Some(Vec::new());
        }
        let count = (to_tick_inclusive - from_tick_exclusive) as usize;
        let mut out = Vec::with_capacity(count);
        for t in (from_tick_exclusive + 1)..=to_tick_inclusive {
            let inputs = self.confirmed_inputs.get(&t)?.clone();
            out.push((t, inputs));
        }
        Some(out)
    }

    /// Returns up to `limit` most recent `(tick, state_hash, extended_state_hash)` entries.
    pub fn recent_hashes(&self, limit: usize) -> Vec<(u64, String, String)> {
        let mut out: Vec<(u64, String, String)> = self
            .checkpoints
            .iter()
            .rev()
            .take(limit)
            .map(|(&t, cp)| (t, cp.state_hash.clone(), cp.extended_state_hash.clone()))
            .collect();
        out.reverse();
        out
    }

    /// Returns up to `limit` most recent confirmed `(tick, inputs)` entries for crash recovery.
    pub fn recent_confirmed_inputs(
        &self,
        limit: usize,
    ) -> Vec<(u64, BTreeMap<PlayerId, TickInput>)> {
        let mut out: Vec<(u64, BTreeMap<PlayerId, TickInput>)> = self
            .confirmed_inputs
            .iter()
            .rev()
            .take(limit)
            .map(|(&t, inp)| (t, inp.clone()))
            .collect();
        out.reverse();
        out
    }

    /// Selects a confirmed checkpoint `T_snap` and immutable command tail `(T_snap+1)..=T_tail`
    /// for onboarding a late-joining peer. Prefers `T_snap < T_tail` (up to 4 ticks behind
    /// `T_tail`) whenever available so the late joiner proves real deterministic catch-up replay.
    pub fn build_catchup_bundle(&self) -> Option<CatchupBundleData> {
        let tail_tick = self.latest_confirmed_tick?;
        let tail_cp = self.checkpoints.get(&tail_tick)?;

        let desired_snap = tail_tick.saturating_sub(4);
        let snap_tick = self
            .checkpoints
            .range(..=desired_snap)
            .next_back()
            .map(|(&t, _)| t)
            .filter(|&t| self.command_tail(t, tail_tick).is_some())
            .unwrap_or(tail_tick);

        let snap_cp = self.checkpoints.get(&snap_tick)?.clone();
        let command_tail = self.command_tail(snap_tick, tail_tick)?;
        Some(CatchupBundleData {
            snapshot_tick: snap_tick,
            checkpoint: snap_cp,
            command_tail,
            tail_tick,
            tail_state_hash: tail_cp.state_hash.clone(),
            tail_extended_state_hash: tail_cp.extended_state_hash.clone(),
        })
    }
}

/// Deterministically replays a contiguous `command_tail` starting from a verified
/// [`ArenaWorldCheckpoint`] through the exact same headless `ArenaAvianPlugin` + Avian 3D
/// systems used by `LightyearAvianSession`, returning the resulting checkpoint and all
/// [`AppliedOrderRecord`]s emitted during replay.
pub fn replay_checkpoint_tail(
    base: &ArenaWorldCheckpoint,
    command_tail: &[(u64, BTreeMap<PlayerId, TickInput>)],
) -> Result<(ArenaWorldCheckpoint, Vec<AppliedOrderRecord>), String> {
    base.verify_integrity()?;
    if command_tail.is_empty() {
        return Ok((base.clone(), Vec::new()));
    }

    for (expected_tick, &(t, _)) in (base.tick + 1..).zip(command_tail.iter()) {
        if t != expected_tick {
            return Err(format!(
                "non-contiguous catch-up command tail: expected tick {expected_tick}, got {t}"
            ));
        }
    }

    let fixed_dt = Duration::from_secs_f64(1.0 / f64::from(base.tick_rate_hz.max(1)));
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    app.insert_resource(Time::<Fixed>::from_duration(fixed_dt));
    app.insert_resource(ArenaAvianConfig {
        tick_rate_hz: base.tick_rate_hz,
        room_seed: base.room_seed,
        arena_half_extent: base.arena_half_extent,
    });
    app.add_plugins(ArenaAvianPlugin::for_lightyear());
    app.insert_resource(LockstepTickGate {
        enabled: true,
        allow_sim_step: false,
    });
    set_physics_paused(app.world_mut(), true);
    app.finish();
    app.cleanup();

    restore_world_from_checkpoint(app.world_mut(), base);

    // Frame 0 warm-up with delta=0 and gate closed so Bevy TimePlugin initializes cleanly
    // before the first real fixed step (matching LightyearAvianSession's gated start).
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    app.update();

    let mut all_applied = Vec::new();
    let mut last_tick = base.tick;

    for (tick, inputs_by_player) in command_tail {
        {
            let world = app.world_mut();
            let mut query = world.query::<(&PlayerUnit, &mut ArenaUnitInput)>();
            for (unit, mut arena_input) in query.iter_mut(world) {
                let inp = inputs_by_player
                    .get(&unit.id)
                    .cloned()
                    .unwrap_or_else(TickInput::empty);
                arena_input.tick_input = inp;
            }
            world.resource_mut::<ArenaStepTick>().0 = *tick;
            world.resource_mut::<LockstepTickGate>().allow_sim_step = true;
            set_physics_paused(world, false);
            if let Some(mut vtime) = world.get_resource_mut::<Time<Virtual>>() {
                vtime.set_relative_speed(1.0);
                vtime.unpause();
            }
        }

        app.insert_resource(TimeUpdateStrategy::ManualDuration(fixed_dt));
        app.update();

        {
            let world = app.world_mut();
            world.resource_mut::<LockstepTickGate>().allow_sim_step = false;
            set_physics_paused(world, true);
            all_applied.extend(world.resource_mut::<AppliedOrderLog>().drain_all());
        }
        last_tick = *tick;
    }

    let final_cp = capture_world_checkpoint(app.world_mut(), last_tick);
    Ok((final_cp, all_applied))
}

/// Active late-joiner state machine while `SessionState::Connecting`.
#[derive(Clone, Debug)]
pub struct LateJoinClientState {
    pub known_epoch: u64,
    pub host_id: PlayerId,
    pub active_roster: Vec<PlayerId>,
    pub join_request_sent: bool,
    pub started_at: Instant,
    pub caught_up_checkpoint: Option<ArenaWorldCheckpoint>,
    pub catchup_snapshot_tick: Option<u64>,
    pub catchup_replayed_ticks: u64,
}

/// Active late-join activation proposal tracked by both coordinator and existing members.
#[derive(Clone, Debug)]
pub struct ActiveEpochProposal {
    pub from_epoch: u64,
    pub target_epoch: u64,
    pub coordinator: PlayerId,
    pub activation_tick: u64,
    pub next_roster: Vec<PlayerId>,
    pub added_players: Vec<PlayerId>,
    pub removed_players: Vec<PlayerId>,
    pub reason: String,
    pub started_at: Instant,
    pub repropose_attempts: u8,
    /// `player_id -> (state_hash, extended_state_hash)` received at `activation_tick`.
    pub ready_acks: BTreeMap<PlayerId, (String, String)>,
    /// Whether this local peer already sent its own `EpochReady` for `activation_tick`.
    pub local_ready_sent: bool,
    /// Joiner's verified tail tick (`T_tail`) so coordinator knows the exact delta tail `T_tail+1..=T_activate`.
    pub joiner_tail_ticks: BTreeMap<PlayerId, u64>,
}

/// Survivor recovery state collected during graceful leave, crash, or host migration.
#[derive(Clone, Debug)]
pub struct PeerRecoveryReport {
    pub player_id: PlayerId,
    pub departed_players: BTreeSet<PlayerId>,
    pub max_confirmed_tick: u64,
    pub hashes_by_tick: BTreeMap<u64, (String, String)>,
    pub checkpoint_at_max: Option<ArenaWorldCheckpoint>,
    pub recent_confirmed_inputs: BTreeMap<u64, BTreeMap<PlayerId, TickInput>>,
}

/// Active crash / leave / host-migration recovery tracker on each surviving peer.
#[derive(Clone, Debug)]
pub struct ActiveRecoveryTracker {
    pub from_epoch: u64,
    pub target_epoch: u64,
    pub started_at: Instant,
    pub departed_players: BTreeSet<PlayerId>,
    pub reports: BTreeMap<PlayerId, PeerRecoveryReport>,
    pub sent_signature: Option<(Vec<PlayerId>, u64)>,
}

/// Validated epoch commit awaiting `P2PStarted` on the freshly recreated `App`.
#[derive(Clone, Debug)]
pub struct PendingEpochActivation {
    pub from_epoch: u64,
    pub target_epoch: u64,
    pub reason: String,
    pub activation_tick: u64,
    pub previous_roster: Vec<PlayerId>,
    pub new_roster: Vec<PlayerId>,
    pub previous_host: Option<PlayerId>,
    pub new_host: PlayerId,
    pub added_players: Vec<PlayerId>,
    pub removed_players: Vec<PlayerId>,
    pub base_checkpoint: ArenaWorldCheckpoint,
    pub catchup_snapshot_tick: Option<u64>,
    pub catchup_replayed_ticks: u64,
    pub wait_started_at: Instant,
    pub activation_started_at: Instant,
}

/// Per-peer bounded buffer for `ch0` datagrams belonging to `current_epoch + 1` that
/// arrived slightly before the local peer finished activating `current_epoch + 1`.
#[derive(Default)]
pub struct NextEpochCh0Buffer {
    pub epoch: u64,
    pub by_peer: BTreeMap<PlayerId, VecDeque<Bytes>>,
}

impl NextEpochCh0Buffer {
    pub fn push(&mut self, epoch: u64, from_player: PlayerId, payload: Bytes) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.by_peer.clear();
        }
        let q = self.by_peer.entry(from_player).or_default();
        if q.len() >= MAX_NEXT_EPOCH_CH0_BUFFER_PER_PEER {
            q.pop_front();
        }
        q.push_back(payload);
    }

    pub fn take_for_epoch(&mut self, epoch: u64) -> BTreeMap<PlayerId, VecDeque<Bytes>> {
        if self.epoch == epoch {
            self.epoch = 0;
            std::mem::take(&mut self.by_peer)
        } else {
            BTreeMap::new()
        }
    }

    pub fn clear(&mut self) {
        self.epoch = 0;
        self.by_peer.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sr2_arena_avian::{
        ARENA_HALF_EXTENT, compute_spawn_poses, player_unit_bundle, spawn_arena_static_geometry,
    };
    use sr2_protocol::TickOrder;

    #[test]
    fn ch0_epoch_framing_roundtrip_and_rejects_malformed() {
        let payload = Bytes::from_static(b"lightyear-pkt-123");
        let wrapped = wrap_ch0_epoch_packet(7, payload.clone());
        let (ep, inner) = unwrap_ch0_epoch_packet(wrapped).expect("valid frame");
        assert_eq!(ep, 7);
        assert_eq!(inner, payload);
        assert!(unwrap_ch0_epoch_packet(Bytes::from_static(b"bad")).is_none());
        assert!(unwrap_ch0_epoch_packet(Bytes::from_static(b"XX12345678")).is_none());
    }

    #[test]
    fn replay_checkpoint_tail_matches_continuous_simulation_bit_for_bit() {
        let seed = 0xD1A0_1630;
        let hz = 30;
        let fixed_dt = Duration::from_secs_f64(1.0 / f64::from(hz));

        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
        app.insert_resource(Time::<Fixed>::from_duration(fixed_dt));
        app.insert_resource(ArenaAvianConfig::new(hz, seed));
        app.add_plugins(ArenaAvianPlugin::for_lightyear());
        app.insert_resource(LockstepTickGate {
            enabled: true,
            allow_sim_step: false,
        });
        set_physics_paused(app.world_mut(), true);
        app.finish();
        app.cleanup();

        let poses = compute_spawn_poses(seed, ARENA_HALF_EXTENT, &[1001, 1002]);
        {
            let mut cmds = app.world_mut().commands();
            spawn_arena_static_geometry(&mut cmds, ARENA_HALF_EXTENT);
            for p in &poses {
                cmds.spawn(player_unit_bundle(p));
            }
        }
        app.world_mut().flush();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
        app.update();

        let mut history = ConfirmedWorldHistory::new(64);
        history.clear_with_base(capture_world_checkpoint(app.world_mut(), 0));

        for tick in 1..=20u64 {
            let mut inputs = BTreeMap::new();
            let mut in_a = TickInput::empty();
            let mut in_b = TickInput::empty();
            if tick == 4 {
                in_a.orders.push(TickOrder::move_primary(401, [2.0, -1.0]));
            }
            if tick == 12 {
                in_b.orders.push(TickOrder::move_primary(402, [-3.0, 2.0]));
            }
            inputs.insert(1001, in_a);
            inputs.insert(1002, in_b);

            {
                let world = app.world_mut();
                let mut q = world.query::<(&PlayerUnit, &mut ArenaUnitInput)>();
                for (u, mut ai) in q.iter_mut(world) {
                    ai.tick_input = inputs.get(&u.id).cloned().unwrap_or_else(TickInput::empty);
                }
                world.resource_mut::<ArenaStepTick>().0 = tick;
                world.resource_mut::<LockstepTickGate>().allow_sim_step = true;
                set_physics_paused(world, false);
                if let Some(mut vt) = world.get_resource_mut::<Time<Virtual>>() {
                    vt.set_relative_speed(1.0);
                    vt.unpause();
                }
            }
            app.insert_resource(TimeUpdateStrategy::ManualDuration(fixed_dt));
            app.update();
            {
                let world = app.world_mut();
                world.resource_mut::<LockstepTickGate>().allow_sim_step = false;
                set_physics_paused(world, true);
                let _ = world.resource_mut::<AppliedOrderLog>().drain_all();
            }
            let cp = capture_world_checkpoint(app.world_mut(), tick);
            history.record_confirmed(tick, cp, inputs);
        }

        let bundle = history.build_catchup_bundle().expect("bundle");
        assert!(bundle.snapshot_tick < bundle.tail_tick);
        assert_eq!(bundle.tail_tick, 20);
        assert!(!bundle.command_tail.is_empty());

        let (replayed, _orders) =
            replay_checkpoint_tail(&bundle.checkpoint, &bundle.command_tail).expect("replay");
        let expected_tail_cp = history.checkpoint_at(bundle.tail_tick).unwrap();
        assert_eq!(replayed.tick, bundle.tail_tick);
        assert_eq!(replayed.collision_stats, expected_tail_cp.collision_stats);
        assert_eq!(replayed.players, expected_tail_cp.players);
        assert_eq!(replayed.state_hash, bundle.tail_state_hash);
        assert_eq!(replayed.extended_state_hash, bundle.tail_extended_state_hash);
    }
}
