//! Phase 1.6 Lightyear `0.31.0` + Avian 3D `0.8.0` deterministic P2P session behind [`GameSession`].
//!
//! Transport seam:
//! - Matchbox WebRTC `ch0` (unordered unreliable) <-> Lightyear `Link` (`Bytes` / `BytesMut`).
//! - Matchbox WebRTC `ch1` (reliable ordered) <-> SR2 pre-game control handshake (`ControlMessage`).
//! - Explicit peer IDs via `LocalId(PeerId::Netcode(local))` / `RemoteId(PeerId::Netcode(remote))`
//!   with `Connected` / `Unlinked` handled directly on `lightyear_connection::ConnectionPlugin`
//!   (no `RawClient`, no `LocalAddr`, no socket-address dependency).
//!
//! Modes on the same single Bevy ECS + Avian 3D world:
//! - `SyncMode::Rollback`: Lightyear input prediction + rollback (`Sr2InputPlugin` + `PredictionPlugin`).
//! - `SyncMode::Lockstep`: Strict contiguous lockstep (`LockstepTickGate` + `ContiguousInputLedger` +
//!   `Sr2LockstepChannel` NACK/repair over Lightyear `Link` `ch0`, `prediction_window_ticks == 0`).

pub mod config;
mod dynamic_impl;
pub mod dynamic_room;
#[cfg(any(test, feature = "test-hooks"))]
pub mod fault_injector;
pub mod input;
pub mod ledger;
pub mod matchbox_bridge;
pub mod metrics;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::Ordering;
use std::time::Duration;

use bevy_app::{App, FixedPostUpdate, FixedUpdate, Plugin, PostUpdate, PreUpdate, TaskPoolPlugin};
use bevy_ecs::prelude::*;
use bevy_state::app::StatesPlugin;
use bevy_time::{Fixed, Time, TimePlugin, TimeUpdateStrategy, Virtual};
use bevy_transform::TransformPlugin;
use bytes::{Bytes, BytesMut};
use lightyear_avian3d::plugin::{AvianReplicationMode, LightyearAvianPlugin};
use lightyear_connection::ConnectionPlugin;
use lightyear_connection::client::{Client, Connected};
use lightyear_connection::direction::NetworkDirection;
use lightyear_connection::p2p::P2P;
use lightyear_core::id::{LocalId, PeerId as LightyearPeerId, RemoteId};
use lightyear_core::plugin::CorePlugins;
use lightyear_core::prelude::{LocalTimeline, Tick};
use lightyear_core::time::Instant;
use lightyear_core::timeline::{Rollback, is_in_rollback};
use lightyear_deterministic_replication::prelude::DeterministicReplicationPlugin;
use lightyear_link::LinkReceiveSystems;
use lightyear_link::prelude::{Link, LinkSystems, Linked, UnlinkReason, Unlinked};
use lightyear_messages::plugin::{MessagePlugin, MessageSystems};
use lightyear_messages::prelude::{AppMessageExt, MessageReceiver, MessageSender};
use lightyear_p2p::P2PProtocolPlugin;
use lightyear_p2p::prelude::{P2PSession, P2PSessionPlugin, P2PStart, P2PStarted};
use lightyear_prediction::manager::{PredictionManager, RollbackMode};
use lightyear_prediction::plugin::{PredictionMarkerPlugin, PredictionPlugin, PredictionSystems};
use lightyear_prediction::prelude::{PredictionBuilderExt, RollbackSystems};
use lightyear_prediction::rollback::DeterministicPredicted;
use lightyear_replication::prelude::{AppComponentExt, PreSpawned};
use lightyear_replication::{LightyearRepliconBackend, LightyearRepliconClientBackend};
use lightyear_sync::client::ClientPlugin as SyncClientPlugin;
use lightyear_sync::prelude::InputTimelineConfig;
use lightyear_sync::timeline::input::InputDelayConfig;
use lightyear_transport::channel::builder::Transport;
use lightyear_transport::plugin::TransportPlugin;
use lightyear_transport::prelude::{AppChannelExt, ChannelMode, ChannelSettings};
use sr2_arena_avian::{
    ARENA_HALF_EXTENT, AngularVelocity, AppliedOrderLog, ArenaAvianConfig, ArenaAvianPlugin,
    ArenaAvianSystems, ArenaCollisionStats, ArenaSimStepCounters, ArenaStepTick, ArenaUnitInput,
    ArenaWorldCheckpoint, ExtraUnitOwner, LinearVelocity, LockstepTickGate, PlayerUnit, Position,
    RigidBody, Rotation, SpawnPose, UnitControlState, canonical_extended_snapshot_hash_hex,
    canonical_snapshot_hash_hex, capture_world_checkpoint, compute_extra_unit_poses,
    compute_spawn_poses, physics_substep_count, player_unit_bundle,
    player_unit_bundle_from_checkpoint, project_arena_snapshot, project_extended_arena_snapshot,
    set_physics_paused, spawn_arena_static_geometry,
};
pub use sr2_arena_avian::{
    ArenaJournalReplayResult, ArenaJournalSpec, ArenaJournalTickDigest, replay_arena_journal,
};
use sr2_protocol::session::{
    Capabilities, Command, GameEvent, GameSession, Progress, SessionError, SessionState, SyncMode,
};
use sr2_protocol::{
    ArenaSnapshot, MoveInput, PlayerCubeState, PlayerId, SignalingStatus, TickInput, TickOrder,
};

use crate::PeerId;

pub use config::{
    ControlHandshake, ControlMessage, LIGHTYEAR_PROVIDER_NAME, LightyearSessionConfig,
    SR2_LIGHTYEAR_PROTOCOL_VERSION, WireSyncMode,
};
pub use dynamic_room::{
    ConfirmedWorldHistory, DEFAULT_EPOCH_TRANSITION_CAP, DynamicRoomStats, EpochTransitionRecord,
    elect_room_coordinator, replay_checkpoint_tail, unwrap_ch0_epoch_packet, wrap_ch0_epoch_packet,
};
#[cfg(any(test, feature = "test-hooks"))]
pub use fault_injector::{
    AppImpairmentStats, DEFAULT_DELIVERY_LOG_CAP, FaultDeliveryEvent, TransportFaultConfig,
    TransportFaultInjector, TransportFaultRule,
};
pub use input::{
    LocalCommandInbox, LocalInputMarker, Sr2ActionState, Sr2InputBuffer, Sr2InputPlugin,
    Sr2InputSequence, Sr2TickInput,
};
pub use ledger::{
    AppliedOrderSummary, ContiguousInputLedger, DEFAULT_CONFIRMED_EFFECT_CAP,
    DEFAULT_LEDGER_HISTORY_WINDOW, DEFAULT_PAUSE_RECORD_CAP, DEFAULT_ROLLBACK_CORRECTION_CAP,
    DEFAULT_TICK_RECORD_RING_CAP, GameEffectKind, GameEffectRecord, LOCKSTEP_INPUT_REDUNDANCY,
    LedgerStats, LockstepPauseRecord, LockstepTickRecord, RepairResponse,
    RollbackCorrectionRecord, Sr2LockstepWireMsg,
};
pub use matchbox_bridge::{
    CHANNEL_CONTROL, CHANNEL_LIGHTYEAR_LINK, DualChannelTraffic, MatchboxP2PTransport,
    MatchboxTransportEvent,
};
pub use metrics::{
    CommandLatencyKind, CommandLatencyRecord, MemoryFootprintStats, RollbackCpuSample,
    SessionPerfMetrics, TickCpuSample,
};

/// Base hash for deterministic `InputTarget::PreSpawned` player routing in P2P.
const PLAYER_INPUT_HASH_BASE: u64 = 0x5352_3250_0000_0000;

/// Minimum interval between Lockstep NACK/heartbeat input batch retransmissions during pauses.
const LOCKSTEP_NACK_INTERVAL: Duration = Duration::from_millis(45);

/// Maximum buffered raw inbound `ch0` packets per peer inside `MatchboxBridgeQueues`.
const MAX_INBOUND_LINK_QUEUE_PER_PEER: usize = 256;

/// Bounded FIFO deduplication window for already-published `(PlayerId, order_id)` events.
/// Sized far above any rollback/ring window so deduplication semantics are preserved while
/// bounding live session memory in arbitrarily long matches.
const MAX_PUBLISHED_ORDER_MEMORY: usize = 2048;

#[derive(Clone, Debug, Default)]
struct PublishedOrderWindow {
    set: BTreeSet<(PlayerId, u64)>,
    order: VecDeque<(PlayerId, u64)>,
}

impl PublishedOrderWindow {
    fn insert(&mut self, key: (PlayerId, u64)) -> bool {
        if !self.set.insert(key) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > MAX_PUBLISHED_ORDER_MEMORY {
            if let Some(evicted) = self.order.pop_front() {
                self.set.remove(&evicted);
            }
        }
        true
    }

    fn contains(&self, key: &(PlayerId, u64)) -> bool {
        self.set.contains(key)
    }

    fn clear(&mut self) {
        self.set.clear();
        self.order.clear();
    }
}

/// Unordered unreliable Lightyear channel carrying [`Sr2LockstepWireMsg`] packets over `ch0`.
pub struct Sr2LockstepChannel;

/// Session-origin raw Lightyear tick mapped onto `base_gameplay_tick` (0 for initial epoch 1,
/// or `activation_tick` for dynamic epochs `E >= 2`).
#[derive(Resource, Clone, Copy, Debug)]
pub struct SessionOriginTick {
    pub raw_origin: Tick,
    pub base_gameplay_tick: u64,
}

impl SessionOriginTick {
    pub fn raw_to_gameplay(&self, raw: Tick) -> u64 {
        self.base_gameplay_tick
            .saturating_add(u64::from(raw.0.wrapping_sub(self.raw_origin.0)))
    }

    pub fn gameplay_to_raw(&self, gameplay_tick: u64) -> Tick {
        let delta = gameplay_tick.saturating_sub(self.base_gameplay_tick) as u32;
        Tick(self.raw_origin.0.wrapping_add(delta))
    }
}

/// Agreed pre-game or epoch-activation roster and spawn layout verified on `ch1` before `P2PStart`.
#[derive(Resource, Clone, Debug)]
struct AgreedRoster {
    local_id: PlayerId,
    poses: Vec<SpawnPose>,
    extra_poses: Vec<(PlayerId, SpawnPose)>,
    checkpoint: Option<ArenaWorldCheckpoint>,
    peer_links: BTreeMap<PlayerId, Entity>,
}

/// Set by the `On<P2PStarted>` observer once Lightyear's P2P start barrier completes.
#[derive(Resource, Clone, Copy, Debug)]
struct P2PReadyMarker {
    start_tick: Tick,
}

/// Packet queues bridging `MatchboxP2PTransport` (`ch0`) with Lightyear `Link` components.
#[derive(Resource, Default)]
struct MatchboxBridgeQueues {
    inbound: BTreeMap<PlayerId, VecDeque<Bytes>>,
    outbound: Vec<(PlayerId, Bytes)>,
}

/// Decoded inbound Lockstep/Rollback wire messages drained during `PreUpdate` (after
/// `MessageSystems::Receive`, before Lightyear clears `MessageReceiver` in `Last`).
#[derive(Resource, Default)]
struct LockstepWireInbox {
    incoming: Vec<(PlayerId, Sr2LockstepWireMsg)>,
}

/// Captured post-physics observation produced inside `FixedPostUpdate` on both forward
/// and stock Lightyear `run_rollback` replay ticks.
struct CapturedStep {
    gameplay_tick: u64,
    network_tick: u32,
    is_replay: bool,
    is_provisional: bool,
    substep_count: u32,
    sim_unit_steps: u64,
    sim_physics_steps: u64,
    state_hash: String,
    extended_state_hash: String,
    unit_contact_ticks: u64,
    applied_orders: Vec<AppliedOrderSummary>,
    effects: Vec<GameEffectRecord>,
    inputs_by_player: BTreeMap<PlayerId, TickInput>,
    snapshot: ArenaSnapshot,
    checkpoint: Option<ArenaWorldCheckpoint>,
    snapshot_save_us: u64,
}

struct ActiveRollbackTrace {
    restore_tick: u64,
    replay_from_tick: u64,
    replay_to_tick: u64,
    restore_us: u64,
    started_at: Instant,
}

struct CompletedRollbackTrace {
    restore_tick: u64,
    replay_from_tick: u64,
    replay_to_tick: u64,
    restore_us: u64,
    duration_us: u64,
}

#[cfg(any(test, feature = "test-hooks"))]
#[derive(Clone, Copy, Debug)]
struct CorruptVelocityHook {
    target_player: PlayerId,
    at_restore_tick: u64,
    delta_vx: f32,
    fired: bool,
}

/// Single-world ECS input journal & rollback observation bridge driven by stock Lightyear
/// `RollbackPlugin` (`Prepare` -> `Rollback` -> `EndRollback`) and `LightyearAvianPlugin`.
#[derive(Resource, Default)]
struct SessionInputJournal {
    enabled: bool,
    capture_checkpoints: bool,
    epoch: u64,
    origin_tick: Option<Tick>,
    base_tick: u64,
    roster: Vec<PlayerId>,
    /// Actual recorded/received inputs per player (synced from `ContiguousInputLedger`).
    actual_inputs: BTreeMap<PlayerId, BTreeMap<u64, TickInput>>,
    /// Exact inputs applied to `ArenaUnitInput` during `FixedUpdate` (for mismatch detection).
    applied_inputs: BTreeMap<PlayerId, BTreeMap<u64, TickInput>>,
    /// Whether the most recent execution of `gameplay_tick` used >= 1 predicted remote input.
    provisional_ticks: BTreeMap<u64, bool>,
    /// Post-step observations drained by `LightyearAvianSession` after `app.update()`.
    captured_steps: Vec<CapturedStep>,
    prepare_started_at: Option<Instant>,
    active_rollback: Option<ActiveRollbackTrace>,
    completed_rollbacks: Vec<CompletedRollbackTrace>,
    #[cfg(any(test, feature = "test-hooks"))]
    corrupt_velocity_hook: Option<CorruptVelocityHook>,
}

impl SessionInputJournal {
    fn reset_for_session(
        &mut self,
        epoch: u64,
        origin_tick: Tick,
        base_tick: u64,
        roster: Vec<PlayerId>,
    ) {
        self.enabled = true;
        self.epoch = epoch;
        self.origin_tick = Some(origin_tick);
        self.base_tick = base_tick;
        self.roster = roster.clone();
        self.actual_inputs.clear();
        self.applied_inputs.clear();
        for id in roster {
            self.actual_inputs.insert(id, BTreeMap::new());
            self.applied_inputs.insert(id, BTreeMap::new());
        }
        self.provisional_ticks.clear();
        self.captured_steps.clear();
        self.prepare_started_at = None;
        self.active_rollback = None;
        self.completed_rollbacks.clear();
        #[cfg(any(test, feature = "test-hooks"))]
        {
            self.corrupt_velocity_hook = None;
        }
    }

    fn resolve_input_for_tick(&self, player: PlayerId, gameplay_tick: u64) -> (TickInput, bool) {
        if let Some(actual) = self
            .actual_inputs
            .get(&player)
            .and_then(|m| m.get(&gameplay_tick))
        {
            return (actual.clone(), false);
        }
        // Prediction policy (manifest §1.6.4):
        // Held movement continues from the most recent known actual tick < gameplay_tick;
        // one-shot orders (Move, Cancel) are NEVER repeated by prediction.
        let held = self
            .actual_inputs
            .get(&player)
            .and_then(|m| m.range(..gameplay_tick).next_back())
            .map(|(_, prev)| prev.held)
            .unwrap_or_default();
        (
            TickInput {
                held,
                orders: Vec::new(),
            },
            true,
        )
    }

    fn prune_before(&mut self, keep_from_tick: u64) {
        for map in self.actual_inputs.values_mut() {
            // Retain 1 tick before keep_from_tick if needed for held-input prediction continuity.
            let split_at = keep_from_tick.saturating_sub(1);
            if split_at > 1 {
                let retained = map.split_off(&split_at);
                *map = retained;
            }
        }
        for map in self.applied_inputs.values_mut() {
            let retained = map.split_off(&keep_from_tick);
            *map = retained;
        }
        let retained_prov = self.provisional_ticks.split_off(&keep_from_tick);
        self.provisional_ticks = retained_prov;
    }
}

/// Plugin connecting [`SessionInputJournal`] to `ArenaAvianSystems` and stock Lightyear
/// `RollbackSystems` / `PredictionSystems` on the single Bevy ECS world.
struct Sr2RollbackBridgePlugin;

impl Plugin for Sr2RollbackBridgePlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<SessionInputJournal>();
        app.configure_sets(
            FixedPostUpdate,
            ArenaAvianSystems::RecordCollisions.before(PredictionSystems::UpdateHistory),
        );
        app.add_systems(
            FixedUpdate,
            apply_journal_inputs
                .in_set(ArenaAvianSystems::ApplyInputs)
                .before(ArenaAvianSystems::StepUnits),
        );
        app.add_systems(
            FixedPostUpdate,
            capture_post_step_observation
                .after(ArenaAvianSystems::RecordCollisions)
                .before(PredictionSystems::UpdateHistory),
        );
        app.add_systems(
            PreUpdate,
            before_rollback_mark_prepare
                // Check must have set the rollback flag before evaluating run_if.
                .after(RollbackSystems::RemoveDisable)
                .before(RollbackSystems::Prepare)
                .run_if(is_in_rollback),
        );
        app.add_systems(
            PreUpdate,
            before_rollback_open_gate
                .after(RollbackSystems::Prepare)
                .before(RollbackSystems::Rollback)
                .run_if(is_in_rollback),
        );
        app.add_systems(
            PreUpdate,
            after_rollback_close_gate
                .after(RollbackSystems::Rollback)
                .before(RollbackSystems::EndRollback)
                .run_if(is_in_rollback),
        );
    }
}

fn apply_journal_inputs(
    gate: Res<LockstepTickGate>,
    local_timeline: Res<LocalTimeline>,
    mut step_tick: ResMut<ArenaStepTick>,
    mut journal: ResMut<SessionInputJournal>,
    mut units: Query<(
        &PlayerUnit,
        Option<&ExtraUnitOwner>,
        &mut ArenaUnitInput,
        &mut Sr2ActionState,
    )>,
) {
    if !journal.enabled || !gate.should_step() {
        return;
    }
    let Some(origin) = journal.origin_tick else {
        return;
    };
    let raw_tick = local_timeline.tick();
    let gameplay_tick = journal
        .base_tick
        .saturating_add(u64::from(raw_tick.0.wrapping_sub(origin.0)));
    step_tick.0 = gameplay_tick;

    let mut any_predicted = false;
    let mut resolved_by_player: BTreeMap<PlayerId, TickInput> = BTreeMap::new();
    let roster = journal.roster.clone();
    for player_id in roster {
        let (resolved, predicted) = journal.resolve_input_for_tick(player_id, gameplay_tick);
        if predicted {
            any_predicted = true;
        }
        resolved_by_player.insert(player_id, resolved);
    }

    for (unit, owner, mut arena_input, mut action_state) in &mut units {
        let driver = owner.map_or(unit.id, |o| o.0);
        if let Some(inp) = resolved_by_player.get(&driver) {
            let mut effective = inp.clone();
            if owner.is_some() {
                for order in &mut effective.orders {
                    if order.units.is_empty() || order.units.contains(&driver) {
                        order.units = vec![unit.id];
                    }
                }
            }
            arena_input.tick_input = effective.clone();
            action_state.0 = Sr2TickInput(effective);
        }
    }

    for (player_id, inp) in resolved_by_player {
        journal
            .applied_inputs
            .entry(player_id)
            .or_default()
            .insert(gameplay_tick, inp);
    }
    journal
        .provisional_ticks
        .insert(gameplay_tick, any_predicted);
}

fn capture_post_step_observation(world: &mut World) {
    let should_capture = world
        .get_resource::<SessionInputJournal>()
        .is_some_and(|j| j.enabled)
        && world
            .get_resource::<LockstepTickGate>()
            .is_some_and(|g| g.should_step());
    if !should_capture {
        return;
    }

    let gameplay_tick = world.resource::<ArenaStepTick>().0;
    if gameplay_tick == 0 {
        return;
    }
    let network_tick = world.resource::<LocalTimeline>().tick().0;
    let is_replay = world.get_resource::<Rollback>().is_some();
    let substep_count = physics_substep_count(world);
    let sim_counters = *world.resource::<ArenaSimStepCounters>();
    let applied_records = world.resource_mut::<AppliedOrderLog>().drain_all();
    let stats = world.resource::<ArenaCollisionStats>().clone();
    let tick_contacts: Vec<(PlayerId, PlayerId)> = stats
        .recent_contacts
        .iter()
        .filter_map(|&(t, a, b)| (t == gameplay_tick).then_some((a, b)))
        .collect();
    let capture_cp = world.resource::<SessionInputJournal>().capture_checkpoints;
    let save_t0 = Instant::now();
    let checkpoint = capture_cp.then(|| capture_world_checkpoint(world, gameplay_tick));
    let snapshot = project_arena_snapshot(world, gameplay_tick);
    let extended_snapshot = project_extended_arena_snapshot(world, gameplay_tick);
    let state_hash = canonical_snapshot_hash_hex(&snapshot);
    let extended_state_hash = canonical_extended_snapshot_hash_hex(&extended_snapshot);
    let snapshot_save_us = Instant::now().saturating_duration_since(save_t0).as_micros() as u64;

    let (epoch, is_provisional, inputs_by_player) = {
        let journal = world.resource::<SessionInputJournal>();
        let is_prov = journal
            .provisional_ticks
            .get(&gameplay_tick)
            .copied()
            .unwrap_or(false);
        let mut inputs = BTreeMap::new();
        for &player_id in &journal.roster {
            if let Some(inp) = journal
                .applied_inputs
                .get(&player_id)
                .and_then(|m| m.get(&gameplay_tick))
            {
                inputs.insert(player_id, inp.clone());
            }
        }
        (journal.epoch, is_prov, inputs)
    };

    let mut applied_summaries = Vec::with_capacity(applied_records.len());
    let mut effects = Vec::with_capacity(applied_records.len() + tick_contacts.len());
    let mut effect_seq = 0u32;
    for rec in applied_records {
        applied_summaries.push(AppliedOrderSummary {
            tick: rec.tick,
            player: rec.player,
            order_id: rec.order_id,
            kind: rec.kind.clone(),
        });
        effects.push(GameEffectRecord {
            epoch,
            tick: rec.tick,
            source: rec.player,
            seq: effect_seq,
            effect: GameEffectKind::OrderApplied {
                order_id: rec.order_id,
                order_kind: rec.kind,
            },
        });
        effect_seq = effect_seq.saturating_add(1);
    }
    for (peer_a, peer_b) in tick_contacts {
        effects.push(GameEffectRecord {
            epoch,
            tick: gameplay_tick,
            source: peer_a.min(peer_b),
            seq: effect_seq,
            effect: GameEffectKind::UnitContact { peer_a, peer_b },
        });
        effect_seq = effect_seq.saturating_add(1);
    }

    let mut journal = world.resource_mut::<SessionInputJournal>();
    journal.captured_steps.push(CapturedStep {
        gameplay_tick,
        network_tick,
        is_replay,
        is_provisional,
        substep_count,
        sim_unit_steps: sim_counters.unit_steps,
        sim_physics_steps: sim_counters.physics_steps,
        state_hash,
        extended_state_hash,
        unit_contact_ticks: stats.unit_contact_ticks,
        applied_orders: applied_summaries,
        effects,
        inputs_by_player,
        snapshot,
        checkpoint,
        snapshot_save_us,
    });
}

fn before_rollback_mark_prepare(mut journal: ResMut<SessionInputJournal>) {
    journal.prepare_started_at = Some(Instant::now());
}

fn before_rollback_open_gate(world: &mut World) {
    let origin_and_base = world
        .get_resource::<SessionInputJournal>()
        .and_then(|j| j.origin_tick.map(|o| (o, j.base_tick)));
    let Some((origin, base_tick)) = origin_and_base else {
        return;
    };
    let now = Instant::now();
    let restore_us = world
        .resource_mut::<SessionInputJournal>()
        .prepare_started_at
        .take()
        .map_or(0, |t0| now.saturating_duration_since(t0).as_micros() as u64);
    let current_raw = world.resource::<LocalTimeline>().tick();
    let rollback_start_raw = world
        .resource::<PredictionManager>()
        .get_rollback_start_tick()
        .unwrap_or(origin);
    let restore_tick =
        base_tick.saturating_add(u64::from(rollback_start_raw.0.wrapping_sub(origin.0)));
    let replay_to_tick = base_tick.saturating_add(u64::from(current_raw.0.wrapping_sub(origin.0)));

    world.resource_mut::<LockstepTickGate>().allow_sim_step = true;
    set_physics_paused(world, false);
    if let Some(mut vtime) = world.get_resource_mut::<Time<Virtual>>() {
        vtime.set_relative_speed(1.0);
        vtime.unpause();
    }
    world.resource_mut::<AppliedOrderLog>().records.clear();

    // Test-only negative-control hook: corrupt a known body's LinearVelocity.x right after
    // stock Lightyear's `RollbackSystems::Prepare` restored state at `at_restore_tick`.
    #[cfg(any(test, feature = "test-hooks"))]
    let maybe_corrupt = {
        let mut journal = world.resource_mut::<SessionInputJournal>();
        journal.corrupt_velocity_hook.as_mut().and_then(|hook| {
            if !hook.fired && hook.at_restore_tick == restore_tick {
                hook.fired = true;
                Some((hook.target_player, hook.delta_vx))
            } else {
                None
            }
        })
    };
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some((target_player, delta_vx)) = maybe_corrupt {
        let mut q = world.query::<(&PlayerUnit, &mut LinearVelocity)>();
        for (unit, mut vel) in q.iter_mut(world) {
            if unit.id == target_player {
                vel.0.x += delta_vx;
                break;
            }
        }
    }

    let mut journal = world.resource_mut::<SessionInputJournal>();
    journal.active_rollback = Some(ActiveRollbackTrace {
        restore_tick,
        replay_from_tick: restore_tick.saturating_add(1),
        replay_to_tick,
        restore_us,
        started_at: Instant::now(),
    });
}

fn after_rollback_close_gate(world: &mut World) {
    world.resource_mut::<LockstepTickGate>().allow_sim_step = false;
    set_physics_paused(world, true);

    let mut journal = world.resource_mut::<SessionInputJournal>();
    if let Some(active) = journal.active_rollback.take() {
        let replay_us = Instant::now()
            .saturating_duration_since(active.started_at)
            .as_micros() as u64;
        journal.completed_rollbacks.push(CompletedRollbackTrace {
            restore_tick: active.restore_tick,
            replay_from_tick: active.replay_from_tick,
            replay_to_tick: active.replay_to_tick,
            restore_us: active.restore_us,
            duration_us: active.restore_us.saturating_add(replay_us),
        });
    }
}

/// Lightyear IO plugin bridging `MatchboxBridgeQueues` (`ch0`) into `Link::recv` and `Link::send`.
struct MatchboxLinkPlugin;

impl Plugin for MatchboxLinkPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<MatchboxBridgeQueues>();
        app.init_resource::<LockstepWireInbox>();
        app.add_systems(
            PreUpdate,
            (
                matchbox_receive_into_links.in_set(LinkReceiveSystems::BufferToLink),
                drain_lockstep_wire_receivers.after(MessageSystems::Receive),
            ),
        );
        app.add_systems(
            PostUpdate,
            matchbox_send_from_links.in_set(LinkSystems::Send),
        );
    }
}

fn drain_lockstep_wire_receivers(
    mut inbox: ResMut<LockstepWireInbox>,
    mut links: Query<(&RemoteId, &mut MessageReceiver<Sr2LockstepWireMsg>), With<Connected>>,
) {
    for (remote_id, mut receiver) in &mut links {
        let Some(from_player) = peer_id_to_player(remote_id) else {
            continue;
        };
        for msg in receiver.receive() {
            inbox.incoming.push((from_player, msg));
        }
    }
}

fn peer_id_to_player(remote: &RemoteId) -> Option<PlayerId> {
    match remote.0 {
        LightyearPeerId::Netcode(id) => Some(id),
        _ => None,
    }
}

fn matchbox_receive_into_links(
    mut queues: ResMut<MatchboxBridgeQueues>,
    mut links: Query<(&RemoteId, &mut Link), With<Linked>>,
) {
    let now = Instant::now();
    for (remote_id, mut link) in &mut links {
        let Some(player_id) = peer_id_to_player(remote_id) else {
            continue;
        };
        if let Some(packets) = queues.inbound.get_mut(&player_id) {
            while let Some(payload) = packets.pop_front() {
                link.recv.push(BytesMut::from(payload.as_ref()), now);
            }
        }
    }
}

fn matchbox_send_from_links(
    mut queues: ResMut<MatchboxBridgeQueues>,
    mut links: Query<(&RemoteId, &mut Link), With<Linked>>,
) {
    for (remote_id, mut link) in &mut links {
        let Some(player_id) = peer_id_to_player(remote_id) else {
            continue;
        };
        for packet in link.send.drain() {
            queues.outbound.push((player_id, packet));
        }
    }
}

fn on_p2p_started_spawn_arena(
    trigger: On<P2PStarted>,
    mut commands: Commands,
    config: Res<ArenaAvianConfig>,
    gate: Res<LockstepTickGate>,
    roster: Option<Res<AgreedRoster>>,
) {
    let Some(roster) = roster else {
        tracing::error!("P2PStarted triggered without AgreedRoster");
        return;
    };
    let start_tick = trigger.start_tick;
    let base_gameplay_tick = roster.checkpoint.as_ref().map_or(0, |cp| cp.tick);
    // In Rollback mode, FixedMain steps start_tick immediately after P2PStarted -> origin = start_tick - 1.
    // In strict Lockstep mode, LockstepTickGate blocks that initial unconfirmed step -> origin = start_tick,
    // so gameplay tick `base + 1` executes on raw tick start_tick + 1 once all peers' actual inputs arrive.
    let origin_tick = if gate.enabled {
        start_tick
    } else {
        Tick(start_tick.0.wrapping_sub(1))
    };
    commands.insert_resource(SessionOriginTick {
        raw_origin: origin_tick,
        base_gameplay_tick,
    });
    commands.insert_resource(ArenaStepTick(base_gameplay_tick));
    commands.insert_resource(P2PReadyMarker { start_tick });

    spawn_arena_static_geometry(&mut commands, config.arena_half_extent);

    if let Some(cp) = &roster.checkpoint {
        commands.insert_resource(cp.collision_stats.clone());
        let mut ordered = cp.players.clone();
        ordered.sort_unstable_by_key(|p| p.id);
        for player in &ordered {
            let hash = PLAYER_INPUT_HASH_BASE | u64::from(player.slot);
            let mut prespawned = PreSpawned::new(hash);
            let is_local = player.id == roster.local_id;
            if !is_local {
                if let Some(&link_entity) = roster.peer_links.get(&player.id) {
                    prespawned = prespawned.for_receiver(link_entity);
                } else {
                    tracing::error!(
                        player_id = player.id,
                        "missing P2P link entity for remote peer in checkpoint activation"
                    );
                    continue;
                }
            }
            let mut entity_cmd = commands.spawn((
                player_unit_bundle_from_checkpoint(player),
                DeterministicPredicted {
                    skip_despawn: true,
                    enable_rollback_after: 0,
                },
                Sr2ActionState::default(),
                Sr2InputBuffer::default(),
                prespawned,
            ));
            if is_local {
                entity_cmd.insert(LocalInputMarker);
            }
        }
        return;
    }

    for pose in &roster.poses {
        let hash = PLAYER_INPUT_HASH_BASE | u64::from(pose.slot);
        let mut prespawned = PreSpawned::new(hash);
        let is_local = pose.id == roster.local_id;
        if !is_local {
            if let Some(&link_entity) = roster.peer_links.get(&pose.id) {
                prespawned = prespawned.for_receiver(link_entity);
            } else {
                tracing::error!(player_id = pose.id, "missing P2P link entity for remote peer");
                continue;
            }
        }

        let mut entity_cmd = commands.spawn((
            player_unit_bundle(pose),
            DeterministicPredicted {
                skip_despawn: true,
                enable_rollback_after: 0,
            },
            Sr2ActionState::default(),
            Sr2InputBuffer::default(),
            prespawned,
        ));
        if is_local {
            entity_cmd.insert(LocalInputMarker);
        }
    }

    // Spawn any deterministic extra controlled Avian units (Task 1.6.6 unit-count scaling).
    for (owner_id, pose) in &roster.extra_poses {
        commands.spawn((
            player_unit_bundle(pose),
            ExtraUnitOwner(*owner_id),
            DeterministicPredicted {
                skip_despawn: true,
                enable_rollback_after: 0,
            },
            Sr2ActionState::default(),
            Sr2InputBuffer::default(),
        ));
    }
}

/// Diagnostic telemetry exposed alongside [`GameSession`] for harnesses and Web smoke checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LightyearSessionDiagnostics {
    pub state: SessionState,
    pub room_id: String,
    pub local_player_id: Option<PlayerId>,
    pub host_player_id: Option<PlayerId>,
    pub is_host: bool,
    pub epoch: u64,
    pub peer_count: usize,
    pub connected_peers: Vec<PlayerId>,
    pub roster: Vec<PlayerId>,
    pub initial_state_hash: Option<String>,
    pub ch1_handshake_complete: bool,
    pub p2p_started: bool,
    pub p2p_start_tick: Option<u32>,
    pub substep_count: u32,
    pub sim_unit_steps: u64,
    pub sim_physics_steps: u64,
    pub signaling_status: SignalingStatus,
    pub signaling_error: Option<String>,
    pub last_error: Option<String>,
    pub traffic: DualChannelTraffic,
    pub collision_stats: ArenaCollisionStats,
    pub state_hash: Option<String>,
    pub extended_state_hash: Option<String>,
    pub lockstep_paused: bool,
    pub lockstep_waiting_for_tick: Option<u64>,
    pub lockstep_pause_count: u64,
    pub lockstep_total_pause_ms: u64,
    pub lockstep_polls_while_paused: u64,
    pub lockstep_tick_records_dropped: u64,
    pub lockstep_pauses_dropped: u64,
    pub rollback_count: u64,
    pub total_replayed_ticks: u64,
    pub max_rollback_depth: u64,
    pub total_rollback_duration_us: u64,
    pub max_rollback_duration_us: u64,
    pub confirm_latency_samples: u64,
    pub max_confirm_latency_ms: u64,
    pub sum_confirm_latency_ms: u64,
    pub cancelled_speculative_event_count: u64,
    pub confirmed_effect_count: u64,
    pub rollback_corrections_dropped: u64,
    pub confirmed_effects_dropped: u64,
    pub prediction_window_pause_count: u64,
    pub history_overflow_count: u64,
    pub ledger_stats: LedgerStats,
    pub dynamic_stats: DynamicRoomStats,
}

struct ActiveLockstepPause {
    pause_index: u64,
    paused_at_tick: u64,
    waiting_for_tick: u64,
    missing_peers: Vec<PlayerId>,
    reason: String,
    started_at: Instant,
    polls_during_pause: u64,
    advance_calls_during_pause: u64,
}

/// Real headless Lightyear `0.31.0` + Avian 3D `0.8.0` P2P session implementing [`GameSession`].
pub struct LightyearAvianSession {
    config: LightyearSessionConfig,
    state: SessionState,
    room_id: String,
    epoch: u64,
    is_offline_solo: bool,
    last_step_ms: f32,
    last_error: Option<String>,
    transport: Option<MatchboxP2PTransport>,
    app: Option<App>,
    connect_started_at: Option<Instant>,
    ready_started_at: Option<Instant>,
    last_poll_at: Option<Instant>,

    // ch1 pre-game handshake state
    local_player_id: Option<PlayerId>,
    local_assigned_at: Option<Instant>,
    local_handshake: Option<ControlHandshake>,
    hello_sent_to: BTreeSet<PeerId>,
    remote_hellos: BTreeMap<PlayerId, ControlHandshake>,
    local_roster: Option<Vec<PlayerId>>,
    local_poses: Option<Vec<SpawnPose>>,
    local_initial_hash: Option<String>,
    roster_confirm_sent_to: BTreeSet<PlayerId>,
    remote_confirms: BTreeMap<PlayerId, (Vec<PlayerId>, String)>,
    ch1_handshake_complete: bool,
    p2p_start_triggered: bool,
    p2p_start_tick: Option<Tick>,
    peer_links: BTreeMap<PlayerId, Entity>,

    // Strict Lockstep state (active only when sync_mode == SyncMode::Lockstep)
    lockstep_ledger: Option<ContiguousInputLedger>,
    #[cfg(any(test, feature = "test-hooks"))]
    lockstep_fault_injector: Option<TransportFaultInjector>,
    #[cfg(any(test, feature = "test-hooks"))]
    lockstep_delivery_log: VecDeque<FaultDeliveryEvent>,
    #[cfg(any(test, feature = "test-hooks"))]
    lockstep_delivery_log_dropped: u64,
    lockstep_executed_tick: u64,
    lockstep_accumulator: Duration,
    lockstep_last_nack_at: Option<Instant>,
    lockstep_last_batch_resend_at: Option<Instant>,
    lockstep_active_pause: Option<ActiveLockstepPause>,
    lockstep_completed_pause_count: u64,
    lockstep_completed_pause_ms: u64,
    lockstep_pauses: VecDeque<LockstepPauseRecord>,
    lockstep_pauses_dropped: u64,
    lockstep_polls_while_paused: u64,
    lockstep_tick_records: VecDeque<LockstepTickRecord>,
    lockstep_tick_records_dropped: u64,
    rollback_corrections: VecDeque<RollbackCorrectionRecord>,
    rollback_corrections_dropped: u64,
    rollback_count: u64,
    total_replayed_ticks: u64,
    max_rollback_depth: u64,
    total_rollback_duration_us: u64,
    max_rollback_duration_us: u64,
    confirm_latency_samples: u64,
    max_confirm_latency_ms: u64,
    sum_confirm_latency_ms: u64,
    cancelled_speculative_event_count: u64,
    confirmed_effects: VecDeque<GameEffectRecord>,
    confirmed_effects_dropped: u64,
    confirmed_effect_count: u64,
    prediction_window_pause_count: u64,
    history_overflow_count: u64,

    // Ready-state projections and confirmation-gated event queue
    cached_snapshot: Option<ArenaSnapshot>,
    cached_progress: Option<Progress>,
    cached_state_hash: Option<String>,
    cached_extended_state_hash: Option<String>,
    /// Speculative Task 1.6.5 effects staged per tick until `tick <= confirmed` (replaced on replay).
    staged_effects_by_tick: BTreeMap<u64, Vec<GameEffectRecord>>,
    /// Timestamp when each gameplay tick was first calculated (for confirmation latency telemetry).
    tick_first_calculated_at: BTreeMap<u64, Instant>,
    /// Bounded FIFO window of orders already promoted to `ready_events` (prevents duplicate publication).
    published_orders: PublishedOrderWindow,
    ready_events: Vec<GameEvent>,

    // Task 1.6.3 dynamic room membership & epoch coordination state
    confirmed_history: ConfirmedWorldHistory,
    staged_checkpoints_by_tick:
        BTreeMap<u64, (ArenaWorldCheckpoint, BTreeMap<PlayerId, TickInput>)>,
    epoch_transitions: VecDeque<EpochTransitionRecord>,
    dynamic_stats: DynamicRoomStats,
    late_join_client: Option<dynamic_room::LateJoinClientState>,
    active_proposal: Option<dynamic_room::ActiveEpochProposal>,
    active_recovery: Option<dynamic_room::ActiveRecoveryTracker>,
    pending_epoch_activation: Option<dynamic_room::PendingEpochActivation>,
    pending_join_queue: BTreeSet<PlayerId>,
    outstanding_catchups: BTreeMap<PlayerId, (u64, String, String)>,
    previously_departed_players: BTreeSet<PlayerId>,
    graceful_departures: BTreeSet<PlayerId>,
    locally_disconnected_players: BTreeSet<PlayerId>,
    committed_target_epoch: u64,
    deferred_epoch_commit: Option<dynamic_room::DeferredEpochCommit>,
    buffered_recovery_reports: BTreeMap<u64, BTreeMap<PlayerId, dynamic_room::PeerRecoveryReport>>,
    next_epoch_ch0_buffer: dynamic_room::NextEpochCh0Buffer,
    transition_held_input: Option<MoveInput>,
    transition_pending_orders: VecDeque<TickOrder>,
    perf: metrics::PerfMetricsCollector,
}

impl LightyearAvianSession {
    pub fn new(config: LightyearSessionConfig) -> Self {
        let history_window = config.lockstep_history_window;
        Self {
            config,
            state: SessionState::Idle,
            room_id: String::new(),
            epoch: 0,
            is_offline_solo: false,
            last_step_ms: 0.0,
            last_error: None,
            transport: None,
            app: None,
            connect_started_at: None,
            ready_started_at: None,
            last_poll_at: None,
            local_player_id: None,
            local_assigned_at: None,
            local_handshake: None,
            hello_sent_to: BTreeSet::new(),
            remote_hellos: BTreeMap::new(),
            local_roster: None,
            local_poses: None,
            local_initial_hash: None,
            roster_confirm_sent_to: BTreeSet::new(),
            remote_confirms: BTreeMap::new(),
            ch1_handshake_complete: false,
            p2p_start_triggered: false,
            p2p_start_tick: None,
            peer_links: BTreeMap::new(),
            lockstep_ledger: None,
            #[cfg(any(test, feature = "test-hooks"))]
            lockstep_fault_injector: None,
            #[cfg(any(test, feature = "test-hooks"))]
            lockstep_delivery_log: VecDeque::new(),
            #[cfg(any(test, feature = "test-hooks"))]
            lockstep_delivery_log_dropped: 0,
            lockstep_executed_tick: 0,
            lockstep_accumulator: Duration::ZERO,
            lockstep_last_nack_at: None,
            lockstep_last_batch_resend_at: None,
            lockstep_active_pause: None,
            lockstep_completed_pause_count: 0,
            lockstep_completed_pause_ms: 0,
            lockstep_pauses: VecDeque::new(),
            lockstep_pauses_dropped: 0,
            lockstep_polls_while_paused: 0,
            lockstep_tick_records: VecDeque::new(),
            lockstep_tick_records_dropped: 0,
            rollback_corrections: VecDeque::new(),
            rollback_corrections_dropped: 0,
            rollback_count: 0,
            total_replayed_ticks: 0,
            max_rollback_depth: 0,
            total_rollback_duration_us: 0,
            max_rollback_duration_us: 0,
            confirm_latency_samples: 0,
            max_confirm_latency_ms: 0,
            sum_confirm_latency_ms: 0,
            cancelled_speculative_event_count: 0,
            confirmed_effects: VecDeque::new(),
            confirmed_effects_dropped: 0,
            confirmed_effect_count: 0,
            prediction_window_pause_count: 0,
            history_overflow_count: 0,
            cached_snapshot: None,
            cached_progress: None,
            cached_state_hash: None,
            cached_extended_state_hash: None,
            staged_effects_by_tick: BTreeMap::new(),
            tick_first_calculated_at: BTreeMap::new(),
            published_orders: PublishedOrderWindow::default(),
            ready_events: Vec::new(),
            confirmed_history: ConfirmedWorldHistory::new(history_window),
            staged_checkpoints_by_tick: BTreeMap::new(),
            epoch_transitions: VecDeque::new(),
            dynamic_stats: DynamicRoomStats::default(),
            late_join_client: None,
            active_proposal: None,
            active_recovery: None,
            pending_epoch_activation: None,
            pending_join_queue: BTreeSet::new(),
            outstanding_catchups: BTreeMap::new(),
            previously_departed_players: BTreeSet::new(),
            graceful_departures: BTreeSet::new(),
            locally_disconnected_players: BTreeSet::new(),
            committed_target_epoch: 0,
            deferred_epoch_commit: None,
            buffered_recovery_reports: BTreeMap::new(),
            next_epoch_ch0_buffer: dynamic_room::NextEpochCh0Buffer::default(),
            transition_held_input: None,
            transition_pending_orders: VecDeque::new(),
            perf: metrics::PerfMetricsCollector::default(),
        }
    }

    pub fn config(&self) -> &LightyearSessionConfig {
        &self.config
    }

    /// Returns `true` when running offline Solo mode (single Avian 3D world, no signaling/WebRTC).
    pub fn is_offline_solo(&self) -> bool {
        self.is_offline_solo
    }

    /// Active room identifier (empty when `Idle`).
    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    /// Configured signaling server URL.
    pub fn signaling_url(&self) -> &str {
        &self.config.signaling_url
    }

    /// Updates signaling URL for the next `join()` call.
    pub fn set_signaling_url(&mut self, signaling_url: impl Into<String>) {
        let trimmed = signaling_url.into().trim().to_string();
        if !trimmed.is_empty() {
            self.config.signaling_url = trimmed;
        }
    }

    /// Updates configured simulation tick rate (takes effect on next solo/room start).
    pub fn set_tick_rate_hz(&mut self, tick_rate_hz: u32) {
        self.config.tick_rate_hz = tick_rate_hz.clamp(1, 240);
    }

    /// Fractional fixed-step accumulator in `0.0..=1.0` for smooth visual interpolation.
    pub fn render_alpha(&self) -> f32 {
        let fixed = self.fixed_tick_duration().as_secs_f32();
        if fixed <= f32::EPSILON {
            0.0
        } else {
            (self.lockstep_accumulator.as_secs_f32() / fixed).clamp(0.0, 1.0)
        }
    }

    /// Last measured simulation step time in milliseconds.
    pub fn last_step_ms(&self) -> f32 {
        self.last_step_ms
    }

    /// Latest cached canonical state hash while `Ready`.
    pub fn state_hash(&self) -> Option<&str> {
        (self.state == SessionState::Ready)
            .then_some(self.cached_state_hash.as_deref())
            .flatten()
    }

    /// Latest cached extended canonical state hash while `Ready`.
    pub fn extended_state_hash(&self) -> Option<&str> {
        (self.state == SessionState::Ready)
            .then_some(self.cached_extended_state_hash.as_deref())
            .flatten()
    }

    /// Returns `(body_yaw, aim_target_yaw)` for each active robot in the live Avian ECS world.
    pub fn player_body_yaws(&mut self) -> BTreeMap<PlayerId, (f32, f32)> {
        let mut out = BTreeMap::new();
        if self.state != SessionState::Ready {
            return out;
        }
        if let Some(app) = self.app.as_mut() {
            let world = app.world_mut();
            let mut query = world.query::<(&PlayerUnit, &UnitControlState)>();
            for (unit, control) in query.iter(world) {
                out.insert(unit.id, (control.body_yaw, control.aim_target_yaw));
            }
        }
        out
    }

    /// Starts an offline Solo session on the single Avian 3D world without connecting to signaling.
    ///
    /// Used when launching the graphical client without `--room` or returning to Solo via `LeaveRoom`.
    pub fn start_offline_solo(&mut self, room: &str) -> Result<(), SessionError> {
        if self.state != SessionState::Idle {
            self.leave();
        }
        self.config.validate()?;
        self.reset_internal_state();
        self.epoch += 1;
        let trimmed = room.trim();
        self.room_id = if trimmed.is_empty() {
            sr2_protocol::DEFAULT_ROOM_ID.to_string()
        } else {
            trimmed.to_string()
        };
        self.is_offline_solo = true;
        self.transport = None;
        self.local_player_id = Some(self.config.player_id_override.unwrap_or(0x5010_0001));
        let now = Instant::now();
        self.connect_started_at = Some(now);
        self.last_poll_at = Some(now);
        self.start_solo_dynamic_epoch(
            self.epoch,
            None,
            "offline_solo",
            Vec::new(),
            None,
            Vec::new(),
            now,
        );
        Ok(())
    }

    /// Fixed-roster comparison only. Submit at the original wall-clock instant,
    /// assigning an immutable tick instead of compressing several changes into
    /// the next open input slot when a lockstep peer has fallen behind.
    #[cfg(feature = "test-hooks")]
    pub fn submit_benchmark_action(&mut self, tick: u64, cmd: Command) -> Result<(), SessionError> {
        if self.state != SessionState::Ready || self.config.dynamic_membership {
            return Err(SessionError::NotReady);
        }
        let latest = self.lockstep_ledger.as_ref().ok_or(SessionError::NotReady)?.latest_local_tick();
        let mut inbox = self.app.as_mut().ok_or(SessionError::NotReady)?
            .world_mut().resource_mut::<LocalCommandInbox>();
        if tick <= latest || inbox.scheduled.contains_key(&tick) || inbox.scheduled.len() >= 512 {
            return Err(SessionError::Rejected(format!("invalid benchmark input tick {tick}, latest={latest}")));
        }
        let (kind, order) = match cmd {
            Command::MoveOrder { id, .. } => (CommandLatencyKind::RtsOrder, Some(id)),
            Command::Input(_) => (CommandLatencyKind::DirectControl, None),
        };
        self.perf.record_submit(kind, tick, order, Instant::now());
        inbox.scheduled.insert(tick, cmd);
        Ok(())
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn is_lockstep(&self) -> bool {
        self.config.sync_mode == SyncMode::Lockstep
    }

    pub fn is_lockstep_paused(&self) -> bool {
        self.lockstep_active_pause.is_some()
    }

    /// Real internal simulation & Avian physics step counters from the Bevy ECS world.
    pub fn sim_step_counters(&self) -> ArenaSimStepCounters {
        self.app
            .as_ref()
            .and_then(|app| app.world().get_resource::<ArenaSimStepCounters>())
            .copied()
            .unwrap_or_default()
    }

    /// Submits a full protocol [`TickOrder`] (including `Cancel` and variable `UnitId` groups).
    pub fn submit_tick_order(&mut self, order: TickOrder) -> Result<(), SessionError> {
        if self.state != SessionState::Ready {
            return Err(SessionError::NotReady);
        }
        if self.pending_epoch_activation.is_some() || self.active_recovery.is_some() {
            self.transition_pending_orders.push_back(order);
            return Ok(());
        }
        let app = self.app.as_mut().ok_or(SessionError::NotReady)?;
        let mut inbox = app.world_mut().resource_mut::<LocalCommandInbox>();
        inbox.pending_orders.push_back(order);
        Ok(())
    }

    /// Completed (within the bounded ring) and, if currently paused, active pause record.
    pub fn lockstep_pauses(&self) -> Vec<LockstepPauseRecord> {
        let mut out: Vec<LockstepPauseRecord> = self.lockstep_pauses.iter().cloned().collect();
        if let Some(active) = self.active_pause_record(Instant::now()) {
            out.push(active);
        }
        out
    }

    /// Drains all completed [`LockstepPauseRecord`] entries from the bounded live ring
    /// without losing historical totals tracked by `diagnostics()`.
    pub fn drain_lockstep_pauses(&mut self) -> Vec<LockstepPauseRecord> {
        self.lockstep_pauses.drain(..).collect()
    }

    pub fn lockstep_pauses_dropped(&self) -> u64 {
        self.lockstep_pauses_dropped
    }

    fn active_pause_record(&self, now: Instant) -> Option<LockstepPauseRecord> {
        let active = self.lockstep_active_pause.as_ref()?;
        let origin = self.ready_started_at?;
        Some(LockstepPauseRecord {
            pause_index: active.pause_index,
            paused_at_tick: active.paused_at_tick,
            waiting_for_tick: active.waiting_for_tick,
            missing_peers: active.missing_peers.clone(),
            reason: active.reason.clone(),
            start_wall_ms: active
                .started_at
                .saturating_duration_since(origin)
                .as_millis() as u64,
            end_wall_ms: None,
            duration_ms: now.saturating_duration_since(active.started_at).as_millis() as u64,
            polls_during_pause: active.polls_during_pause,
            advance_calls_during_pause: active.advance_calls_during_pause,
        })
    }

    /// Bounded live ring of recent post-step Lockstep tick records (without cloning).
    pub fn lockstep_tick_records(&self) -> &VecDeque<LockstepTickRecord> {
        &self.lockstep_tick_records
    }

    /// Drains all buffered post-step Lockstep tick records (streaming consumers call this
    /// incrementally to capture every executed tick with O(1) live session memory).
    pub fn drain_lockstep_tick_records(&mut self) -> Vec<LockstepTickRecord> {
        self.lockstep_tick_records.drain(..).collect()
    }

    /// Number of oldest [`LockstepTickRecord`] entries evicted because the live ring reached
    /// `config.lockstep_tick_record_cap` before a consumer drained it.
    pub fn lockstep_tick_records_dropped(&self) -> u64 {
        self.lockstep_tick_records_dropped
    }

    /// Bounded live ring of recent stock Lightyear rollback correction records.
    pub fn rollback_corrections(&self) -> &VecDeque<RollbackCorrectionRecord> {
        &self.rollback_corrections
    }

    /// Drains all buffered [`RollbackCorrectionRecord`] entries.
    pub fn drain_rollback_corrections(&mut self) -> Vec<RollbackCorrectionRecord> {
        self.rollback_corrections.drain(..).collect()
    }

    /// Bounded live ring of confirmed Task 1.6.5 irreversible gameplay effects.
    pub fn confirmed_effects(&self) -> &VecDeque<GameEffectRecord> {
        &self.confirmed_effects
    }

    /// Drains all buffered confirmed Task 1.6.5 [`GameEffectRecord`] entries.
    pub fn drain_confirmed_effects(&mut self) -> Vec<GameEffectRecord> {
        self.confirmed_effects.drain(..).collect()
    }

    fn push_confirmed_effect(&mut self, record: GameEffectRecord) {
        self.confirmed_effect_count += 1;
        if self.confirmed_effects.len() >= DEFAULT_CONFIRMED_EFFECT_CAP {
            self.confirmed_effects.pop_front();
            self.confirmed_effects_dropped += 1;
        }
        self.confirmed_effects.push_back(record);
    }

    pub fn ledger_stats(&self) -> LedgerStats {
        self.lockstep_ledger
            .as_ref()
            .map(ContiguousInputLedger::stats)
            .unwrap_or_default()
    }

    pub fn lockstep_ledger(&self) -> Option<&ContiguousInputLedger> {
        self.lockstep_ledger.as_ref()
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn delivery_log(&self) -> &VecDeque<FaultDeliveryEvent> {
        if let Some(inj) = &self.lockstep_fault_injector {
            inj.delivery_log()
        } else {
            &self.lockstep_delivery_log
        }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn drain_delivery_log(&mut self) -> Vec<FaultDeliveryEvent> {
        if let Some(inj) = self.lockstep_fault_injector.as_mut() {
            inj.drain_delivery_log()
        } else {
            self.lockstep_delivery_log.drain(..).collect()
        }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn delivery_log_dropped(&self) -> u64 {
        if let Some(inj) = &self.lockstep_fault_injector {
            inj.delivery_log_dropped()
        } else {
            self.lockstep_delivery_log_dropped
        }
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn app_impairment_stats(&self) -> Option<AppImpairmentStats> {
        self.lockstep_fault_injector
            .as_ref()
            .map(|inj| inj.app_impairment_stats().clone())
    }

    /// Test-only STATE-13 divergence injection hook: shifts `target_player`'s Avian `Position.x`
    /// locally without modifying inputs so the independent verifier must detect exact divergence.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn corrupt_player_position_for_state13(
        &mut self,
        target_player: PlayerId,
        delta_x: f32,
    ) -> bool {
        let Some(app) = self.app.as_mut() else {
            return false;
        };
        let world = app.world_mut();
        let mut q = world.query::<(&PlayerUnit, &mut Position)>();
        for (unit, mut pos) in q.iter_mut(world) {
            if unit.id == target_player {
                pos.0.x += delta_x;
                return true;
            }
        }
        false
    }

    /// Computes per-peer history memory footprint & serialized payload sizes (Task 1.6.6).
    pub fn memory_footprint(&self) -> MemoryFootprintStats {
        let entity_count = self
            .local_roster
            .as_ref()
            .map_or(0, Vec::len)
            .saturating_add(self.config.extra_units);
        let history_window_ticks = usize::from(self.rollback_history_cap());

        // Estimated bytes of confirmed checkpoints + staged checkpoints.
        let snapshot_serialized_bytes = self
            .cached_snapshot
            .as_ref()
            .map_or(0, metrics::serialized_json_len);
        let checkpoint_serialized_bytes = self
            .confirmed_history
            .latest_checkpoint()
            .map_or(self.perf.last_checkpoint_bytes, metrics::serialized_json_len);
        let state_history_est_bytes = self
            .confirmed_history
            .len()
            .saturating_add(self.staged_checkpoints_by_tick.len())
            .saturating_mul(checkpoint_serialized_bytes.max(snapshot_serialized_bytes));

        // Documented estimate of Lightyear's internal PredictionHistory buffers per dynamic entity
        // (Position + Rotation + LinearVelocity + AngularVelocity + UnitControlState ≈ 256 B/tick/entity).
        let lightyear_component_history_est_bytes = if self.is_lockstep() {
            0
        } else {
            history_window_ticks
                .saturating_mul(entity_count)
                .saturating_mul(256)
        };

        // Estimated bytes of ContiguousInputLedger + SessionInputJournal input maps.
        let ledger_entries = self.lockstep_ledger.as_ref().map_or(0, |l| {
            l.retained_tick_count()
        });
        let journal_bytes = self.app.as_ref().map_or(0, |app| {
            let j = app.world().resource::<SessionInputJournal>();
            metrics::estimate_player_input_map_bytes(&j.actual_inputs)
                + metrics::estimate_player_input_map_bytes(&j.applied_inputs)
        });
        let input_ledger_bytes = ledger_entries
            .saturating_mul(std::mem::size_of::<TickInput>() + 48)
            .saturating_add(journal_bytes);

        // Estimated bytes of hash/tick records, rollback corrections, effects, and pauses.
        let tick_rec_bytes = self
            .lockstep_tick_records
            .len()
            .saturating_mul(std::mem::size_of::<LockstepTickRecord>() + snapshot_serialized_bytes + 128);
        let rb_bytes = self
            .rollback_corrections
            .len()
            .saturating_mul(std::mem::size_of::<RollbackCorrectionRecord>() + 256);
        let eff_bytes = self
            .confirmed_effects
            .len()
            .saturating_mul(std::mem::size_of::<GameEffectRecord>());
        let pause_bytes = self
            .lockstep_pauses
            .len()
            .saturating_mul(std::mem::size_of::<LockstepPauseRecord>() + 64);
        let hash_record_history_bytes = tick_rec_bytes + rb_bytes + eff_bytes + pause_bytes;

        let total_history_bytes = state_history_est_bytes
            + lightyear_component_history_est_bytes
            + input_ledger_bytes
            + hash_record_history_bytes;

        MemoryFootprintStats {
            state_history_est_bytes,
            lightyear_component_history_est_bytes,
            input_ledger_bytes,
            hash_record_history_bytes,
            total_history_bytes,
            snapshot_serialized_bytes,
            checkpoint_serialized_bytes,
            entity_count,
            history_window_ticks,
        }
    }

    /// Returns per-peer monotonic command latency, CPU timing, rollback, and memory telemetry.
    pub fn perf_metrics(&self) -> SessionPerfMetrics {
        self.perf.snapshot(self.memory_footprint())
    }

    pub fn initial_spawn_poses(&self) -> Option<&[SpawnPose]> {
        self.local_poses.as_deref()
    }

    /// Pumps the underlying Matchbox socket without altering session state or advancing gameplay.
    /// Useful after `SessionState::Failed` so queued `ch1` `Reject` frames flush cleanly before exit.
    pub fn flush_transport(&mut self) {
        if let Some(transport) = self.transport.as_mut() {
            let _ = transport.poll();
        }
    }

    pub fn diagnostics(&self) -> LightyearSessionDiagnostics {
        let (peer_count, signaling_status, signaling_error, traffic) = match &self.transport {
            Some(t) => (
                t.peer_count(),
                t.signaling_status(),
                t.signaling_error().map(ToOwned::to_owned),
                t.traffic(),
            ),
            None => (
                0,
                SignalingStatus::Offline,
                None,
                DualChannelTraffic::default(),
            ),
        };
        let collision_stats = self
            .app
            .as_ref()
            .and_then(|app| app.world().get_resource::<ArenaCollisionStats>())
            .cloned()
            .unwrap_or_default();
        let sim_counters = self.sim_step_counters();
        let substep_count = self
            .app
            .as_ref()
            .map(|app| physics_substep_count(app.world()))
            .unwrap_or(0);
        let active_pause_ms = self
            .lockstep_active_pause
            .as_ref()
            .map_or(0, |a| Instant::now().saturating_duration_since(a.started_at).as_millis() as u64);
        let total_pause_count =
            self.lockstep_completed_pause_count + u64::from(self.lockstep_active_pause.is_some());
        let total_pause_ms = self.lockstep_completed_pause_ms + active_pause_ms;

        let mut dynamic_stats = self.dynamic_stats;
        if let Some(t) = &self.transport {
            dynamic_stats.stale_disconnected_packets_dropped =
                t.stale_disconnected_packets_dropped();
        }

        LightyearSessionDiagnostics {
            state: self.state,
            room_id: self.room_id.clone(),
            local_player_id: self.local_player_id,
            host_player_id: self.host_player_id(),
            is_host: self.is_host(),
            epoch: self.epoch,
            peer_count,
            connected_peers: self
                .transport
                .as_ref()
                .map(|t| t.connected_player_ids())
                .unwrap_or_default(),
            roster: self.local_roster.clone().unwrap_or_default(),
            initial_state_hash: self.local_initial_hash.clone(),
            ch1_handshake_complete: self.ch1_handshake_complete,
            p2p_started: self.p2p_start_tick.is_some(),
            p2p_start_tick: self.p2p_start_tick.map(|t| t.0),
            substep_count,
            sim_unit_steps: sim_counters.unit_steps,
            sim_physics_steps: sim_counters.physics_steps,
            signaling_status,
            signaling_error,
            last_error: self.last_error.clone(),
            traffic,
            collision_stats,
            state_hash: self.cached_state_hash.clone(),
            extended_state_hash: self.cached_extended_state_hash.clone(),
            lockstep_paused: self.lockstep_active_pause.is_some(),
            lockstep_waiting_for_tick: self
                .lockstep_active_pause
                .as_ref()
                .map(|p| p.waiting_for_tick),
            lockstep_pause_count: total_pause_count,
            lockstep_total_pause_ms: total_pause_ms,
            lockstep_polls_while_paused: self.lockstep_polls_while_paused,
            lockstep_tick_records_dropped: self.lockstep_tick_records_dropped,
            lockstep_pauses_dropped: self.lockstep_pauses_dropped,
            rollback_count: self.rollback_count,
            total_replayed_ticks: self.total_replayed_ticks,
            max_rollback_depth: self.max_rollback_depth,
            total_rollback_duration_us: self.total_rollback_duration_us,
            max_rollback_duration_us: self.max_rollback_duration_us,
            confirm_latency_samples: self.confirm_latency_samples,
            max_confirm_latency_ms: self.max_confirm_latency_ms,
            sum_confirm_latency_ms: self.sum_confirm_latency_ms,
            cancelled_speculative_event_count: self.cancelled_speculative_event_count,
            confirmed_effect_count: self.confirmed_effect_count,
            rollback_corrections_dropped: self.rollback_corrections_dropped,
            confirmed_effects_dropped: self.confirmed_effects_dropped,
            prediction_window_pause_count: self.prediction_window_pause_count,
            history_overflow_count: self.history_overflow_count,
            ledger_stats: self.ledger_stats(),
            dynamic_stats,
        }
    }

    fn fixed_tick_duration(&self) -> Duration {
        Duration::from_secs_f64(1.0 / f64::from(self.config.tick_rate_hz))
    }

    /// Stock Lightyear `PredictionHistory` retention horizon (defaults to 32 ticks, preserving
    /// baseline behavior; explicit benchmark sweeps can configure 16 or 32 via `state_history_ticks`).
    fn rollback_history_cap(&self) -> u16 {
        self.config
            .state_history_ticks
            .max(self.config.prediction_window_ticks)
            .max(16)
    }

    fn build_headless_app(&self, room: &str) -> App {
        let tick_duration = self.fixed_tick_duration();
        let room_seed = self.config.effective_room_seed(room);
        let is_lockstep = self.is_lockstep();
        let history_cap = self.rollback_history_cap();

        let mut app = App::new();
        app.add_plugins((
            TaskPoolPlugin::default(),
            TimePlugin,
            TransformPlugin,
            StatesPlugin,
        ));

        // Explicit manual time stepping so poll() never advances gameplay ticks during Ready.
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
        app.insert_resource(Time::<Fixed>::from_duration(tick_duration));

        // Modular Lightyear 0.31.0 P2P client stack (no lightyear umbrella, no lightyear_web,
        // no lightyear_raw_connection, no LocalAddr).
        app.add_plugins((
            SyncClientPlugin,
            CorePlugins { tick_duration },
            TransportPlugin,
            MessagePlugin,
            ConnectionPlugin,
            P2PProtocolPlugin,
            LightyearRepliconBackend,
            PredictionMarkerPlugin,
            P2PSessionPlugin,
            LightyearRepliconClientBackend,
            PredictionPlugin,
            DeterministicReplicationPlugin,
        ));

        // Replicon's MetadataPlugin registers the reliable channel, but only its optional
        // late-join plugin wires the transport direction. Our custom epoch protocol uses
        // the same sender metadata on both peers. Reusing this registration preserves its ID.
        app.add_channel::<lightyear_replication::metadata::MetadataChannel>(ChannelSettings::default())
            .add_direction(NetworkDirection::Bidirectional);

        // Register SR2's ch0 unordered-unreliable channel & wire message for contiguous
        // per-tick Lockstep & Rollback input exchange and NACK/repair gap recovery on Lightyear Link.
        app.add_channel::<Sr2LockstepChannel>(ChannelSettings {
            mode: ChannelMode::UnorderedUnreliable,
            ..Default::default()
        })
        .add_direction(NetworkDirection::Bidirectional);
        app.register_message::<Sr2LockstepWireMsg>()
            .add_direction(NetworkDirection::Bidirectional);

        app.add_plugins(MatchboxLinkPlugin);
        app.init_resource::<LocalCommandInbox>();

        // Avian 3D + Lightyear rollback integration (deterministic input-only P2P:
        // register only prediction histories, without delayed interpolation or visual correction).
        app.add_plugins(LightyearAvianPlugin {
            replication_mode: AvianReplicationMode::Position {
                sync_to_transform: false,
            },
            register_physics_components: false,
            rollback_resources: true,
            ..Default::default()
        });
        app.insert_resource(ArenaAvianConfig::new(self.config.tick_rate_hz, room_seed));
        app.add_plugins(ArenaAvianPlugin::for_lightyear());
        app.add_plugins(Sr2RollbackBridgePlugin);
        app.world_mut()
            .resource_mut::<SessionInputJournal>()
            .capture_checkpoints = self.config.dynamic_membership;

        // Gate ArenaAvianSystems and pause Avian Time<Physics> between explicit ticks for BOTH
        // strict Lockstep and Rollback (re-opened during forward steps and stock Lightyear replay).
        app.insert_resource(LockstepTickGate {
            enabled: true,
            allow_sim_step: false,
        });
        set_physics_paused(app.world_mut(), true);

        // Register Avian canonical physics state, SR2 unit control state, and collision stats
        // into Lightyear's built-in prediction/rollback histories.
        app.component::<Position>()
            .replicate_filtered::<With<RigidBody>>()
            .predict();
        app.component::<Rotation>()
            .replicate_filtered::<With<RigidBody>>()
            .predict();
        app.component::<LinearVelocity>()
            .replicate_filtered::<With<RigidBody>>()
            .predict();
        app.component::<AngularVelocity>()
            .replicate_filtered::<With<RigidBody>>()
            .predict();
        app.component::<UnitControlState>().replicate().predict();
        app.resource::<ArenaCollisionStats>().local_rollback();

        // Configure input-only prediction (state-sync pose corrections disabled).
        // In strict Lockstep, disable speculative rollback so only admitted verified ticks step.
        let mut pred_manager = PredictionManager::default();
        pred_manager.rollback_policy.state = RollbackMode::Disabled;
        pred_manager.rollback_policy.input = if is_lockstep {
            RollbackMode::Disabled
        } else {
            RollbackMode::Check
        };
        pred_manager.rollback_policy.max_rollback_ticks = history_cap;
        app.insert_resource(pred_manager);

        let max_predicted = match self.config.sync_mode {
            SyncMode::Lockstep => 0,
            SyncMode::Rollback | SyncMode::StateSync => history_cap,
        };
        let input_delay = InputDelayConfig {
            minimum_input_delay_ticks: self.config.input_delay_ticks,
            maximum_input_delay_before_prediction: self.config.input_delay_ticks,
            maximum_predicted_ticks: max_predicted,
        };
        app.insert_resource(InputTimelineConfig::default().with_input_delay(input_delay));

        app.insert_resource(
            P2PSession::default()
                .with_start_delay_ticks(self.config.p2p_start_delay_ticks)
                .with_start_timeout(self.config.handshake_timeout),
        );

        app.add_observer(on_p2p_started_spawn_arena);

        app.finish();
        app.cleanup();
        app
    }

    fn fail_with(&mut self, err: SessionError) -> SessionError {
        self.state = SessionState::Failed;
        self.last_error = Some(format!("{err:?}"));
        self.cached_snapshot = None;
        self.cached_progress = None;
        self.cached_state_hash = None;
        self.cached_extended_state_hash = None;
        err
    }

    fn reset_internal_state(&mut self) {
        self.is_offline_solo = false;
        self.last_step_ms = 0.0;
        self.transport = None;
        self.app = None;
        self.connect_started_at = None;
        self.ready_started_at = None;
        self.last_poll_at = None;
        self.local_player_id = None;
        self.local_assigned_at = None;
        self.local_handshake = None;
        self.hello_sent_to.clear();
        self.remote_hellos.clear();
        self.local_roster = None;
        self.local_poses = None;
        self.local_initial_hash = None;
        self.roster_confirm_sent_to.clear();
        self.remote_confirms.clear();
        self.ch1_handshake_complete = false;
        self.p2p_start_triggered = false;
        self.p2p_start_tick = None;
        self.peer_links.clear();
        self.lockstep_ledger = None;
        #[cfg(any(test, feature = "test-hooks"))]
        {
            self.lockstep_fault_injector = None;
            self.lockstep_delivery_log.clear();
            self.lockstep_delivery_log_dropped = 0;
        }
        self.lockstep_executed_tick = 0;
        self.lockstep_accumulator = Duration::ZERO;
        self.lockstep_last_nack_at = None;
        self.lockstep_last_batch_resend_at = None;
        self.lockstep_active_pause = None;
        self.lockstep_completed_pause_count = 0;
        self.lockstep_completed_pause_ms = 0;
        self.lockstep_pauses.clear();
        self.lockstep_pauses_dropped = 0;
        self.lockstep_polls_while_paused = 0;
        self.lockstep_tick_records.clear();
        self.lockstep_tick_records_dropped = 0;
        self.rollback_corrections.clear();
        self.rollback_corrections_dropped = 0;
        self.rollback_count = 0;
        self.total_replayed_ticks = 0;
        self.max_rollback_depth = 0;
        self.total_rollback_duration_us = 0;
        self.max_rollback_duration_us = 0;
        self.confirm_latency_samples = 0;
        self.max_confirm_latency_ms = 0;
        self.sum_confirm_latency_ms = 0;
        self.cancelled_speculative_event_count = 0;
        self.confirmed_effects.clear();
        self.confirmed_effects_dropped = 0;
        self.confirmed_effect_count = 0;
        self.prediction_window_pause_count = 0;
        self.history_overflow_count = 0;
        self.cached_snapshot = None;
        self.cached_progress = None;
        self.cached_state_hash = None;
        self.cached_extended_state_hash = None;
        self.staged_effects_by_tick.clear();
        self.tick_first_calculated_at.clear();
        self.published_orders.clear();
        self.ready_events.clear();
        self.confirmed_history = ConfirmedWorldHistory::new(self.config.lockstep_history_window);
        self.staged_checkpoints_by_tick.clear();
        self.epoch_transitions.clear();
        self.dynamic_stats = DynamicRoomStats::default();
        self.late_join_client = None;
        self.active_proposal = None;
        self.active_recovery = None;
        self.pending_epoch_activation = None;
        self.pending_join_queue.clear();
        self.outstanding_catchups.clear();
        self.previously_departed_players.clear();
        self.graceful_departures.clear();
        self.locally_disconnected_players.clear();
        self.committed_target_epoch = 0;
        self.deferred_epoch_commit = None;
        self.buffered_recovery_reports.clear();
        self.next_epoch_ch0_buffer.clear();
        self.transition_held_input = None;
        self.transition_pending_orders.clear();
        self.perf.clear();
        self.last_error = None;
    }

    fn send_pending_hellos(&mut self) {
        let Some(local_hs) = self.build_current_handshake() else {
            return;
        };
        let Some(transport) = self.transport.as_mut() else {
            return;
        };
        let connected_peers = transport.connected_peer_ids();
        for peer_id in connected_peers {
            if !self.hello_sent_to.contains(&peer_id)
                && transport.send_control_to_peer(peer_id, &ControlMessage::Hello(local_hs.clone()))
            {
                self.hello_sent_to.insert(peer_id);
            }
        }
    }

    fn send_pending_roster_confirms(&mut self) {
        let (Some(roster), Some(initial_hash)) =
            (self.local_roster.clone(), self.local_initial_hash.clone())
        else {
            return;
        };
        let Some(transport) = self.transport.as_mut() else {
            return;
        };
        let msg = ControlMessage::RosterConfirm {
            roster,
            initial_state_hash: initial_hash,
        };
        for &remote_player in self.remote_hellos.keys() {
            if !self.roster_confirm_sent_to.contains(&remote_player)
                && transport.send_control(remote_player, &msg)
            {
                self.roster_confirm_sent_to.insert(remote_player);
            }
        }
    }

    fn flush_outbound_link_packets(&mut self) {
        let Some(app) = self.app.as_mut() else {
            return;
        };
        let outbound = {
            let mut queues = app.world_mut().resource_mut::<MatchboxBridgeQueues>();
            std::mem::take(&mut queues.outbound)
        };
        for (to_player, payload) in outbound {
            self.send_framed_ch0_packet(to_player, payload);
        }
    }

    fn send_lockstep_wire_msg(&mut self, to_player: PlayerId, msg: Sr2LockstepWireMsg) {
        let Some(&link_entity) = self.peer_links.get(&to_player) else {
            return;
        };
        let Some(app) = self.app.as_mut() else {
            return;
        };
        if let Some(mut sender) = app
            .world_mut()
            .get_mut::<MessageSender<Sr2LockstepWireMsg>>(link_entity)
        {
            sender.send::<Sr2LockstepChannel>(msg);
        }
    }

    fn broadcast_lockstep_wire_msg(&mut self, msg: Sr2LockstepWireMsg) {
        let targets: Vec<PlayerId> = self.peer_links.keys().copied().collect();
        for player in targets {
            self.send_lockstep_wire_msg(player, msg.clone());
        }
    }

    /// Pumps a 0-duration Lightyear `app.update()` + Matchbox outbound flush without advancing
    /// gameplay ticks or Avian physics, then drains and processes inbound Lockstep wire messages.
    fn pump_lockstep_network(&mut self) -> Result<(), SessionError> {
        let Some(_now_origin) = self.ready_started_at else {
            return Ok(());
        };
        let now = Instant::now();

        if let Some(app) = self.app.as_mut() {
            app.world_mut().resource_mut::<LockstepTickGate>().allow_sim_step = false;
            set_physics_paused(app.world_mut(), true);
            app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
            app.update();
        }
        self.flush_outbound_link_packets();

        // Take all decoded Sr2LockstepWireMsg drained in PreUpdate before Lightyear cleared receivers.
        let incoming: Vec<(PlayerId, Sr2LockstepWireMsg)> = self
            .app
            .as_mut()
            .map(|app| std::mem::take(&mut app.world_mut().resource_mut::<LockstepWireInbox>().incoming))
            .unwrap_or_default();

        // In normal production builds (without `test-hooks`), deliver inbound messages directly
        // with zero fault injection code and zero per-packet diagnostic allocation.
        #[cfg(any(test, feature = "test-hooks"))]
        let deliverable = if let Some(injector) = self.lockstep_fault_injector.as_mut() {
            injector.process(now, self.lockstep_executed_tick, incoming)
        } else {
            let wall_ms = now.saturating_duration_since(_now_origin).as_millis() as u64;
            for (from_player, msg) in &incoming {
                if self.lockstep_delivery_log.len() >= DEFAULT_DELIVERY_LOG_CAP {
                    self.lockstep_delivery_log.pop_front();
                    self.lockstep_delivery_log_dropped += 1;
                }
                self.lockstep_delivery_log.push_back(FaultDeliveryEvent {
                    wall_ms,
                    local_calc_tick: self.lockstep_executed_tick,
                    from_player: *from_player,
                    action: "delivered".to_string(),
                    msg_kind: msg.kind_label().to_string(),
                    ticks: msg.contained_ticks(),
                    detail: "normal delivery".to_string(),
                });
            }
            incoming
        };
        #[cfg(not(any(test, feature = "test-hooks")))]
        let deliverable = incoming;

        // Apply delivered batches/repairs, answer NACKs, and detect unrecoverable history gaps.
        // Reject any message whose claimed `from_player` does not match the authenticated WebRTC
        // transport sender or is not in the current epoch's active roster.
        let mut outbound_wire: Vec<(PlayerId, Sr2LockstepWireMsg)> = Vec::new();
        let mut unrecoverable_err: Option<String> = None;
        let mut newly_accepted_remote: Vec<(PlayerId, u64, TickInput)> = Vec::new();
        let active_roster = self.local_roster.clone().unwrap_or_default();
        if let Some(ledger) = self.lockstep_ledger.as_mut() {
            for (from_player, msg) in deliverable {
                if msg.sender_player_id() != from_player || !active_roster.contains(&from_player) {
                    self.dynamic_stats.unauthorized_ch0_dropped += 1;
                    continue;
                }
                match msg {
                    Sr2LockstepWireMsg::InputBatch { entries, .. } => {
                        for (t, inp) in ledger.ingest_remote_entries(from_player, false, entries) {
                            newly_accepted_remote.push((from_player, t, inp));
                        }
                    }
                    Sr2LockstepWireMsg::InputRepair { entries, .. } => {
                        for (t, inp) in ledger.ingest_remote_entries(from_player, true, entries) {
                            newly_accepted_remote.push((from_player, t, inp));
                        }
                    }
                    Sr2LockstepWireMsg::InputNack { missing_ticks, .. } => {
                        let resp: RepairResponse = ledger.build_repair(&missing_ticks);
                        if let Some(repair) = resp.repair {
                            outbound_wire.push((from_player, repair));
                        }
                        if let Some(unavail) = resp.unavailable {
                            outbound_wire.push((from_player, unavail));
                        }
                    }
                    Sr2LockstepWireMsg::InputRepairUnavailable {
                        unavailable_ticks,
                        earliest_available_tick,
                        ..
                    } => {
                        let blocking =
                            ledger.record_unrecoverable_repair(from_player, &unavailable_ticks);
                        if !blocking.is_empty() && unrecoverable_err.is_none() {
                            unrecoverable_err = Some(format!(
                                "unrecoverable input gap from peer {from_player}: missing tick(s) {blocking:?} were already compacted (earliest_available_tick={earliest_available_tick})"
                            ));
                        }
                    }
                }
            }
        }

        let mut sent_any = false;
        for (to_player, wire_msg) in outbound_wire {
            self.send_lockstep_wire_msg(to_player, wire_msg);
            sent_any = true;
        }

        if let Some(reason) = unrecoverable_err {
            if sent_any {
                if let Some(app) = self.app.as_mut() {
                    app.world_mut().resource_mut::<LockstepTickGate>().allow_sim_step = false;
                    set_physics_paused(app.world_mut(), true);
                    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
                    app.update();
                }
                self.flush_outbound_link_packets();
            }
            return Err(self.fail_with(SessionError::Connection(reason)));
        }

        // In Rollback mode, sync newly accepted remote inputs into SessionInputJournal,
        // detect any mismatch against applied predicted inputs, and trigger stock Lightyear
        // `RollbackPlugin` before advancing contiguous confirmation.
        if !self.is_lockstep() {
            let mut earliest_mismatch: Option<u64> = None;
            if !newly_accepted_remote.is_empty()
                && let Some(app) = self.app.as_mut()
            {
                let mut journal = app.world_mut().resource_mut::<SessionInputJournal>();
                for (from_player, t, inp) in newly_accepted_remote {
                    journal
                        .actual_inputs
                        .entry(from_player)
                        .or_default()
                        .insert(t, inp.clone());
                    if t <= self.lockstep_executed_tick {
                        let applied = journal
                            .applied_inputs
                            .get(&from_player)
                            .and_then(|m| m.get(&t));
                        if applied != Some(&inp) {
                            earliest_mismatch =
                                earliest_mismatch.map_or(Some(t), |prev| Some(prev.min(t)));
                        }
                    }
                }
            }
            if let Some(mismatch_tick) = earliest_mismatch {
                self.trigger_stock_lightyear_rollback(mismatch_tick, now)?;
            }
            self.advance_rollback_confirmation_and_publish(now)?;
        }

        // Periodically issue targeted NACKs if we are paused, predicting ahead of confirmation,
        // or a hole was detected.
        let confirmed_now = self
            .cached_progress
            .and_then(|p| p.confirmed)
            .unwrap_or(0);
        let waiting_tick = self
            .lockstep_active_pause
            .as_ref()
            .map(|p| p.waiting_for_tick)
            .or_else(|| {
                (!self.is_lockstep() && self.lockstep_executed_tick > confirmed_now)
                    .then_some(confirmed_now + 1)
            });
        let should_nack = self
            .lockstep_last_nack_at
            .is_none_or(|prev| now.saturating_duration_since(prev) >= LOCKSTEP_NACK_INTERVAL);
        if should_nack {
            let nacks = self
                .lockstep_ledger
                .as_mut()
                .map(|l| l.pending_nacks(waiting_tick))
                .unwrap_or_default();
            if !nacks.is_empty() {
                self.lockstep_last_nack_at = Some(now);
                for (to_player, nack_msg) in nacks {
                    self.send_lockstep_wire_msg(to_player, nack_msg);
                    sent_any = true;
                }
            }
        }

        // Keep re-sending latest local InputBatch periodically while paused or while unconfirmed
        // ticks exist so a peer waiting on our ticks recovers cleanly after unreliable ch0 loss.
        let latest_local = self
            .lockstep_ledger
            .as_ref()
            .map_or(0, ContiguousInputLedger::latest_local_tick);
        let need_keepalive_resend = self.lockstep_active_pause.is_some()
            || (!self.is_lockstep() && latest_local > confirmed_now);
        let should_resend_batch = need_keepalive_resend
            && self
                .lockstep_last_batch_resend_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= LOCKSTEP_NACK_INTERVAL);
        if should_resend_batch
            && let Some(batch) = self
                .lockstep_ledger
                .as_mut()
                .and_then(ContiguousInputLedger::build_local_batch)
        {
            self.lockstep_last_batch_resend_at = Some(now);
            self.broadcast_lockstep_wire_msg(batch);
            sent_any = true;
        }

        if sent_any {
            if let Some(app) = self.app.as_mut() {
                app.world_mut().resource_mut::<LockstepTickGate>().allow_sim_step = false;
                set_physics_paused(app.world_mut(), true);
                app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
                app.update();
            }
            self.flush_outbound_link_packets();
        }
        Ok(())
    }

    /// Produces and transmits immutable local [`TickInput`] records up to `target_tick` (inclusive).
    /// Runs independently of Avian simulation stepping so waiting peers never deadlock.
    fn produce_local_lockstep_inputs_up_to(&mut self, target_tick: u64) {
        let base_tick = self
            .lockstep_ledger
            .as_ref()
            .map_or(0, ContiguousInputLedger::base_tick);
        let lead_in_end = base_tick.saturating_add(u64::from(self.config.input_delay_ticks));
        let local_id = self.local_player_id;
        let mut produced_any = false;
        let mut newly_recorded_local: Vec<(u64, TickInput)> = Vec::new();

        loop {
            let latest = self
                .lockstep_ledger
                .as_ref()
                .map_or(0, ContiguousInputLedger::latest_local_tick);
            if latest >= target_tick {
                break;
            }
            let next_local_tick = latest + 1;
            let tick_input = if next_local_tick <= lead_in_end {
                TickInput::empty()
            } else if let Some(app) = self.app.as_mut() {
                let mut inbox = app.world_mut().resource_mut::<LocalCommandInbox>();
                #[cfg(feature = "test-hooks")]
                if let Some(cmd) = inbox.scheduled.remove(&next_local_tick) {
                    match cmd {
                        Command::Input(input) => inbox.held_input = input.clamped(),
                        Command::MoveOrder { id, target } => inbox.pending_orders
                            .push_back(TickOrder::move_primary(id, target)),
                    }
                }
                inbox.take_tick_input()
            } else {
                TickInput::empty()
            };

            if let Some(ledger) = self.lockstep_ledger.as_mut()
                && ledger.record_local_input(next_local_tick, tick_input.clone())
            {
                let (canonical, _) = tick_input.into_bounded();
                newly_recorded_local.push((next_local_tick, canonical));
                produced_any = true;
            }
        }

        if !newly_recorded_local.is_empty()
            && !self.is_lockstep()
            && let (Some(app), Some(my_id)) = (self.app.as_mut(), local_id)
        {
            let mut journal = app.world_mut().resource_mut::<SessionInputJournal>();
            let map = journal.actual_inputs.entry(my_id).or_default();
            for (t, inp) in newly_recorded_local {
                map.insert(t, inp);
            }
        }

        if produced_any
            && let Some(batch) = self
                .lockstep_ledger
                .as_mut()
                .and_then(ContiguousInputLedger::build_local_batch)
        {
            self.lockstep_last_batch_resend_at = Some(Instant::now());
            self.broadcast_lockstep_wire_msg(batch);
            if let Some(app) = self.app.as_mut() {
                app.world_mut().resource_mut::<LockstepTickGate>().allow_sim_step = false;
                set_physics_paused(app.world_mut(), true);
                app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
                app.update();
            }
            self.flush_outbound_link_packets();
        }
    }

    fn open_or_update_lockstep_pause(
        &mut self,
        waiting_for_tick: u64,
        missing_peers: Vec<PlayerId>,
        reason: &str,
    ) {
        let now = Instant::now();
        if let Some(active) = self.lockstep_active_pause.as_mut() {
            if active.waiting_for_tick == waiting_for_tick && active.reason == reason {
                active.missing_peers = missing_peers;
                return;
            }
            self.close_lockstep_pause(now);
        }
        if reason == "prediction_window_exceeded" {
            self.prediction_window_pause_count += 1;
        }
        let pause_index = self.lockstep_completed_pause_count + 1;
        self.lockstep_active_pause = Some(ActiveLockstepPause {
            pause_index,
            paused_at_tick: self.lockstep_executed_tick,
            waiting_for_tick,
            missing_peers,
            reason: reason.to_string(),
            started_at: now,
            polls_during_pause: 0,
            advance_calls_during_pause: 0,
        });
    }

    fn close_lockstep_pause(&mut self, now: Instant) {
        let Some(active) = self.lockstep_active_pause.take() else {
            return;
        };
        let origin = self.ready_started_at.unwrap_or(active.started_at);
        let start_wall_ms = active
            .started_at
            .saturating_duration_since(origin)
            .as_millis() as u64;
        let end_wall_ms = now.saturating_duration_since(origin).as_millis() as u64;
        let duration_ms = now.saturating_duration_since(active.started_at).as_millis() as u64;
        self.lockstep_completed_pause_count += 1;
        self.lockstep_completed_pause_ms += duration_ms;
        let pause_cap = self.config.lockstep_pause_record_cap.max(1);
        if self.lockstep_pauses.len() >= pause_cap {
            self.lockstep_pauses.pop_front();
            self.lockstep_pauses_dropped += 1;
        }
        self.lockstep_pauses.push_back(LockstepPauseRecord {
            pause_index: active.pause_index,
            paused_at_tick: active.paused_at_tick,
            waiting_for_tick: active.waiting_for_tick,
            missing_peers: active.missing_peers,
            reason: active.reason,
            start_wall_ms,
            end_wall_ms: Some(end_wall_ms),
            duration_ms,
            polls_during_pause: active.polls_during_pause,
            advance_calls_during_pause: active.advance_calls_during_pause,
        });
    }

    fn execute_admitted_lockstep_tick(
        &mut self,
        tick: u64,
        inputs_by_player: BTreeMap<PlayerId, TickInput>,
    ) {
        let fixed_dt = self.fixed_tick_duration();
        let app = self.app.as_mut().expect("headless app initialized");

        // Write EVERY player's exact verified TickInput into ECS before stepping Avian.
        {
            let world = app.world_mut();
            let mut query = world.query::<(
                &PlayerUnit,
                Option<&ExtraUnitOwner>,
                &mut ArenaUnitInput,
                &mut Sr2ActionState,
            )>();
            for (unit, owner, mut arena_input, mut action_state) in query.iter_mut(world) {
                let driver = owner.map_or(unit.id, |o| o.0);
                if let Some(inp) = inputs_by_player.get(&driver) {
                    let mut effective = inp.clone();
                    if owner.is_some() {
                        for order in &mut effective.orders {
                            if order.units.is_empty() || order.units.contains(&driver) {
                                order.units = vec![unit.id];
                            }
                        }
                    }
                    arena_input.tick_input = effective.clone();
                    action_state.0 = Sr2TickInput(effective);
                }
            }
            world.resource_mut::<ArenaStepTick>().0 = tick;
            world.resource_mut::<LockstepTickGate>().allow_sim_step = true;
            set_physics_paused(world, false);
            if let Some(mut vtime) = world.get_resource_mut::<Time<Virtual>>() {
                vtime.set_relative_speed(1.0);
                vtime.unpause();
            }
        }

        // Execute EXACTLY ONE FixedUpdate + Avian FixedPostUpdate (including all SubstepCount substeps).
        let step_t0 = Instant::now();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(fixed_dt));
        app.update();
        let step_us = Instant::now().saturating_duration_since(step_t0).as_micros() as u64;

        // Immediately re-engage strict Lockstep gate & pause Avian physics after the single tick.
        let save_t0 = Instant::now();
        let (
            network_tick,
            substep_count,
            sim_counters,
            applied_records,
            unit_contact_ticks,
            tick_contacts,
            snapshot,
            extended_snapshot,
            checkpoint,
        ) = {
            let world = app.world_mut();
            world.resource_mut::<LockstepTickGate>().allow_sim_step = false;
            set_physics_paused(world, true);

            let net_tick = world.resource::<LocalTimeline>().tick().0;
            let substeps = physics_substep_count(world);
            let counters = *world.resource::<ArenaSimStepCounters>();
            let applied = world.resource_mut::<AppliedOrderLog>().drain_all();
            let stats = world.resource::<ArenaCollisionStats>().clone();
            let tick_contacts: Vec<(PlayerId, PlayerId)> = stats
                .recent_contacts
                .iter()
                .filter_map(|&(t, a, b)| (t == tick).then_some((a, b)))
                .collect();
            let snap = project_arena_snapshot(world, tick);
            let ext_snap = project_extended_arena_snapshot(world, tick);
            let cp = self
                .config
                .dynamic_membership
                .then(|| capture_world_checkpoint(world, tick));
            (
                net_tick,
                substeps,
                counters,
                applied,
                stats.unit_contact_ticks,
                tick_contacts,
                snap,
                ext_snap,
                cp,
            )
        };

        self.flush_outbound_link_packets();
        self.lockstep_executed_tick = tick;

        if let Some(cp) = checkpoint {
            if self.config.enable_perf_metrics {
                self.perf.last_checkpoint_bytes = metrics::serialized_json_len(&cp);
            }
            self.confirmed_history
                .record_confirmed(tick, cp, inputs_by_player.clone());
        }

        if let Some(ledger) = self.lockstep_ledger.as_mut() {
            ledger.compact_through(tick);
        }

        let state_hash = canonical_snapshot_hash_hex(&snapshot);
        let extended_state_hash = canonical_extended_snapshot_hash_hex(&extended_snapshot);
        let now_done = Instant::now();
        if self.config.enable_perf_metrics {
            let snapshot_save_us = now_done.saturating_duration_since(save_t0).as_micros() as u64;
            self.perf.push_step(TickCpuSample {
                tick,
                step_us,
                snapshot_save_us,
                total_us: step_us.saturating_add(snapshot_save_us),
            });
            self.perf.on_tick_executed(tick, now_done);
            self.perf.on_tick_confirmed(tick, now_done);
            self.perf.push_confirm_lag(0);
        }
        let mut applied_summaries = Vec::with_capacity(applied_records.len());
        let mut effect_seq = 0u32;
        for rec in applied_records {
            applied_summaries.push(AppliedOrderSummary {
                tick: rec.tick,
                player: rec.player,
                order_id: rec.order_id,
                kind: rec.kind.clone(),
            });
            // In strict Lockstep, every executed tick has verified actual inputs from ALL peers
            // with zero holes, so its applied orders are final immediately upon tick completion.
            let key = (rec.player, rec.order_id);
            if self.published_orders.insert(key) {
                self.ready_events.push(GameEvent::OrderApplied {
                    epoch: self.epoch,
                    tick: rec.tick,
                    player: rec.player,
                    id: rec.order_id,
                });
                self.push_confirmed_effect(GameEffectRecord {
                    epoch: self.epoch,
                    tick: rec.tick,
                    source: rec.player,
                    seq: effect_seq,
                    effect: GameEffectKind::OrderApplied {
                        order_id: rec.order_id,
                        order_kind: rec.kind,
                    },
                });
                effect_seq = effect_seq.saturating_add(1);
            }
        }
        for (peer_a, peer_b) in tick_contacts {
            self.push_confirmed_effect(GameEffectRecord {
                epoch: self.epoch,
                tick,
                source: peer_a.min(peer_b),
                seq: effect_seq,
                effect: GameEffectKind::UnitContact { peer_a, peer_b },
            });
            effect_seq = effect_seq.saturating_add(1);
        }

        let confirmed = self
            .lockstep_ledger
            .as_ref()
            .and_then(ContiguousInputLedger::global_contiguous_confirmed_tick)
            .map(|c| c.min(self.lockstep_executed_tick))
            .filter(|&c| c > 0);

        let wall_ms = self
            .ready_started_at
            .map(|o| Instant::now().saturating_duration_since(o).as_millis() as u64)
            .unwrap_or(0);

        let tick_cap = self.config.lockstep_tick_record_cap.max(1);
        if self.lockstep_tick_records.len() >= tick_cap {
            self.lockstep_tick_records.pop_front();
            self.lockstep_tick_records_dropped += 1;
        }
        self.lockstep_tick_records.push_back(LockstepTickRecord {
            epoch: self.epoch,
            gameplay_tick: tick,
            network_tick,
            substep_count,
            sim_unit_steps: sim_counters.unit_steps,
            sim_physics_steps: sim_counters.physics_steps,
            confirmed_tick: confirmed,
            wall_ms,
            state_hash: state_hash.clone(),
            extended_state_hash: extended_state_hash.clone(),
            is_replay: false,
            is_provisional: false,
            unit_contact_ticks,
            applied_orders: applied_summaries,
            inputs_by_player,
            snapshot: snapshot.clone(),
        });

        self.cached_snapshot = Some(snapshot);
        self.cached_state_hash = Some(state_hash);
        self.cached_extended_state_hash = Some(extended_state_hash);
        self.cached_progress = Some(Progress {
            epoch: self.epoch,
            calculated: self.lockstep_executed_tick,
            confirmed,
        });
    }

    fn try_advance_ch1_handshake(&mut self) -> Result<(), SessionError> {
        if self.ch1_handshake_complete {
            return Ok(());
        }
        let Some(local_id) = self.local_player_id else {
            return Ok(());
        };
        // If we discovered an in-progress dynamic room epoch, follow late-join catch-up instead
        // of initial fixed-roster handshake.
        if self.config.dynamic_membership && self.late_join_client.is_some() {
            return self.try_advance_late_join_client();
        }
        // Dynamic open-room bootstrap (`expected_peers == 1`, e.g., game clients or NET-02).
        // Wait a discovery grace window (900ms after LocalAssigned) so a newcomer joining an
        // already-running room has time to complete WebRTC ICE+DTLS and receive
        // `Hello(in_progress_epoch)` instead of splitting into a solo epoch.
        // If multiple peers arrive simultaneously at room creation (all advertising
        // `in_progress_epoch: None`), ONLY the deterministically unique minimum `PlayerId`
        // bootstraps Epoch 1 via `start_solo_dynamic_epoch` and immediately announces
        // `in_progress_epoch: Some(1)` so all peers converge smoothly into Epoch 2 without races.
        if self.config.dynamic_membership && self.config.expected_peers == 1 {
            let grace_elapsed = self.local_assigned_at.is_some_and(|at| {
                Instant::now().saturating_duration_since(at) >= Duration::from_millis(900)
            });
            let transport_peers = self.transport.as_ref().map_or(0, |t| t.peer_count());
            let any_active_room = self
                .remote_hellos
                .values()
                .any(|h| h.in_progress_epoch.is_some());

            if grace_elapsed && !any_active_room {
                let solo_empty = transport_peers == 0 && self.remote_hellos.is_empty();
                let simultaneous_leader = !self.remote_hellos.is_empty()
                    && self.remote_hellos.len() >= transport_peers
                    && self
                        .remote_hellos
                        .keys()
                        .all(|&remote_id| local_id < remote_id);
                if solo_empty || simultaneous_leader {
                    let started = self.connect_started_at.unwrap_or_else(Instant::now);
                    self.start_solo_dynamic_epoch(
                        self.epoch,
                        None,
                        if solo_empty {
                            "initial_start"
                        } else {
                            "simultaneous_dynamic_bootstrap"
                        },
                        Vec::new(),
                        None,
                        Vec::new(),
                        started,
                    );
                }
            }
            // Never fall through into fixed-roster multi-peer P2PStart with expected_peers == 1!
            return Ok(());
        }

        // Step 1 -> Step 2: once all expected remote Hellos arrived, compute deterministic
        // sorted roster, slots, spawn poses, and initial canonical snapshot hash.
        if self.local_roster.is_none() && self.remote_hellos.len() + 1 == self.config.expected_peers
        {
            let mut roster: Vec<PlayerId> = Vec::with_capacity(self.config.expected_peers);
            roster.push(local_id);
            roster.extend(self.remote_hellos.keys().copied());
            roster.sort_unstable();
            roster.dedup();

            if roster.len() != self.config.expected_peers {
                let reason = format!(
                    "duplicate player ID in roster: expected {} unique peers, got {}",
                    self.config.expected_peers,
                    roster.len()
                );
                return Err(self.fail_with(SessionError::Rejected(reason)));
            }

            let room_seed = self.config.effective_room_seed(&self.room_id);
            let poses = compute_spawn_poses(room_seed, ARENA_HALF_EXTENT, &roster);
            let extra_poses = compute_extra_unit_poses(
                room_seed,
                ARENA_HALF_EXTENT,
                &roster,
                &poses,
                self.config.extra_units,
            );
            let mut all_initial_poses = poses.clone();
            all_initial_poses.extend(extra_poses.iter().map(|(_, p)| *p));
            let initial_snapshot = build_initial_snapshot(
                self.config.tick_rate_hz,
                room_seed,
                ARENA_HALF_EXTENT,
                &all_initial_poses,
            );
            let initial_hash = canonical_snapshot_hash_hex(&initial_snapshot);

            self.local_roster = Some(roster);
            self.local_poses = Some(poses);
            self.local_initial_hash = Some(initial_hash);
        }

        // Dispatch RosterConfirm ONLY to peers already reported as PeerState::Connected so
        // messages arriving on ch1 ahead of PeerConnected never cause a silently dropped send.
        self.send_pending_roster_confirms();

        // Step 2 -> Step 3: once RosterConfirm has been sent to every connected remote peer AND
        // every remote confirmed the exact same roster and initial hash, spawn Lightyear P2P Links
        // with explicit Netcode PeerIds and trigger P2PStart.
        let all_remotes_connected = self.local_roster.as_ref().is_some_and(|roster| {
            self.transport.as_ref().is_some_and(|t| {
                roster
                    .iter()
                    .all(|&id| id == local_id || t.is_player_connected(id))
            })
        });
        let all_confirms_sent =
            self.roster_confirm_sent_to.len() + 1 == self.config.expected_peers;
        if all_remotes_connected
            && all_confirms_sent
            && self.remote_confirms.len() + 1 == self.config.expected_peers
        {
            let local_roster = self.local_roster.clone().expect("local_roster set");
            let local_poses = self.local_poses.clone().expect("local_poses set");
            let local_hash = self.local_initial_hash.clone().expect("local_hash set");

            for (&remote_player, (remote_roster, remote_hash)) in &self.remote_confirms {
                if remote_roster != &local_roster || remote_hash != &local_hash {
                    let reason = format!(
                        "initial roster/state mismatch with peer {remote_player}: \
                         local_hash={local_hash} remote_hash={remote_hash}"
                    );
                    if let Some(transport) = self.transport.as_mut() {
                        transport.send_control(
                            remote_player,
                            &ControlMessage::Reject {
                                reason: reason.clone(),
                            },
                        );
                    }
                    return Err(self.fail_with(SessionError::Rejected(reason)));
                }
            }

            self.ch1_handshake_complete = true;

            if !self.p2p_start_triggered {
                let app = self.app.as_mut().expect("headless app initialized");
                let mut peer_links = BTreeMap::new();
                for &peer_player in &local_roster {
                    if peer_player == local_id {
                        continue;
                    }
                    let link_entity = app
                        .world_mut()
                        .spawn((
                            Client,
                            Transport::default(),
                            Link::default(),
                            Linked,
                            P2P::Inactive,
                            LocalId(LightyearPeerId::Netcode(local_id)),
                            RemoteId(LightyearPeerId::Netcode(peer_player)),
                            Connected,
                        ))
                        .id();
                    peer_links.insert(peer_player, link_entity);
                }

                let room_seed = self.config.effective_room_seed(&self.room_id);
                let extra_poses = compute_extra_unit_poses(
                    room_seed,
                    ARENA_HALF_EXTENT,
                    &local_roster,
                    &local_poses,
                    self.config.extra_units,
                );
                app.insert_resource(AgreedRoster {
                    local_id,
                    poses: local_poses,
                    extra_poses,
                    checkpoint: None,
                    peer_links: peer_links.clone(),
                });
                app.world_mut().flush();
                app.world_mut().trigger(P2PStart);
                app.world_mut().flush();

                self.peer_links = peer_links;
                self.p2p_start_triggered = true;
            }
        }

        Ok(())
    }

    fn init_lockstep_ready_state(&mut self) {
        let now = Instant::now();
        self.ready_started_at = Some(now);
        let local_id = self.local_player_id.expect("local_player_id set");
        let roster = self.local_roster.clone().expect("local_roster set");
        self.lockstep_ledger = Some(ContiguousInputLedger::with_history_window(
            local_id,
            roster,
            LOCKSTEP_INPUT_REDUNDANCY,
            self.config.lockstep_history_window,
        ));
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(cfg) = self.config.test_fault_injector.clone()
            && !cfg.is_empty()
        {
            self.lockstep_fault_injector = Some(TransportFaultInjector::new(cfg, now));
        }

        // Capture initial tick 0 snapshot (zero gameplay ticks executed yet!).
        if let Some(app) = self.app.as_mut() {
            let snap = project_arena_snapshot(app.world_mut(), 0);
            let ext_snap = project_extended_arena_snapshot(app.world_mut(), 0);
            let hash = canonical_snapshot_hash_hex(&snap);
            let ext_hash = canonical_extended_snapshot_hash_hex(&ext_snap);
            if self.config.dynamic_membership {
                let cp0 = capture_world_checkpoint(app.world_mut(), 0);
                self.confirmed_history.clear_with_base(cp0);
            }
            self.cached_snapshot = Some(snap);
            self.cached_state_hash = Some(hash);
            self.cached_extended_state_hash = Some(ext_hash);
        }
        self.cached_progress = Some(Progress {
            epoch: self.epoch,
            calculated: 0,
            confirmed: None,
        });
        if self.config.dynamic_membership {
            let roster = self.local_roster.clone().unwrap_or_default();
            let host = self.host_player_id();
            let wait_ms = self
                .connect_started_at
                .map_or(0, |s| now.saturating_duration_since(s).as_millis() as u64);
            self.push_epoch_transition(EpochTransitionRecord {
                from_epoch: 0,
                to_epoch: self.epoch,
                reason: "initial_start".to_string(),
                activation_tick: 0,
                previous_roster: Vec::new(),
                new_roster: roster,
                previous_host: None,
                new_host: host,
                added_players: Vec::new(),
                removed_players: Vec::new(),
                base_state_hash: self.cached_state_hash.clone().unwrap_or_default(),
                base_extended_state_hash: self
                    .cached_extended_state_hash
                    .clone()
                    .unwrap_or_default(),
                catchup_snapshot_tick: None,
                catchup_replayed_ticks: 0,
                wait_ms,
                recovery_ms: 0,
                wall_ms: 0,
            });
            self.announce_active_room_to_outsiders();
        }

        // Pre-produce explicit empty lead-in inputs for ticks 1..=input_delay_ticks so peers
        // can begin Lockstep execution immediately once remote lead-in ticks arrive.
        if self.config.input_delay_ticks > 0 {
            self.produce_local_lockstep_inputs_up_to(u64::from(self.config.input_delay_ticks));
        }
    }

    fn init_rollback_ready_state(&mut self) {
        let now = Instant::now();
        let fixed_dt = self.fixed_tick_duration();
        self.ready_started_at = Some(now);
        let local_id = self.local_player_id.expect("local_player_id set");
        let roster = self.local_roster.clone().expect("local_roster set");
        self.lockstep_ledger = Some(ContiguousInputLedger::with_history_window(
            local_id,
            roster.clone(),
            LOCKSTEP_INPUT_REDUNDANCY,
            self.config.lockstep_history_window,
        ));
        #[cfg(any(test, feature = "test-hooks"))]
        let mut corrupt_hook: Option<CorruptVelocityHook> = None;
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(cfg) = self.config.test_fault_injector.clone()
            && !cfg.is_empty()
        {
            for rule in &cfg.rules {
                if let TransportFaultRule::CorruptVelocityAfterRestore {
                    target_player,
                    at_restore_tick,
                    delta_vx_mm_per_sec,
                } = rule
                {
                    corrupt_hook = Some(CorruptVelocityHook {
                        target_player: *target_player,
                        at_restore_tick: *at_restore_tick,
                        delta_vx: (*delta_vx_mm_per_sec as f32) / 1000.0,
                        fired: false,
                    });
                    break;
                }
            }
            self.lockstep_fault_injector = Some(TransportFaultInjector::new(cfg, now));
        }

        // Run ONE gated FixedMain tick (zero unit steps, zero Avian physics steps) so stock
        // Lightyear `PredictionSystems::UpdateHistory` snapshots the exact initial tick-0 world
        // (`Position`, `Rotation`, `LinearVelocity`, `AngularVelocity`, `UnitControlState`,
        // `ArenaCollisionStats`, `ContactGraph`, `ColliderTrees`) at `origin_tick`.
        if let Some(app) = self.app.as_mut() {
            {
                let world = app.world_mut();
                world.resource_mut::<LockstepTickGate>().allow_sim_step = false;
                set_physics_paused(world, true);
                if let Some(mut vtime) = world.get_resource_mut::<Time<Virtual>>() {
                    vtime.set_relative_speed(1.0);
                    vtime.unpause();
                }
                // Ensure ArenaCollisionStats is marked Changed so UpdateHistory records tick 0.
                let _ = world.resource_mut::<ArenaCollisionStats>();
            }
            app.insert_resource(TimeUpdateStrategy::ManualDuration(fixed_dt));
            app.update();

            let origin_tick = app.world().resource::<LocalTimeline>().tick();
            app.insert_resource(SessionOriginTick {
                raw_origin: origin_tick,
                base_gameplay_tick: 0,
            });
            app.world_mut()
                .resource_mut::<PredictionManager>()
                .input_rollback_floor = Some(origin_tick);
            {
                let mut journal = app.world_mut().resource_mut::<SessionInputJournal>();
                journal.reset_for_session(self.epoch, origin_tick, 0, roster);
                #[cfg(any(test, feature = "test-hooks"))]
                {
                    journal.corrupt_velocity_hook = corrupt_hook;
                }
            }

            let snap = project_arena_snapshot(app.world_mut(), 0);
            let ext_snap = project_extended_arena_snapshot(app.world_mut(), 0);
            let hash = canonical_snapshot_hash_hex(&snap);
            let ext_hash = canonical_extended_snapshot_hash_hex(&ext_snap);
            if self.config.dynamic_membership {
                let cp0 = capture_world_checkpoint(app.world_mut(), 0);
                self.confirmed_history.clear_with_base(cp0);
            }
            self.cached_snapshot = Some(snap);
            self.cached_state_hash = Some(hash);
            self.cached_extended_state_hash = Some(ext_hash);
        }
        self.flush_outbound_link_packets();

        self.cached_progress = Some(Progress {
            epoch: self.epoch,
            calculated: 0,
            confirmed: None,
        });
        if self.config.dynamic_membership {
            let roster = self.local_roster.clone().unwrap_or_default();
            let host = self.host_player_id();
            let wait_ms = self
                .connect_started_at
                .map_or(0, |s| now.saturating_duration_since(s).as_millis() as u64);
            self.push_epoch_transition(EpochTransitionRecord {
                from_epoch: 0,
                to_epoch: self.epoch,
                reason: "initial_start".to_string(),
                activation_tick: 0,
                previous_roster: Vec::new(),
                new_roster: roster,
                previous_host: None,
                new_host: host,
                added_players: Vec::new(),
                removed_players: Vec::new(),
                base_state_hash: self.cached_state_hash.clone().unwrap_or_default(),
                base_extended_state_hash: self
                    .cached_extended_state_hash
                    .clone()
                    .unwrap_or_default(),
                catchup_snapshot_tick: None,
                catchup_replayed_ticks: 0,
                wait_ms,
                recovery_ms: 0,
                wall_ms: 0,
            });
            self.announce_active_room_to_outsiders();
        }

        // Pre-produce explicit empty lead-in inputs for ticks 1..=input_delay_ticks.
        if self.config.input_delay_ticks > 0 {
            self.produce_local_lockstep_inputs_up_to(u64::from(self.config.input_delay_ticks));
        }
    }

    fn push_tick_record(&mut self, record: LockstepTickRecord) {
        let tick_cap = self.config.lockstep_tick_record_cap.max(1);
        if self.lockstep_tick_records.len() >= tick_cap {
            self.lockstep_tick_records.pop_front();
            self.lockstep_tick_records_dropped += 1;
        }
        self.lockstep_tick_records.push_back(record);
    }

    fn push_rollback_correction(&mut self, record: RollbackCorrectionRecord) {
        if self.rollback_corrections.len() >= DEFAULT_ROLLBACK_CORRECTION_CAP {
            self.rollback_corrections.pop_front();
            self.rollback_corrections_dropped += 1;
        }
        self.rollback_corrections.push_back(record);
    }

    /// Pure fail-closed verifier for a single forward Rollback tick execution.
    fn validate_forward_step(
        expected_tick: u64,
        roster: &[PlayerId],
        pre_counters: ArenaSimStepCounters,
        post_counters: ArenaSimStepCounters,
        captured: &[CapturedStep],
        journal: &SessionInputJournal,
    ) -> Result<(), String> {
        if captured.len() != 1 {
            return Err(format!(
                "forward rollback tick {expected_tick} expected exactly 1 captured step, got {}",
                captured.len()
            ));
        }
        let step = &captured[0];
        if step.gameplay_tick != expected_tick {
            return Err(format!(
                "forward rollback step tick mismatch: expected {expected_tick}, got {}",
                step.gameplay_tick
            ));
        }
        if step.is_replay {
            return Err(format!(
                "forward rollback tick {expected_tick} unexpectedly observed Rollback resource active"
            ));
        }
        let expected_unit_steps = pre_counters.unit_steps + 1;
        let expected_physics_steps = pre_counters.physics_steps + 1;
        if post_counters.unit_steps != expected_unit_steps
            || post_counters.physics_steps != expected_physics_steps
            || step.sim_unit_steps != expected_unit_steps
            || step.sim_physics_steps != expected_physics_steps
        {
            return Err(format!(
                "forward rollback tick {expected_tick} step counter mismatch: pre=({},{}) post=({},{}) step=({},{})",
                pre_counters.unit_steps,
                pre_counters.physics_steps,
                post_counters.unit_steps,
                post_counters.physics_steps,
                step.sim_unit_steps,
                step.sim_physics_steps
            ));
        }
        for &player in roster {
            let Some(step_inp) = step.inputs_by_player.get(&player) else {
                return Err(format!(
                    "forward rollback tick {expected_tick} missing applied input for player {player}"
                ));
            };
            let applied = journal
                .applied_inputs
                .get(&player)
                .and_then(|m| m.get(&expected_tick));
            if applied != Some(step_inp) {
                return Err(format!(
                    "forward rollback tick {expected_tick} applied_inputs mismatch for player {player}"
                ));
            }
            if let Some(actual) = journal
                .actual_inputs
                .get(&player)
                .and_then(|m| m.get(&expected_tick))
                && actual != step_inp
            {
                return Err(format!(
                    "forward rollback tick {expected_tick} applied input disagrees with known actual input for player {player}"
                ));
            }
        }
        Ok(())
    }

    /// Pure fail-closed verifier for a stock Lightyear rollback restore & replay cycle.
    ///
    /// Guarantees:
    /// - Exactly one completed rollback trace restoring `< mismatch_tick` and replaying contiguously
    ///   through `executed` (covering `mismatch_tick`).
    /// - Real ECS unit & Avian physics step counters incremented strictly 1:1 per replayed tick
    ///   (proving actual physics replay, never a synthetic flag).
    /// - Every replayed step genuinely observed `Rollback` active (`step.is_replay == true`) and
    ///   applied every player's actual known inputs (while permitting still-missing future holes to
    ///   remain provisional for subsequent rollbacks).
    #[allow(clippy::too_many_arguments)]
    fn validate_rollback_replay(
        mismatch_tick: u64,
        executed_tick: u64,
        roster: &[PlayerId],
        pre_counters: ArenaSimStepCounters,
        post_counters: ArenaSimStepCounters,
        replayed_steps: &[CapturedStep],
        completed_rollbacks: &[CompletedRollbackTrace],
        journal: &SessionInputJournal,
    ) -> Result<u64, String> {
        if completed_rollbacks.len() != 1 {
            return Err(format!(
                "rollback for mismatch tick {mismatch_tick}..={executed_tick} expected 1 completed rollback trace, got {}",
                completed_rollbacks.len()
            ));
        }
        let trace = &completed_rollbacks[0];
        if trace.restore_tick >= mismatch_tick
            || trace.replay_from_tick != trace.restore_tick.saturating_add(1)
            || trace.replay_from_tick > mismatch_tick
            || trace.replay_to_tick != executed_tick
        {
            return Err(format!(
                "rollback trace range invalid for mismatch={mismatch_tick}, executed={executed_tick}: restore={} replay={}..={}",
                trace.restore_tick, trace.replay_from_tick, trace.replay_to_tick
            ));
        }

        let expected_from = trace.replay_from_tick;
        let expected_count = executed_tick - expected_from + 1;
        if replayed_steps.len() as u64 != expected_count {
            return Err(format!(
                "rollback replay truncated/incomplete for {}..={}: expected {} replayed steps, got {}",
                expected_from,
                executed_tick,
                expected_count,
                replayed_steps.len()
            ));
        }

        let expected_post_units = pre_counters.unit_steps + expected_count;
        let expected_post_phys = pre_counters.physics_steps + expected_count;
        if post_counters.unit_steps != expected_post_units
            || post_counters.physics_steps != expected_post_phys
        {
            return Err(format!(
                "rollback replay real sim/physics step counter mismatch for {}..={}: pre=({},{}) post=({},{}) expected_delta={}",
                expected_from,
                executed_tick,
                pre_counters.unit_steps,
                pre_counters.physics_steps,
                post_counters.unit_steps,
                post_counters.physics_steps,
                expected_count
            ));
        }

        for (idx, step) in replayed_steps.iter().enumerate() {
            let offset = idx as u64;
            let expected_tick = expected_from + offset;
            if step.gameplay_tick != expected_tick {
                return Err(format!(
                    "rollback replay non-contiguous tick at index {idx}: expected {expected_tick}, got {}",
                    step.gameplay_tick
                ));
            }
            if !step.is_replay {
                return Err(format!(
                    "rollback replay tick {expected_tick} was not executed inside stock Rollback schedule"
                ));
            }
            let expected_u = pre_counters.unit_steps + offset + 1;
            let expected_p = pre_counters.physics_steps + offset + 1;
            if step.sim_unit_steps != expected_u || step.sim_physics_steps != expected_p {
                return Err(format!(
                    "rollback replay tick {expected_tick} per-tick counter mismatch: got ({},{}) expected ({},{})",
                    step.sim_unit_steps, step.sim_physics_steps, expected_u, expected_p
                ));
            }
            for &player in roster {
                let Some(step_inp) = step.inputs_by_player.get(&player) else {
                    return Err(format!(
                        "rollback replay tick {expected_tick} missing applied input for player {player}"
                    ));
                };
                let applied = journal
                    .applied_inputs
                    .get(&player)
                    .and_then(|m| m.get(&expected_tick));
                if applied != Some(step_inp) {
                    return Err(format!(
                        "rollback replay tick {expected_tick} applied_inputs mismatch for player {player}"
                    ));
                }
                if let Some(actual) = journal
                    .actual_inputs
                    .get(&player)
                    .and_then(|m| m.get(&expected_tick))
                    && actual != step_inp
                {
                    return Err(format!(
                        "rollback replay tick {expected_tick} did not apply actual input for player {player}"
                    ));
                }
            }
        }

        Ok(expected_from)
    }

    fn execute_forward_rollback_tick(&mut self, tick: u64) -> Result<(), SessionError> {
        let now = Instant::now();
        let fixed_dt = self.fixed_tick_duration();
        let pre_counters = self.sim_step_counters();
        let roster = self.local_roster.clone().unwrap_or_default();

        let (post_counters, captured, validation_res, total_us) = {
            let app = self.app.as_mut().expect("headless app initialized");
            {
                let world = app.world_mut();
                world.resource_mut::<SessionInputJournal>().captured_steps.clear();
                world.resource_mut::<LockstepTickGate>().allow_sim_step = true;
                set_physics_paused(world, false);
                if let Some(mut vtime) = world.get_resource_mut::<Time<Virtual>>() {
                    vtime.set_relative_speed(1.0);
                    vtime.unpause();
                }
            }

            // Execute EXACTLY ONE FixedUpdate + Avian FixedPostUpdate + Lightyear UpdateHistory.
            let step_t0 = Instant::now();
            app.insert_resource(TimeUpdateStrategy::ManualDuration(fixed_dt));
            app.update();
            let total_us = Instant::now().saturating_duration_since(step_t0).as_micros() as u64;

            let world = app.world_mut();
            world.resource_mut::<LockstepTickGate>().allow_sim_step = false;
            set_physics_paused(world, true);
            let post = *world.resource::<ArenaSimStepCounters>();
            let steps = std::mem::take(&mut world.resource_mut::<SessionInputJournal>().captured_steps);
            let validation = Self::validate_forward_step(
                tick,
                &roster,
                pre_counters,
                post,
                &steps,
                world.resource::<SessionInputJournal>(),
            );
            (post, steps, validation, total_us)
        };

        self.flush_outbound_link_packets();

        if let Err(reason) = validation_res {
            let _ = post_counters;
            return Err(self.fail_with(SessionError::Connection(reason)));
        }

        let step = captured
            .into_iter()
            .next()
            .expect("validated forward step has length 1");

        let step_done_at = Instant::now();
        let confirmed_now = self.cached_progress.and_then(|p| p.confirmed);
        if self.config.enable_perf_metrics {
            let step_us = total_us.saturating_sub(step.snapshot_save_us);
            self.perf.push_step(TickCpuSample {
                tick,
                step_us,
                snapshot_save_us: step.snapshot_save_us,
                total_us,
            });
            self.perf.on_tick_executed(tick, step_done_at);
            self.perf
                .push_confirm_lag(tick.saturating_sub(confirmed_now.unwrap_or(0)));
        }

        self.lockstep_executed_tick = tick;
        self.tick_first_calculated_at.entry(tick).or_insert(now);

        let wall_ms = self
            .ready_started_at
            .map(|o| now.saturating_duration_since(o).as_millis() as u64)
            .unwrap_or(0);

        self.staged_effects_by_tick
            .insert(step.gameplay_tick, step.effects);
        if let Some(cp) = step.checkpoint {
            self.staged_checkpoints_by_tick
                .insert(step.gameplay_tick, (cp, step.inputs_by_player.clone()));
        }
        self.cached_snapshot = Some(step.snapshot.clone());
        self.cached_state_hash = Some(step.state_hash.clone());
        self.cached_extended_state_hash = Some(step.extended_state_hash.clone());
        self.push_tick_record(LockstepTickRecord {
            epoch: self.epoch,
            gameplay_tick: step.gameplay_tick,
            network_tick: step.network_tick,
            substep_count: step.substep_count,
            sim_unit_steps: step.sim_unit_steps,
            sim_physics_steps: step.sim_physics_steps,
            confirmed_tick: confirmed_now,
            wall_ms,
            state_hash: step.state_hash,
            extended_state_hash: step.extended_state_hash,
            is_replay: step.is_replay,
            is_provisional: step.is_provisional,
            unit_contact_ticks: step.unit_contact_ticks,
            applied_orders: step.applied_orders,
            inputs_by_player: step.inputs_by_player,
            snapshot: step.snapshot,
        });

        self.advance_rollback_confirmation_and_publish(now)
    }

    fn trigger_stock_lightyear_rollback(
        &mut self,
        mismatch_tick: u64,
        now: Instant,
    ) -> Result<(), SessionError> {
        let executed = self.lockstep_executed_tick;
        if mismatch_tick == 0 || mismatch_tick > executed {
            return Ok(());
        }
        let max_rollback = u64::from(self.rollback_history_cap());
        if executed.saturating_sub(mismatch_tick) >= max_rollback {
            self.history_overflow_count += 1;
            return Err(self.fail_with(SessionError::Connection(format!(
                "rollback mismatch at tick {mismatch_tick} exceeds Lightyear history window {max_rollback} (calculated={executed})"
            ))));
        }

        let pre_snapshot = self.cached_snapshot.clone();
        let pre_state_hash = self.cached_state_hash.clone().unwrap_or_default();
        let pre_ext_hash = self.cached_extended_state_hash.clone().unwrap_or_default();
        let pre_contact_ticks = self
            .app
            .as_ref()
            .and_then(|app| app.world().get_resource::<ArenaCollisionStats>())
            .map_or(0, |s| s.unit_contact_ticks);
        let pre_counters = self.sim_step_counters();
        let roster = self.local_roster.clone().unwrap_or_default();

        let (replayed_steps, completed_rollbacks, post_contact_ticks, validation_res) = {
            let app = self.app.as_mut().expect("headless app initialized");
            let origin = *app.world().resource::<SessionOriginTick>();
            let mismatch_raw = origin.gameplay_to_raw(mismatch_tick);
            {
                let world = app.world_mut();
                {
                    let mut journal = world.resource_mut::<SessionInputJournal>();
                    journal.captured_steps.clear();
                    journal.completed_rollbacks.clear();
                }
                world.resource_mut::<LockstepTickGate>().allow_sim_step = false;
                set_physics_paused(world, true);
                let pm = world.resource::<PredictionManager>();
                pm.earliest_mismatch_input.tick.set_if_lower(mismatch_raw);
                pm.earliest_mismatch_input
                    .has_mismatches
                    .store(true, Ordering::Release);
            }

            // Trigger stock Lightyear `RollbackPlugin` in PreUpdate (`Check -> Prepare ->
            // lightyear_avian3d::restore_* -> before_rollback_open_gate -> run_rollback ->
            // after_rollback_close_gate -> EndRollback`) with ZERO forward ticks!
            app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
            app.update();

            let world = app.world_mut();
            let post_counters = *world.resource::<ArenaSimStepCounters>();
            let contacts = world.resource::<ArenaCollisionStats>().unit_contact_ticks;
            let (steps, traces) = {
                let mut journal = world.resource_mut::<SessionInputJournal>();
                (
                    std::mem::take(&mut journal.captured_steps),
                    std::mem::take(&mut journal.completed_rollbacks),
                )
            };
            let validation = Self::validate_rollback_replay(
                mismatch_tick,
                executed,
                &roster,
                pre_counters,
                post_counters,
                &steps,
                &traces,
                world.resource::<SessionInputJournal>(),
            );
            (steps, traces, contacts, validation)
        };

        self.flush_outbound_link_packets();

        // Fail-closed: if stock Lightyear did not actually restore & replay the complete
        // contiguous range through `executed` with real ECS/Avian steps and actual inputs,
        // transition to `SessionState::Failed` BEFORE mutating staged effects or advancing confirmation.
        let replay_from_tick = match validation_res {
            Ok(from) => from,
            Err(reason) => {
                return Err(self.fail_with(SessionError::Connection(reason)));
            }
        };

        // Drain all speculative effects staged at or after `replay_from_tick` so we can identify
        // any false speculative events cancelled by the verified rollback replay (Task 1.6.5).
        let prior_speculative: Vec<GameEffectRecord> = self
            .staged_effects_by_tick
            .split_off(&replay_from_tick)
            .into_values()
            .flatten()
            .collect();

        let wall_ms = self
            .ready_started_at
            .map(|o| now.saturating_duration_since(o).as_millis() as u64)
            .unwrap_or(0);
        let confirmed_now = self.cached_progress.and_then(|p| p.confirmed);

        let mut new_effects_in_range: Vec<GameEffectRecord> = Vec::new();
        for step in replayed_steps {
            new_effects_in_range.extend(step.effects.iter().cloned());
            self.staged_effects_by_tick
                .insert(step.gameplay_tick, step.effects);
            if let Some(cp) = step.checkpoint {
                self.staged_checkpoints_by_tick
                    .insert(step.gameplay_tick, (cp, step.inputs_by_player.clone()));
            }
            self.cached_snapshot = Some(step.snapshot.clone());
            self.cached_state_hash = Some(step.state_hash.clone());
            self.cached_extended_state_hash = Some(step.extended_state_hash.clone());
            self.push_tick_record(LockstepTickRecord {
                epoch: self.epoch,
                gameplay_tick: step.gameplay_tick,
                network_tick: step.network_tick,
                substep_count: step.substep_count,
                sim_unit_steps: step.sim_unit_steps,
                sim_physics_steps: step.sim_physics_steps,
                confirmed_tick: confirmed_now,
                wall_ms,
                state_hash: step.state_hash,
                extended_state_hash: step.extended_state_hash,
                // Preserve genuine `step.is_replay` observed inside FixedPostUpdate (never forced).
                is_replay: step.is_replay,
                is_provisional: step.is_provisional,
                unit_contact_ticks: step.unit_contact_ticks,
                applied_orders: step.applied_orders,
                inputs_by_player: step.inputs_by_player,
                snapshot: step.snapshot,
            });
        }

        // Identify speculative events that existed BEFORE rollback and were cancelled by replay.
        let cancelled_speculative_events: Vec<GameEffectRecord> = prior_speculative
            .into_iter()
            .filter(|prev| {
                !new_effects_in_range.iter().any(|next| {
                    next.tick == prev.tick
                        && next.source == prev.source
                        && next.effect == prev.effect
                })
            })
            .collect();
        self.cancelled_speculative_event_count += cancelled_speculative_events.len() as u64;

        let post_state_hash = self.cached_state_hash.clone().unwrap_or_default();
        let post_ext_hash = self.cached_extended_state_hash.clone().unwrap_or_default();
        let max_provisional_pos_err_m = match (&pre_snapshot, &self.cached_snapshot) {
            (Some(before), Some(after)) => metrics::max_snapshot_pos_jump_m(before, after),
            _ => 0.0,
        };

        for trace in completed_rollbacks {
            let replayed_ticks = trace
                .replay_to_tick
                .saturating_sub(trace.replay_from_tick)
                .saturating_add(1);
            self.rollback_count += 1;
            self.total_replayed_ticks += replayed_ticks;
            self.max_rollback_depth = self.max_rollback_depth.max(replayed_ticks);
            self.total_rollback_duration_us += trace.duration_us;
            self.max_rollback_duration_us = self.max_rollback_duration_us.max(trace.duration_us);
            if self.config.enable_perf_metrics {
                self.perf.push_rollback(RollbackCpuSample {
                    restore_tick: trace.restore_tick,
                    replay_from_tick: trace.replay_from_tick,
                    replay_to_tick: trace.replay_to_tick,
                    depth: replayed_ticks,
                    restore_us: trace.restore_us,
                    replay_frame_us: trace.duration_us,
                    max_provisional_pos_err_m,
                });
            }
            self.push_rollback_correction(RollbackCorrectionRecord {
                rollback_index: self.rollback_count,
                wall_ms,
                restore_tick: trace.restore_tick,
                replay_from_tick: trace.replay_from_tick,
                replay_to_tick: trace.replay_to_tick,
                replayed_ticks,
                duration_us: trace.duration_us,
                pre_rollback_state_hash: pre_state_hash.clone(),
                post_rollback_state_hash: post_state_hash.clone(),
                pre_rollback_extended_hash: pre_ext_hash.clone(),
                post_rollback_extended_hash: post_ext_hash.clone(),
                pre_rollback_contact_ticks: pre_contact_ticks,
                post_rollback_contact_ticks: post_contact_ticks,
                cancelled_speculative_events: cancelled_speculative_events.clone(),
            });
        }

        Ok(())
    }

    /// Advances `Progress.confirmed` strictly along the contiguous hole-free frontier
    /// (ONLY after verifying every newly confirmed tick actually executed with all players'
    /// final inputs), measures confirmation latency, publishes irreversible Task 1.6.5 effects &
    /// `GameEvent::OrderApplied` exact-once, and compacts bounded sliding windows.
    fn advance_rollback_confirmation_and_publish(
        &mut self,
        now: Instant,
    ) -> Result<(), SessionError> {
        let prev_confirmed = self.cached_progress.and_then(|p| p.confirmed).unwrap_or(0);
        let candidate = self
            .lockstep_ledger
            .as_ref()
            .and_then(ContiguousInputLedger::global_contiguous_confirmed_tick)
            .map(|c| c.min(self.lockstep_executed_tick))
            .unwrap_or(0);
        let next_confirmed_u64 = prev_confirmed.max(candidate).min(self.lockstep_executed_tick);

        // Fail-closed double lock: before advancing `confirmed` or publishing any irreversible
        // effect for tick `t`, verify that EVERY player's applied input on tick `t` equals their
        // actual received input and tick `t` was finalized (not left stale/provisional after a
        // missed replay).
        if next_confirmed_u64 > prev_confirmed
            && let Some(app) = self.app.as_ref()
        {
            let journal = app.world().resource::<SessionInputJournal>();
            let roster = self.local_roster.as_deref().unwrap_or(&[]);
            for t in (prev_confirmed + 1)..=next_confirmed_u64 {
                for &player in roster {
                    let actual = journal.actual_inputs.get(&player).and_then(|m| m.get(&t));
                    let applied = journal.applied_inputs.get(&player).and_then(|m| m.get(&t));
                    if actual.is_none() || applied != actual {
                        return Err(self.fail_with(SessionError::Connection(format!(
                            "cannot confirm tick {t}: applied input for player {player} does not match actual input (unreplayed mismatch)"
                        ))));
                    }
                }
            }
        }

        let confirmed = (next_confirmed_u64 > 0).then_some(next_confirmed_u64);

        if next_confirmed_u64 > prev_confirmed {
            // `now` was sampled before possible rollback and the current fixed step.
            // Confirmation must never precede actual execution or replay completion.
            if self.config.enable_perf_metrics {
                self.perf.on_tick_confirmed(next_confirmed_u64, Instant::now());
            }
            for t in (prev_confirmed + 1)..=next_confirmed_u64 {
                if let Some((cp, inputs)) = self.staged_checkpoints_by_tick.remove(&t) {
                    if self.config.enable_perf_metrics {
                        self.perf.last_checkpoint_bytes = metrics::serialized_json_len(&cp);
                    }
                    self.confirmed_history.record_confirmed(t, cp, inputs);
                }
                if let Some(calc_at) = self.tick_first_calculated_at.remove(&t) {
                    let lat_ms = now.saturating_duration_since(calc_at).as_millis() as u64;
                    self.confirm_latency_samples += 1;
                    self.sum_confirm_latency_ms += lat_ms;
                    self.max_confirm_latency_ms = self.max_confirm_latency_ms.max(lat_ms);
                }
                if let Some(effects) = self.staged_effects_by_tick.remove(&t) {
                    for eff in effects {
                        if let GameEffectKind::OrderApplied { order_id, .. } = &eff.effect {
                            if !self.published_orders.insert((eff.source, *order_id)) {
                                continue;
                            }
                            self.ready_events.push(GameEvent::OrderApplied {
                                epoch: self.epoch,
                                tick: eff.tick,
                                player: eff.source,
                                id: *order_id,
                            });
                        }
                        self.push_confirmed_effect(eff);
                    }
                }
            }

            if let Some(ledger) = self.lockstep_ledger.as_mut() {
                ledger.compact_through(next_confirmed_u64);
            }
            let keep_from = next_confirmed_u64
                .saturating_sub(self.config.lockstep_history_window as u64)
                .max(1);
            if let Some(app) = self.app.as_mut() {
                app.world_mut()
                    .resource_mut::<SessionInputJournal>()
                    .prune_before(keep_from);
            }
            let retained_ts = self.tick_first_calculated_at.split_off(&keep_from);
            self.tick_first_calculated_at = retained_ts;
        }

        self.cached_progress = Some(Progress {
            epoch: self.epoch,
            calculated: self.lockstep_executed_tick,
            confirmed,
        });
        Ok(())
    }

    fn refresh_ready_state(&mut self) -> Result<(), SessionError> {
        if self.is_lockstep() {
            let confirmed = self
                .lockstep_ledger
                .as_ref()
                .and_then(ContiguousInputLedger::global_contiguous_confirmed_tick)
                .map(|c| c.min(self.lockstep_executed_tick))
                .filter(|&c| c > 0);
            self.cached_progress = Some(Progress {
                epoch: self.epoch,
                calculated: self.lockstep_executed_tick,
                confirmed,
            });
            return Ok(());
        }

        self.advance_rollback_confirmation_and_publish(Instant::now())
    }
}

fn build_initial_snapshot(
    tick_rate_hz: u32,
    room_seed: u64,
    arena_half_extent: f32,
    poses: &[SpawnPose],
) -> ArenaSnapshot {
    let players = poses
        .iter()
        .map(|p| PlayerCubeState {
            id: p.id,
            color_index: p.color_index,
            position: p.position,
            velocity: [0.0, 0.0, 0.0],
            yaw: p.yaw,
            input: MoveInput::default(),
            move_target: None,
        })
        .collect();
    ArenaSnapshot {
        tick: 0,
        tick_rate_hz,
        room_seed,
        arena_half_extent,
        players,
    }
}

impl GameSession for LightyearAvianSession {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            mode: self.config.sync_mode,
            late_join: self.config.dynamic_membership,
            host_migration: self.config.dynamic_membership,
        }
    }

    fn state(&self) -> SessionState {
        self.state
    }

    fn join(&mut self, room: &str) -> Result<(), SessionError> {
        if self.state != SessionState::Idle {
            return Err(SessionError::AlreadyJoined);
        }
        self.config.validate()?;

        self.reset_internal_state();
        self.epoch += 1;
        self.room_id = room.trim().to_string();
        self.transport = Some(MatchboxP2PTransport::connect(
            &self.config.signaling_url,
            &self.room_id,
        ));
        self.app = Some(self.build_headless_app(&self.room_id));
        let now = Instant::now();
        self.connect_started_at = Some(now);
        self.last_poll_at = Some(now);
        self.state = SessionState::Connecting;
        Ok(())
    }

    fn leave(&mut self) {
        if self.config.dynamic_membership
            && self.state == SessionState::Ready
            && let Some(local_id) = self.local_player_id
            && let Some(t) = self.transport.as_mut()
        {
            let msg = ControlMessage::Leaving {
                epoch: self.epoch,
                player_id: local_id,
            };
            for peer_id in t.connected_peer_ids() {
                t.send_control_to_peer(peer_id, &msg);
            }
            let _ = t.poll();
            #[cfg(not(target_arch = "wasm32"))]
            {
                std::thread::sleep(Duration::from_millis(20));
                let _ = t.poll();
            }
        }
        self.reset_internal_state();
        self.room_id.clear();
        self.state = SessionState::Idle;
    }

    fn poll(&mut self) -> Result<(), SessionError> {
        match self.state {
            SessionState::Idle => return Ok(()),
            SessionState::Failed => {
                return Err(SessionError::Connection(
                    self.last_error
                        .clone()
                        .unwrap_or_else(|| "session is in Failed state".to_string()),
                ));
            }
            SessionState::Connecting | SessionState::Ready => {}
        }

        if self.state == SessionState::Ready
            && let Some(active) = self.lockstep_active_pause.as_mut()
        {
            active.polls_during_pause += 1;
            self.lockstep_polls_while_paused += 1;
        }

        let events = self
            .transport
            .as_mut()
            .map(MatchboxP2PTransport::poll)
            .unwrap_or_default();

        for ev in events {
            match ev {
                MatchboxTransportEvent::LocalAssigned { player_id, .. } => {
                    let effective_local = self.config.player_id_override.unwrap_or(player_id);
                    self.local_player_id = Some(effective_local);
                    self.local_assigned_at = Some(Instant::now());
                    self.local_handshake = Some(
                        self.config.build_handshake(&self.room_id, effective_local),
                    );
                    self.send_pending_hellos();
                }
                MatchboxTransportEvent::PeerConnected { player_id, .. } => {
                    self.locally_disconnected_players.remove(&player_id);
                    self.send_pending_hellos();
                }
                MatchboxTransportEvent::PeerDisconnected { player_id, .. } => {
                    self.locally_disconnected_players.insert(player_id);
                    if let (Some(app), Some(&link_entity)) =
                        (self.app.as_mut(), self.peer_links.get(&player_id))
                        && let Ok(mut entity_mut) = app.world_mut().get_entity_mut(link_entity)
                    {
                        entity_mut.insert(Unlinked {
                            reason: UnlinkReason::ByPeer(format!(
                                "WebRTC peer {player_id} disconnected"
                            )),
                        });
                    }
                    if self.config.dynamic_membership {
                        self.handle_active_peer_departure(player_id, false)?;
                    } else if self.state == SessionState::Connecting && self.ch1_handshake_complete {
                        return Err(self.fail_with(SessionError::Connection(format!(
                            "peer {player_id} disconnected during P2P start barrier"
                        ))));
                    }
                }
                MatchboxTransportEvent::ControlReceived {
                    from_peer,
                    from_player,
                    message,
                } => match *message {
                    ControlMessage::Hello(remote_hs) => {
                        if self.config.dynamic_membership {
                            self.handle_dynamic_hello(from_peer, remote_hs)?;
                        } else {
                            let negotiated_remote_id = remote_hs.player_id;
                            if let Some(t) = self.transport.as_mut() {
                                t.bind_peer_player_id(from_peer, negotiated_remote_id);
                            }
                            self.send_pending_hellos();
                            if let Some(local_hs) = &self.local_handshake
                                && let Err(reason) = local_hs.check_compatible(&remote_hs)
                            {
                                if let Some(t) = self.transport.as_mut() {
                                    t.send_control_to_peer(
                                        from_peer,
                                        &ControlMessage::Reject {
                                            reason: reason.clone(),
                                        },
                                    );
                                }
                                return Err(self.fail_with(SessionError::Rejected(reason)));
                            }
                            self.remote_hellos.insert(negotiated_remote_id, remote_hs);
                        }
                    }
                    ControlMessage::RosterConfirm {
                        roster,
                        initial_state_hash,
                    } => {
                        let resolved_player = self
                            .transport
                            .as_ref()
                            .and_then(|t| t.player_for_peer(from_peer))
                            .unwrap_or(from_player);
                        self.remote_confirms
                            .insert(resolved_player, (roster, initial_state_hash));
                    }
                    ControlMessage::Reject { reason } => {
                        return Err(self.fail_with(SessionError::Rejected(reason)));
                    }
                    other => {
                        let resolved_player = self
                            .transport
                            .as_ref()
                            .and_then(|t| t.player_for_peer(from_peer))
                            .unwrap_or(from_player);
                        self.handle_dynamic_control_message(from_peer, resolved_player, other)?;
                    }
                },
                MatchboxTransportEvent::ControlDecodeError {
                    from_peer,
                    from_player,
                    error,
                } => {
                    let reason = format!(
                        "invalid control message on ch1 from peer {from_player}: {error}"
                    );
                    if let Some(t) = self.transport.as_mut() {
                        t.send_control_to_peer(
                            from_peer,
                            &ControlMessage::Reject {
                                reason: reason.clone(),
                            },
                        );
                    }
                    return Err(self.fail_with(SessionError::Rejected(reason)));
                }
                MatchboxTransportEvent::LinkPacketReceived {
                    from_peer,
                    from_player,
                    payload,
                } => {
                    let resolved_player = self
                        .transport
                        .as_ref()
                        .and_then(|t| t.player_for_peer(from_peer))
                        .unwrap_or(from_player);
                    self.ingest_transport_ch0_packet(resolved_player, payload);
                }
                MatchboxTransportEvent::SignalingStatusChanged { .. } => {
                    // Tracked inside MatchboxP2PTransport diagnostics; established DataChannels stay active.
                }
                MatchboxTransportEvent::FatalError(err) => {
                    return Err(self.fail_with(SessionError::Connection(err)));
                }
            }
        }

        // Re-validate any Hellos that arrived before LocalAssigned completed.
        if let Some(local_hs) = self.local_handshake.clone() {
            for (&from_player, remote_hs) in &self.remote_hellos {
                if let Err(reason) = local_hs.check_compatible(remote_hs) {
                    if let Some(t) = self.transport.as_mut() {
                        t.send_control(
                            from_player,
                            &ControlMessage::Reject {
                                reason: reason.clone(),
                            },
                        );
                    }
                    return Err(self.fail_with(SessionError::Rejected(reason)));
                }
            }
        }

        if self.state == SessionState::Connecting {
            if self.pending_epoch_activation.is_some() {
                self.poll_pending_epoch_activation()?;
                return Ok(());
            }
            self.send_pending_hellos();
            self.try_advance_ch1_handshake()?;
            if self.state == SessionState::Ready {
                return Ok(());
            }

            let now = Instant::now();
            if self.p2p_start_triggered {
                let wall_dt = self
                    .last_poll_at
                    .map(|prev| now.saturating_duration_since(prev))
                    .unwrap_or(Duration::from_millis(10));
                self.last_poll_at = Some(now);
                // Advance pre-game Ping/Sync/P2PSession clocks while Connecting.
                let service_dt = wall_dt.clamp(Duration::from_millis(5), Duration::from_millis(40));

                if let Some(app) = self.app.as_mut() {
                    app.insert_resource(TimeUpdateStrategy::ManualDuration(service_dt));
                    app.update();
                }
                self.flush_outbound_link_packets();

                if let Some(marker) = self
                    .app
                    .as_ref()
                    .and_then(|app| app.world().get_resource::<P2PReadyMarker>())
                    .copied()
                {
                    self.p2p_start_tick = Some(marker.start_tick);
                    self.state = SessionState::Ready;
                    if self.is_lockstep() {
                        self.init_lockstep_ready_state();
                    } else {
                        self.init_rollback_ready_state();
                    }
                    return Ok(());
                }
            } else {
                self.last_poll_at = Some(now);
            }

            if let Some(started) = self.connect_started_at
                && now.saturating_duration_since(started) >= self.config.handshake_timeout
            {
                let msg = format!(
                    "timed out after {:?} waiting for ch1 handshake / P2PStart (peers={}, ch1_complete={}, p2p_triggered={}, late_join={})",
                    self.config.handshake_timeout,
                    self.transport.as_ref().map_or(0, |t| t.peer_count()),
                    self.ch1_handshake_complete,
                    self.p2p_start_triggered,
                    self.late_join_client.is_some()
                );
                return Err(self.fail_with(SessionError::Connection(msg)));
            }
        } else if self.state == SessionState::Ready {
            if self.pending_epoch_activation.is_some() {
                self.poll_pending_epoch_activation()?;
                return Ok(());
            }
            if self.deferred_epoch_commit.is_some() {
                self.try_apply_deferred_epoch_commit()?;
                if self.pending_epoch_activation.is_some() {
                    self.poll_pending_epoch_activation()?;
                    return Ok(());
                }
            }
            if self.active_recovery.is_some() {
                self.check_dynamic_transition_timeouts()?;
                return Ok(());
            }
            // Both strict Lockstep and Rollback pump network I/O, NACK/repairs, and (in Rollback)
            // stock Lightyear rollbacks in PreUpdate without advancing forward gameplay ticks.
            self.pump_lockstep_network()?;
            self.refresh_ready_state()?;
            if self.active_proposal.is_some() {
                self.try_progress_active_proposal()?;
                self.check_dynamic_transition_timeouts()?;
            }
        }

        Ok(())
    }

    fn submit(&mut self, command: Command) -> Result<(), SessionError> {
        if self.state != SessionState::Ready {
            return Err(SessionError::NotReady);
        }
        if self.pending_epoch_activation.is_some() || self.active_recovery.is_some() {
            match command {
                Command::Input(mv) => {
                    self.transition_held_input = Some(mv.clamped());
                }
                Command::MoveOrder { id, target } => {
                    self.transition_pending_orders
                        .push_back(TickOrder::move_primary(id, target));
                }
            }
            return Ok(());
        }
        let now = Instant::now();
        let base_tick = self
            .lockstep_ledger
            .as_ref()
            .map_or(0, ContiguousInputLedger::base_tick);
        let latest_local = self
            .lockstep_ledger
            .as_ref()
            .map_or(0, ContiguousInputLedger::latest_local_tick);
        let lead_in_end = base_tick.saturating_add(u64::from(self.config.input_delay_ticks));
        let target_apply_tick = latest_local.max(lead_in_end).saturating_add(1);

        let app = self.app.as_mut().ok_or(SessionError::NotReady)?;
        let mut inbox = app.world_mut().resource_mut::<LocalCommandInbox>();
        match command {
            Command::Input(mv) => {
                let clamped = mv.clamped();
                if self.config.enable_perf_metrics && clamped != inbox.held_input {
                    self.perf.record_submit(
                        CommandLatencyKind::DirectControl,
                        target_apply_tick,
                        None,
                        now,
                    );
                }
                inbox.held_input = clamped;
            }
            Command::MoveOrder { id, target } => {
                if self.config.enable_perf_metrics {
                    self.perf.record_submit(
                        CommandLatencyKind::RtsOrder,
                        target_apply_tick,
                        Some(id),
                        now,
                    );
                }
                inbox
                    .pending_orders
                    .push_back(TickOrder::move_primary(id, target));
            }
        }
        Ok(())
    }

    fn advance(&mut self, elapsed: Duration) -> Result<(), SessionError> {
        if self.state != SessionState::Ready {
            return Err(SessionError::NotReady);
        }
        if self.pending_epoch_activation.is_some() {
            self.poll_pending_epoch_activation()?;
            return Ok(());
        }
        if self.active_recovery.is_some() {
            self.check_dynamic_transition_timeouts()?;
            return Ok(());
        }
        let activation_cap = self.active_proposal.as_ref().map(|p| p.activation_tick);
        let fixed_dt = self.fixed_tick_duration();
        self.lockstep_accumulator += elapsed;
        if let Some(active) = self.lockstep_active_pause.as_mut() {
            active.advance_calls_during_pause += 1;
        }

        // First drain any freshly delivered network inputs (and run any due rollback replays)
        // without advancing forward simulation ticks.
        self.pump_lockstep_network()?;

        if self.is_lockstep() {
            while self.lockstep_accumulator >= fixed_dt {
                let next_tick = self.lockstep_executed_tick + 1;
                if activation_cap.is_some_and(|cap| next_tick > cap) {
                    self.lockstep_accumulator = Duration::ZERO;
                    break;
                }
                let produce_up_to = next_tick + u64::from(self.config.input_delay_ticks);
                self.produce_local_lockstep_inputs_up_to(produce_up_to);

                let maybe_inputs = self
                    .lockstep_ledger
                    .as_ref()
                    .and_then(|l| l.collect_tick_inputs(next_tick));

                if let Some(inputs_by_player) = maybe_inputs {
                    self.close_lockstep_pause(Instant::now());
                    self.lockstep_accumulator -= fixed_dt;
                    let t_step = Instant::now();
                    self.execute_admitted_lockstep_tick(next_tick, inputs_by_player);
                    self.last_step_ms = t_step.elapsed().as_secs_f32() * 1000.0;
                } else {
                    let missing = self
                        .lockstep_ledger
                        .as_ref()
                        .map(|l| l.missing_peers_for(next_tick))
                        .unwrap_or_default();
                    self.open_or_update_lockstep_pause(
                        next_tick,
                        missing,
                        "waiting_for_remote_input",
                    );
                    // Cap backlog while paused so resume steps cleanly without runaway catch-up.
                    let max_backlog = fixed_dt.saturating_mul(4);
                    if self.lockstep_accumulator > max_backlog {
                        self.lockstep_accumulator = max_backlog;
                    }
                    // Keep network I/O, NACKs, and retransmissions active during pause.
                    self.pump_lockstep_network()?;
                    break;
                }
            }

            self.refresh_ready_state()?;
            if self.active_proposal.is_some() {
                self.try_progress_active_proposal()?;
            }
            return Ok(());
        }

        // Rollback + Prediction mode: step up to `confirmed + prediction_window_ticks`,
        // pausing simulation (with network/NACKs alive) if the prediction window is exceeded.
        while self.lockstep_accumulator >= fixed_dt {
            let next_tick = self.lockstep_executed_tick + 1;
            if activation_cap.is_some_and(|cap| next_tick > cap) {
                self.lockstep_accumulator = Duration::ZERO;
                break;
            }
            let produce_up_to = next_tick + u64::from(self.config.input_delay_ticks);
            self.produce_local_lockstep_inputs_up_to(produce_up_to);

            let confirmed_now = self
                .cached_progress
                .and_then(|p| p.confirmed)
                .unwrap_or(0);
            let max_allowed_calc =
                confirmed_now.saturating_add(u64::from(self.config.prediction_window_ticks));

            if next_tick > max_allowed_calc {
                let waiting_for = confirmed_now + 1;
                let missing = self
                    .lockstep_ledger
                    .as_ref()
                    .map(|l| l.missing_peers_for(waiting_for))
                    .unwrap_or_default();
                self.open_or_update_lockstep_pause(
                    waiting_for,
                    missing,
                    "prediction_window_exceeded",
                );
                let max_backlog = fixed_dt.saturating_mul(4);
                if self.lockstep_accumulator > max_backlog {
                    self.lockstep_accumulator = max_backlog;
                }
                self.pump_lockstep_network()?;
                break;
            }

            self.close_lockstep_pause(Instant::now());
            self.lockstep_accumulator -= fixed_dt;
            let t_step = Instant::now();
            self.execute_forward_rollback_tick(next_tick)?;
            self.last_step_ms = t_step.elapsed().as_secs_f32() * 1000.0;
        }

        self.refresh_ready_state()?;
        if self.active_proposal.is_some() {
            self.try_progress_active_proposal()?;
        }
        Ok(())
    }

    fn local_player_id(&self) -> Option<PlayerId> {
        (self.state == SessionState::Ready)
            .then_some(self.local_player_id)
            .flatten()
    }

    fn progress(&self) -> Option<Progress> {
        (self.state == SessionState::Ready)
            .then_some(self.cached_progress)
            .flatten()
    }

    fn snapshot(&self) -> Option<&ArenaSnapshot> {
        (self.state == SessionState::Ready)
            .then_some(self.cached_snapshot.as_ref())
            .flatten()
    }

    fn drain_events(&mut self) -> Vec<GameEvent> {
        std::mem::take(&mut self.ready_events)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use lightyear_inputs::input_message::ActionStateSequence;
    use lightyear_sync::prelude::PredictionWindowWait;

    use super::*;
    use crate::signaling::spawn_signaling_server;

    fn drive_pair_until_ready(
        a: &mut LightyearAvianSession,
        b: &mut LightyearAvianSession,
        timeout: Duration,
    ) {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline
            && (a.state() != SessionState::Ready || b.state() != SessionState::Ready)
        {
            a.poll().expect("poll a while connecting");
            b.poll().expect("poll b while connecting");
            std::thread::sleep(Duration::from_millis(12));
        }
        assert_eq!(a.state(), SessionState::Ready, "peer A not ready: {:?}", a.diagnostics());
        assert_eq!(b.state(), SessionState::Ready, "peer B not ready: {:?}", b.diagnostics());
    }

    /// Steps a session towards an exact `end_tick` boundary without accumulating
    /// extra `fixed_dt` backlog inside `lockstep_accumulator` while paused.
    /// When paused, `advance(Duration::ZERO)` keeps network/NACK polling active
    /// and consumes the single pending `fixed_dt` on unblock so CPU contention
    /// can never cause multi-tick catch-up to overshoot `end_tick`.
    fn step_session_towards_end(
        session: &mut LightyearAvianSession,
        fixed_dt: Duration,
        end_tick: u64,
    ) -> Result<(), SessionError> {
        if session.progress().is_some_and(|p| p.calculated < end_tick) {
            let dt = if session.is_lockstep_paused() {
                Duration::ZERO
            } else {
                fixed_dt
            };
            session.advance(dt)?;
        }
        Ok(())
    }

    #[test]
    fn rejects_invalid_config_before_starting() {
        let mut session = LightyearAvianSession::new(LightyearSessionConfig {
            sync_mode: SyncMode::StateSync,
            ..Default::default()
        });
        assert!(matches!(
            session.join("bad-mode"),
            Err(SessionError::Rejected(_))
        ));
        assert_eq!(session.state(), SessionState::Idle);

        // Lockstep must reject non-zero prediction_window_ticks explicitly.
        let mut bad_lockstep = LightyearAvianSession::new(LightyearSessionConfig {
            sync_mode: SyncMode::Lockstep,
            prediction_window_ticks: 4,
            ..Default::default()
        });
        assert!(matches!(
            bad_lockstep.join("bad-lockstep-window"),
            Err(SessionError::Rejected(_))
        ));
        assert_eq!(bad_lockstep.state(), SessionState::Idle);

        // Rollback must reject zero prediction_window_ticks explicitly (no silent override).
        let mut bad_rollback = LightyearAvianSession::new(LightyearSessionConfig {
            sync_mode: SyncMode::Rollback,
            prediction_window_ticks: 0,
            ..Default::default()
        });
        assert!(matches!(
            bad_rollback.join("bad-rollback-window"),
            Err(SessionError::Rejected(_))
        ));
        assert_eq!(bad_rollback.state(), SessionState::Idle);
    }

    /// RED / Negative Control proving WHY Lightyear 0.31's stock zero prediction window
    /// and stock `InputBuffer` are NOT sufficient on their own for strict hole-free Lockstep:
    ///
    /// 1. Stock `PredictionWindowWait::update(origin, None, 0)` returns `waiting == false`,
    ///    admitting the first gameplay tick WITHOUT any remote input (so `get_action_state`
    ///    falls back to `predict()`).
    /// 2. Stock `InputBuffer::set_raw` + `ActionStateSequence::update_buffer` under a burst
    ///    loss longer than `packet_redundancy` (15 ticks dropped > redundancy 10, containing a
    ///    one-shot order at tick 16) fills the missing gap with hold-last copies and advances
    ///    `last_remote_tick` across the hole, losing the one-shot order; any late older packet
    ///    (`end_tick <= last_remote_tick`) is then discarded by Lightyear's receiver guard.
    #[test]
    fn red_stock_lightyear_zero_window_and_input_buffer_violate_strict_lockstep() {
        // 1. Stock PredictionWindowWait with maximum_predicted_ticks = 0 permits tick 1 with confirmed = None.
        let mut wait = PredictionWindowWait::default();
        wait.update(Tick(15), None, 0);
        assert!(
            !wait.is_waiting(),
            "stock Lightyear PredictionWindowWait allows initial tick without remote input"
        );

        // 2. Stock InputBuffer + ActionStateSequence under burst loss > redundancy (10):
        // Remote produced ticks 1..=30 with a one-shot MoveOrder(201) at tick 16.
        let tick_dt = Duration::from_secs_f64(1.0 / 30.0);
        let mut sender_buf = Sr2InputBuffer::default();
        for t in 1..=30u32 {
            let mut inp = TickInput::empty();
            if t == 16 {
                inp.orders.push(TickOrder::move_primary(201, [-3.0, 0.0]));
            }
            sender_buf.set(Tick(t), Sr2ActionState(Sr2TickInput(inp)));
        }

        let mut recv_buf = Sr2InputBuffer::default();
        // Deliver packet 1..=10 cleanly.
        let seq1 = Sr2InputSequence::build_from_input_buffer(&sender_buf, 10, Tick(10)).unwrap();
        seq1.update_buffer(&mut recv_buf, Tick(10), tick_dt);
        assert_eq!(recv_buf.last_remote_tick, Some(Tick(10)));

        // Simulate burst loss of ticks 11..=25 (15 ticks > redundancy 10): next arriving packet is end_tick=30 (ticks 21..=30).
        let seq_newer = Sr2InputSequence::build_from_input_buffer(&sender_buf, 10, Tick(30)).unwrap();
        seq_newer.update_buffer(&mut recv_buf, Tick(30), tick_dt);

        // Stock InputBuffer jumped last_remote_tick to 30 over the hole 11..=20 and filled tick 16 with hold-last (NO order 201)!
        assert_eq!(recv_buf.last_remote_tick, Some(Tick(30)));
        assert!(
            recv_buf.get(Tick(16)).unwrap().0.0.orders.is_empty(),
            "stock InputBuffer silently filled missing tick 16 with hold-last, losing one-shot order 201"
        );
        // And Lightyear's receive_remote_player_input_messages guard `last_remote_tick >= message.end_tick`
        // rejects the delayed older packet (end_tick=20) that actually contained tick 16's order!
        assert!(
            recv_buf.last_remote_tick.is_some_and(|t| t >= Tick(20)),
            "stock Lightyear receiver guard discards delayed older packet end_tick=20 once last_remote_tick=30"
        );
    }

    #[test]
    fn incompatible_ch1_config_fails_cleanly_without_starting_gameplay() {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");

        let mut a = LightyearAvianSession::new(LightyearSessionConfig {
            signaling_url: sig_url.clone(),
            tick_rate_hz: 15,
            handshake_timeout: Duration::from_secs(6),
            ..Default::default()
        });
        let mut b = LightyearAvianSession::new(LightyearSessionConfig {
            signaling_url: sig_url,
            tick_rate_hz: 30, // deliberate mismatch!
            handshake_timeout: Duration::from_secs(6),
            ..Default::default()
        });

        a.join("mismatch-room").expect("join a");
        b.join("mismatch-room").expect("join b");

        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        let mut a_err = None;
        let mut b_err = None;
        while std::time::Instant::now() < deadline && (a_err.is_none() || b_err.is_none()) {
            if a_err.is_none()
                && let Err(e) = a.poll()
            {
                a_err = Some(e);
            }
            if b_err.is_none()
                && let Err(e) = b.poll()
            {
                b_err = Some(e);
            }
            std::thread::sleep(Duration::from_millis(12));
        }

        assert!(matches!(a_err, Some(SessionError::Rejected(_))), "a_err={a_err:?}");
        assert!(matches!(b_err, Some(SessionError::Rejected(_))), "b_err={b_err:?}");
        assert_eq!(a.state(), SessionState::Failed);
        assert_eq!(b.state(), SessionState::Failed);
        assert_eq!(a.snapshot(), None);
        assert_eq!(b.snapshot(), None);
        assert!(!a.diagnostics().p2p_started);
        assert!(!b.diagnostics().p2p_started);
    }

    #[test]
    fn two_peers_handshake_exchange_inputs_and_confirm_move_order_over_webrtc() {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");

        let cfg = LightyearSessionConfig {
            signaling_url: sig_url,
            sync_mode: SyncMode::Rollback,
            tick_rate_hz: 15,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 8,
            p2p_start_delay_ticks: 10,
            handshake_timeout: Duration::from_secs(10),
            ..Default::default()
        };

        let mut a = LightyearAvianSession::new(cfg.clone());
        let mut b = LightyearAvianSession::new(cfg);

        a.join("lightyear-smoke").expect("join a");
        b.join("lightyear-smoke").expect("join b");
        drive_pair_until_ready(&mut a, &mut b, Duration::from_secs(10));

        let id_a = a.local_player_id().expect("id a");
        let id_b = b.local_player_id().expect("id b");
        assert_ne!(id_a, id_b);
        assert_eq!(a.diagnostics().roster, b.diagnostics().roster);
        assert_eq!(
            a.diagnostics().initial_state_hash,
            b.diagnostics().initial_state_hash
        );

        let initial_a_pos_on_b = b
            .snapshot()
            .unwrap()
            .players
            .iter()
            .find(|p| p.id == id_a)
            .unwrap()
            .position;
        let initial_b_pos_on_a = a
            .snapshot()
            .unwrap()
            .players
            .iter()
            .find(|p| p.id == id_b)
            .unwrap()
            .position;

        // Bidirectional commands: A issues MoveOrder(17), B holds manual movement input.
        a.submit(Command::MoveOrder {
            id: 17,
            target: [8.0, -6.0],
        })
        .expect("submit order on a");
        b.submit(Command::Input(MoveInput {
            forward: 1,
            strafe: 0,
            turn: 0,
            world_relative: true,
            aim_yaw_q: None,
        }))
        .expect("submit input on b");

        let step = Duration::from_millis(67);
        let mut a_order_events = Vec::new();
        for _ in 0..35 {
            a.poll().expect("poll a");
            b.poll().expect("poll b");
            a.advance(step).expect("advance a");
            b.advance(step).expect("advance b");
            a_order_events.extend(a.drain_events());
            let _ = b.drain_events();
            std::thread::sleep(Duration::from_millis(15));
        }

        // Verify bidirectional remote movement observed on BOTH peers.
        let final_a_pos_on_b = b
            .snapshot()
            .unwrap()
            .players
            .iter()
            .find(|p| p.id == id_a)
            .unwrap()
            .position;
        let final_b_pos_on_a = a
            .snapshot()
            .unwrap()
            .players
            .iter()
            .find(|p| p.id == id_b)
            .unwrap()
            .position;

        let disp_a_on_b = ((final_a_pos_on_b[0] - initial_a_pos_on_b[0]).powi(2)
            + (final_a_pos_on_b[2] - initial_a_pos_on_b[2]).powi(2))
        .sqrt();
        let disp_b_on_a = ((final_b_pos_on_a[0] - initial_b_pos_on_a[0]).powi(2)
            + (final_b_pos_on_a[2] - initial_b_pos_on_a[2]).powi(2))
        .sqrt();

        assert!(
            disp_a_on_b > 1.0,
            "expected remote cube A to move on peer B, disp={disp_a_on_b}"
        );
        assert!(
            disp_b_on_a > 1.0,
            "expected remote cube B to move on peer A, disp={disp_b_on_a}"
        );
        assert!(
            a_order_events
                .iter()
                .any(|e| matches!(e, GameEvent::OrderApplied { id: 17, .. })),
            "expected confirmed OrderApplied(17) on peer A, got {a_order_events:?}"
        );
        assert!(
            a.progress().and_then(|p| p.confirmed).is_some(),
            "expected honest confirmed tick on peer A"
        );
    }

    /// GREEN proof for strict Lockstep:
    /// - Never advances tick 1 without actual remote input.
    /// - Multi-step `advance(3 * dt)` stops strictly at `T - 1` when tick `T` is delayed (all copies).
    /// - Network polling stays active during pause, pause duration & missing peer are recorded.
    /// - Both peers execute the delayed MoveOrder and a subsequent Cancel order on identical ticks.
    /// - Non-zero network start tick maps 1:1 to gameplay ticks and every tick hash matches bit-for-bit.
    #[test]
    fn green_strict_lockstep_waits_from_tick_1_multistep_and_delay_with_bit_exact_hashes() {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");

        let base_cfg = LightyearSessionConfig {
            signaling_url: sig_url,
            sync_mode: SyncMode::Lockstep,
            tick_rate_hz: 30,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 0,
            room_seed_override: Some(12345),
            p2p_start_delay_ticks: 10,
            handshake_timeout: Duration::from_secs(10),
            ..Default::default()
        };

        let mut cfg_a = base_cfg.clone();
        cfg_a.player_id_override = Some(1001);
        cfg_a.test_fault_injector = Some(TransportFaultConfig {
            rules: vec![TransportFaultRule::DelayTicks {
                from_tick: 4,
                to_tick: 4,
                delay_ms: 350,
            }],
        });

        let mut cfg_b = base_cfg;
        cfg_b.player_id_override = Some(1002);

        let mut a = LightyearAvianSession::new(cfg_a);
        let mut b = LightyearAvianSession::new(cfg_b);

        a.join("lockstep-delay").expect("join a");
        b.join("lockstep-delay").expect("join b");
        drive_pair_until_ready(&mut a, &mut b, Duration::from_secs(10));

        assert_eq!(a.local_player_id(), Some(1001));
        assert_eq!(b.local_player_id(), Some(1002));
        assert_eq!(a.diagnostics().roster, vec![1001, 1002]);
        assert_eq!(b.diagnostics().roster, vec![1001, 1002]);
        assert_eq!(a.diagnostics().p2p_start_tick, b.diagnostics().p2p_start_tick);
        let start_tick = a.diagnostics().p2p_start_tick.expect("start_tick");
        assert!(start_tick > 0, "expected non-zero Lightyear start_tick");

        // Immediately upon Ready, zero gameplay ticks have executed (no unconfirmed tick 1!).
        assert_eq!(a.progress().unwrap().calculated, 0);
        assert_eq!(a.progress().unwrap().confirmed, None);
        assert_eq!(b.progress().unwrap().calculated, 0);

        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);
        let mut events_a = Vec::new();
        let mut events_b = Vec::new();
        let mut order_b_submitted = false;
        let mut cancel_b_submitted = false;
        let mut saw_pause_at_tick_3 = false;

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let end_tick = 30u64;
        while std::time::Instant::now() < deadline
            && (a.progress().unwrap().calculated < end_tick
                || b.progress().unwrap().calculated < end_tick)
        {
            a.poll().expect("poll a");
            b.poll().expect("poll b");

            let calc_b = b.progress().unwrap().calculated;
            if calc_b == 2 && !order_b_submitted {
                // With input_delay=1, submitting at calculated=2 targets tick 4 (which is delayed on B->A!).
                order_b_submitted = true;
                b.submit(Command::MoveOrder {
                    id: 201,
                    target: [-5.0, 2.0],
                })
                .expect("submit move order on b");
            }
            if calc_b == 12 && !cancel_b_submitted {
                cancel_b_submitted = true;
                b.submit_tick_order(TickOrder::cancel_primary(202))
                    .expect("submit cancel order on b");
            }

            // Deliberately pass 3 fixed steps in a single advance() call at tick 3 to prove multi-step gating,
            // while avoiding extra pause-backlog accumulation near `end_tick`.
            if a.progress().unwrap().calculated == 3 {
                a.advance(fixed_dt * 3).expect("advance a");
            } else {
                step_session_towards_end(&mut a, fixed_dt, end_tick).expect("advance a");
            }
            step_session_towards_end(&mut b, fixed_dt, end_tick).expect("advance b");

            if a.is_lockstep_paused() && a.progress().unwrap().calculated == 3 {
                saw_pause_at_tick_3 = true;
                // While paused at tick 3 waiting for delayed tick 4, zero premature events for order 201!
                assert!(
                    !events_a
                        .iter()
                        .any(|e| matches!(e, GameEvent::OrderApplied { id: 201, .. })),
                    "premature OrderApplied(201) published during pause"
                );
            }

            events_a.extend(a.drain_events());
            events_b.extend(b.drain_events());
            std::thread::sleep(Duration::from_millis(12));
        }

        assert!(saw_pause_at_tick_3, "expected peer A to pause at T-1=3 waiting for delayed tick 4");
        assert_eq!(a.progress().unwrap().calculated, end_tick);
        assert_eq!(b.progress().unwrap().calculated, end_tick);
        assert_eq!(a.progress().unwrap().confirmed, Some(end_tick));
        assert_eq!(b.progress().unwrap().confirmed, Some(end_tick));

        // Verify pause record captured exact tick, missing peer, duration, and active polling.
        let pause_for_4 = a
            .lockstep_pauses()
            .into_iter()
            .find(|p| p.waiting_for_tick == 4)
            .expect("expected LockstepPauseRecord for tick 4");
        assert_eq!(pause_for_4.paused_at_tick, 3);
        assert_eq!(pause_for_4.missing_peers, vec![1002]);
        assert!(
            pause_for_4.duration_ms >= 250,
            "expected pause >= 250ms, got {}ms",
            pause_for_4.duration_ms
        );
        assert!(
            pause_for_4.polls_during_pause >= 5,
            "expected active network polling during pause, got {}",
            pause_for_4.polls_during_pause
        );

        // Verify both Move(201) and Cancel(202) fired ONCE on the exact same ticks on A and B.
        assert_eq!(events_a, events_b);
        assert_eq!(
            events_a
                .iter()
                .filter(|e| matches!(e, GameEvent::OrderApplied { id: 201, .. }))
                .count(),
            1
        );
        assert_eq!(
            events_a
                .iter()
                .filter(|e| matches!(e, GameEvent::OrderApplied { id: 202, .. }))
                .count(),
            1
        );

        // Verify ALL 30 ticks recorded contiguously with 1:1 non-zero network tick mapping & bit-exact hashes.
        let recs_a = a.lockstep_tick_records();
        let recs_b = b.lockstep_tick_records();
        assert_eq!(recs_a.len(), end_tick as usize);
        assert_eq!(recs_b.len(), end_tick as usize);
        for t in 1..=end_tick {
            let ra = &recs_a[(t - 1) as usize];
            let rb = &recs_b[(t - 1) as usize];
            assert_eq!(ra.gameplay_tick, t);
            assert_eq!(rb.gameplay_tick, t);
            assert_eq!(ra.network_tick, start_tick + t as u32);
            assert_eq!(rb.network_tick, start_tick + t as u32);
            assert_eq!(ra.state_hash, rb.state_hash, "hash mismatch at tick {t}");
            assert_eq!(ra.snapshot, rb.snapshot, "snapshot mismatch at tick {t}");
        }
    }

    /// GREEN proof for Remark #5 over real WebRTC:
    /// - Burst loss of 15 ticks (> packet_redundancy = 10) with a one-shot order inside.
    /// - Out-of-order delivery where a newer packet (>= 36) arrives BEFORE an older packet (tick 32).
    /// - Duplicate deliveries of tick 32.
    /// - Verifies NACK/repair recovery, zero premature events, exact once-execution, and 100% hash parity.
    #[test]
    fn green_strict_lockstep_recovers_burst_loss_reorder_and_duplicates_over_webrtc() {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");

        let base_cfg = LightyearSessionConfig {
            signaling_url: sig_url,
            sync_mode: SyncMode::Lockstep,
            tick_rate_hz: 30,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 0,
            room_seed_override: Some(54321),
            p2p_start_delay_ticks: 10,
            handshake_timeout: Duration::from_secs(10),
            ..Default::default()
        };

        let mut cfg_a = base_cfg.clone();
        cfg_a.player_id_override = Some(1001);
        cfg_a.test_fault_injector = Some(TransportFaultConfig {
            rules: vec![
                // Drop 15 consecutive ticks' InputBatches (> redundancy 10), containing MoveOrder(301) at tick 16.
                TransportFaultRule::DropBurstTicks {
                    from_tick: 12,
                    to_tick: 26,
                    max_drops: 60,
                },
                // Hold older packet with tick 32 until newer tick >= 34 delivers first.
                TransportFaultRule::ReorderHoldTick {
                    hold_tick: 32,
                    release_after_newer_tick: 34,
                },
                // Inject 3 duplicate copies of tick 32.
                TransportFaultRule::DuplicateTick {
                    tick: 32,
                    extra_copies: 3,
                },
            ],
        });

        let mut cfg_b = base_cfg;
        cfg_b.player_id_override = Some(1002);

        let mut a = LightyearAvianSession::new(cfg_a);
        let mut b = LightyearAvianSession::new(cfg_b);

        a.join("lockstep-loss-reorder").expect("join a");
        b.join("lockstep-loss-reorder").expect("join b");
        drive_pair_until_ready(&mut a, &mut b, Duration::from_secs(10));

        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);
        let end_tick = 42u64;
        let mut sent_301 = false;
        let mut sent_302 = false;
        let mut events_a = Vec::new();
        let mut events_b = Vec::new();

        let deadline = std::time::Instant::now() + Duration::from_secs(12);
        while std::time::Instant::now() < deadline
            && (a.progress().unwrap().calculated < end_tick
                || b.progress().unwrap().calculated < end_tick)
        {
            a.poll().expect("poll a");
            b.poll().expect("poll b");

            let calc_b = b.progress().unwrap().calculated;
            if calc_b >= 14 && !sent_301 {
                sent_301 = true;
                b.submit(Command::MoveOrder {
                    id: 301,
                    target: [4.0, -4.0],
                })
                .expect("submit 301");
            }
            if calc_b >= 30 && !sent_302 {
                sent_302 = true;
                b.submit(Command::MoveOrder {
                    id: 302,
                    target: [-4.0, 4.0],
                })
                .expect("submit 302");
            }

            step_session_towards_end(&mut a, fixed_dt, end_tick).expect("advance a");
            step_session_towards_end(&mut b, fixed_dt, end_tick).expect("advance b");

            events_a.extend(a.drain_events());
            events_b.extend(b.drain_events());
            std::thread::sleep(Duration::from_millis(12));
        }

        assert_eq!(a.progress().unwrap().calculated, end_tick);
        assert_eq!(b.progress().unwrap().calculated, end_tick);
        assert_eq!(a.progress().unwrap().confirmed, Some(end_tick));
        assert_eq!(b.progress().unwrap().confirmed, Some(end_tick));

        let stats_a = a.ledger_stats();
        let delivery_a = a.delivery_log();
        assert!(
            delivery_a.iter().any(|e| e.action == "dropped"),
            "expected burst drops recorded in delivery_log"
        );
        assert!(
            delivery_a.iter().any(|e| e.action == "duplicated"),
            "expected duplicate injections recorded in delivery_log"
        );
        assert!(
            stats_a.nacks_sent >= 1 && stats_a.repairs_received >= 1,
            "expected NACK/repair recovery on peer A, got {stats_a:?}"
        );
        assert!(
            stats_a.duplicate_inputs_ignored >= 1,
            "expected duplicate suppression on peer A, got {stats_a:?}"
        );
        assert_eq!(events_a, events_b);
        assert_eq!(
            events_a
                .iter()
                .filter(|e| matches!(e, GameEvent::OrderApplied { id: 301, .. }))
                .count(),
            1
        );
        assert_eq!(
            events_a
                .iter()
                .filter(|e| matches!(e, GameEvent::OrderApplied { id: 302, .. }))
                .count(),
            1
        );

        let recs_a = a.lockstep_tick_records();
        let recs_b = b.lockstep_tick_records();
        assert_eq!(recs_a.len(), end_tick as usize);
        assert_eq!(recs_b.len(), end_tick as usize);
        for t in 1..=end_tick {
            assert_eq!(
                recs_a[(t - 1) as usize].state_hash,
                recs_b[(t - 1) as usize].state_hash,
                "hash mismatch at tick {t}"
            );
        }
    }

    /// Proves 1:1 equivalence between admitted Lockstep ticks and REAL internal simulation
    /// & Avian physics steps (`ArenaSimStepCounters`, NOT external snapshot tick labels):
    /// - Zero unit steps and zero physics steps while waiting before tick 1.
    /// - Zero unit steps and zero physics steps while paused on delayed tick T=4,
    ///   even across repeated `poll()` and multi-step `advance(3 * dt)` calls.
    /// - Exact `sim_unit_steps == K` and `sim_physics_steps == K` on every admitted tick `1..=25`.
    #[test]
    fn green_strict_lockstep_executes_exactly_one_sim_and_physics_step_per_admitted_tick_and_zero_while_waiting()
    {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");

        let base_cfg = LightyearSessionConfig {
            signaling_url: sig_url,
            sync_mode: SyncMode::Lockstep,
            tick_rate_hz: 30,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 0,
            room_seed_override: Some(77777),
            p2p_start_delay_ticks: 10,
            handshake_timeout: Duration::from_secs(10),
            ..Default::default()
        };

        let mut cfg_a = base_cfg.clone();
        cfg_a.player_id_override = Some(1001);
        cfg_a.test_fault_injector = Some(TransportFaultConfig {
            rules: vec![TransportFaultRule::DelayTicks {
                from_tick: 4,
                to_tick: 4,
                delay_ms: 260,
            }],
        });

        let mut cfg_b = base_cfg;
        cfg_b.player_id_override = Some(1002);

        let mut a = LightyearAvianSession::new(cfg_a);
        let mut b = LightyearAvianSession::new(cfg_b);

        a.join("lockstep-1to1-steps").expect("join a");
        b.join("lockstep-1to1-steps").expect("join b");
        drive_pair_until_ready(&mut a, &mut b, Duration::from_secs(10));

        // Before any tick is admitted: ZERO real unit or physics steps!
        assert_eq!(a.sim_step_counters(), ArenaSimStepCounters::default());
        assert_eq!(b.sim_step_counters(), ArenaSimStepCounters::default());

        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);
        // Pump peer A alone before peer B sends tick 1 (holding a non-zero move input on A).
        a.submit(Command::Input(MoveInput {
            forward: 1,
            strafe: 0,
            turn: 0,
            world_relative: true,
            aim_yaw_q: None,
        }))
        .expect("submit input on a");
        let snap_a0 = a.snapshot().unwrap().clone();
        // Wait briefly without advancing B's input beyond lead-in; verify polling A executes 0 steps.
        for _ in 0..4 {
            a.poll().expect("poll a while idle");
        }
        assert_eq!(a.sim_step_counters().unit_steps, 0);
        assert_eq!(a.sim_step_counters().physics_steps, 0);
        assert_eq!(a.snapshot().unwrap(), &snap_a0);

        // Now step both peers through tick 25 while observing A's pause at tick 3 (waiting for delayed tick 4).
        let end_tick = 25u64;
        let mut observed_zero_step_pause = false;
        let mut pause_snapshot: Option<ArenaSnapshot> = None;
        let mut steps_during_pause_checks = 0u32;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);

        while std::time::Instant::now() < deadline
            && (a.progress().unwrap().calculated < end_tick
                || b.progress().unwrap().calculated < end_tick)
        {
            a.poll().expect("poll a");
            b.poll().expect("poll b");

            if a.is_lockstep_paused() && a.progress().unwrap().calculated == 3 {
                a.advance(fixed_dt * 3).expect("advance a");
            } else {
                step_session_towards_end(&mut a, fixed_dt, end_tick).expect("advance a");
            }
            step_session_towards_end(&mut b, fixed_dt, end_tick).expect("advance b");

            let calc_a = a.progress().unwrap().calculated;
            let cnt_a = a.sim_step_counters();
            assert_eq!(
                cnt_a.unit_steps, calc_a,
                "peer A real unit_steps must equal admitted ticks 1:1"
            );
            assert_eq!(
                cnt_a.physics_steps, calc_a,
                "peer A real physics_steps must equal admitted ticks 1:1"
            );

            let calc_b = b.progress().unwrap().calculated;
            let cnt_b = b.sim_step_counters();
            assert_eq!(
                cnt_b.unit_steps, calc_b,
                "peer B real unit_steps must equal admitted ticks 1:1"
            );
            assert_eq!(
                cnt_b.physics_steps, calc_b,
                "peer B real physics_steps must equal admitted ticks 1:1"
            );

            if a.is_lockstep_paused() && calc_a == 3 {
                observed_zero_step_pause = true;
                steps_during_pause_checks += 1;
                let cur_snap = a.snapshot().unwrap().clone();
                if let Some(prev) = &pause_snapshot {
                    assert_eq!(
                        prev, &cur_snap,
                        "world state must remain frozen bit-for-bit while paused at tick 3"
                    );
                } else {
                    pause_snapshot = Some(cur_snap);
                }
                assert_eq!(cnt_a.unit_steps, 3);
                assert_eq!(cnt_a.physics_steps, 3);
            }

            std::thread::sleep(Duration::from_millis(12));
        }

        assert!(
            observed_zero_step_pause && steps_during_pause_checks >= 3,
            "expected multiple zero-step checks while paused at tick 3 (checks={steps_during_pause_checks})"
        );
        assert_eq!(a.sim_step_counters().unit_steps, end_tick);
        assert_eq!(a.sim_step_counters().physics_steps, end_tick);
        assert_eq!(b.sim_step_counters().unit_steps, end_tick);
        assert_eq!(b.sim_step_counters().physics_steps, end_tick);

        let recs_a = a.drain_lockstep_tick_records();
        let recs_b = b.drain_lockstep_tick_records();
        assert_eq!(recs_a.len(), end_tick as usize);
        assert_eq!(recs_b.len(), end_tick as usize);
        for (idx, (ra, rb)) in recs_a.iter().zip(recs_b.iter()).enumerate() {
            let t = (idx as u64) + 1;
            assert_eq!(ra.gameplay_tick, t);
            assert_eq!(ra.sim_unit_steps, t);
            assert_eq!(ra.sim_physics_steps, t);
            assert_eq!(rb.sim_unit_steps, t);
            assert_eq!(rb.sim_physics_steps, t);
            assert_eq!(ra.state_hash, rb.state_hash);
        }
    }

    /// Proves bounded sliding windows in a live WebRTC Lockstep session:
    /// - Small `lockstep_history_window = 16`, `lockstep_tick_record_cap = 12`, `lockstep_pause_record_cap = 4`
    ///   survive an 80-tick run cleanly past multiple window boundaries with bit-exact hashes.
    /// - Streaming consumer (`drain_lockstep_tick_records`) observes 80/80 ticks with 0 drops;
    ///   non-draining peer stays capped at 12 records with exact `lockstep_tick_records_dropped == 68`.
    /// - Old duplicates behind the compacted boundary are safely ignored without re-applying.
    /// - An unrecoverable `InputRepairUnavailable` for a missing tick fails the session explicitly.
    #[test]
    fn green_strict_lockstep_bounded_windows_survive_long_run_and_fail_explicitly_on_unrecoverable_nack()
    {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");

        let base_cfg = LightyearSessionConfig {
            signaling_url: sig_url,
            sync_mode: SyncMode::Lockstep,
            tick_rate_hz: 30,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 0,
            room_seed_override: Some(88888),
            p2p_start_delay_ticks: 10,
            handshake_timeout: Duration::from_secs(10),
            lockstep_history_window: 16,
            lockstep_tick_record_cap: 12,
            lockstep_pause_record_cap: 4,
            ..Default::default()
        };

        let mut cfg_a = base_cfg.clone();
        cfg_a.player_id_override = Some(1001);
        let mut cfg_b = base_cfg;
        cfg_b.player_id_override = Some(1002);

        let mut a = LightyearAvianSession::new(cfg_a);
        let mut b = LightyearAvianSession::new(cfg_b);

        a.join("lockstep-bounded-win").expect("join a");
        b.join("lockstep-bounded-win").expect("join b");
        drive_pair_until_ready(&mut a, &mut b, Duration::from_secs(10));

        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);
        let end_tick = 80u64;
        let mut streamed_a: Vec<LockstepTickRecord> = Vec::new();
        let mut order_sent_early = false;
        let mut order_sent_post_boundary = false;
        let mut events_a = Vec::new();
        let mut events_b = Vec::new();

        let deadline = std::time::Instant::now() + Duration::from_secs(12);
        while std::time::Instant::now() < deadline
            && (a.progress().unwrap().calculated < end_tick
                || b.progress().unwrap().calculated < end_tick)
        {
            a.poll().expect("poll a");
            b.poll().expect("poll b");

            if !order_sent_early && b.progress().unwrap().calculated >= 2 {
                order_sent_early = true;
                b.submit(Command::MoveOrder {
                    id: 401,
                    target: [5.0, -5.0],
                })
                .expect("submit early order 401");
            }
            if !order_sent_post_boundary && b.progress().unwrap().calculated >= 40 {
                order_sent_post_boundary = true;
                b.submit(Command::MoveOrder {
                    id: 402,
                    target: [-5.0, 5.0],
                })
                .expect("submit post-boundary order 402");
            }

            step_session_towards_end(&mut a, fixed_dt, end_tick).expect("advance a");
            step_session_towards_end(&mut b, fixed_dt, end_tick).expect("advance b");

            // Peer A streams tick records continuously -> 0 drops, every tick preserved.
            streamed_a.extend(a.drain_lockstep_tick_records());
            // Peer B intentionally does NOT drain -> bounded live ring at cap=12, observable drops.

            assert!(a.lockstep_tick_records().len() <= 12);
            assert!(b.lockstep_tick_records().len() <= 12);
            assert!(a.lockstep_pauses().len() <= 5); // <= cap (4) + optional 1 active
            assert!(b.lockstep_pauses().len() <= 5);

            if let Some(ledger_a) = a.lockstep_ledger() {
                // At most window (16) + lead-in/in-flight (<= 4) ticks retained at any instant.
                assert!(
                    ledger_a.local_len() <= 20 && ledger_a.remote_len(1002) <= 20,
                    "ledger A grew past bounded window: local={} remote={}",
                    ledger_a.local_len(),
                    ledger_a.remote_len(1002)
                );
            }

            events_a.extend(a.drain_events());
            events_b.extend(b.drain_events());
            std::thread::sleep(Duration::from_millis(8));
        }

        assert_eq!(a.progress().unwrap().calculated, end_tick);
        assert_eq!(b.progress().unwrap().calculated, end_tick);
        assert_eq!(a.progress().unwrap().confirmed, Some(end_tick));
        assert_eq!(b.progress().unwrap().confirmed, Some(end_tick));

        // Streaming consumer captured ALL 80 ticks with 0 drops; non-draining peer evicted exactly 68.
        assert_eq!(streamed_a.len(), end_tick as usize);
        assert_eq!(a.lockstep_tick_records_dropped(), 0);
        assert_eq!(b.lockstep_tick_records().len(), 12);
        assert_eq!(b.lockstep_tick_records_dropped(), end_tick - 12);

        // Last 12 ticks of non-draining B match streamed A bit-for-bit after crossing multiple window boundaries.
        let tail_b = b.lockstep_tick_records();
        for (idx, rb) in tail_b.iter().enumerate() {
            let expected_tick = (end_tick - 12) + (idx as u64) + 1;
            let ra = &streamed_a[(expected_tick - 1) as usize];
            assert_eq!(rb.gameplay_tick, expected_tick);
            assert_eq!(ra.state_hash, rb.state_hash, "hash mismatch at tick {expected_tick}");
        }

        // Compaction ran across multiple boundaries and both orders fired once on identical ticks.
        let stats_a = a.ledger_stats();
        assert!(
            stats_a.local_ticks_compacted >= 60 && stats_a.remote_ticks_compacted >= 60,
            "expected sliding-window compaction, got {stats_a:?}"
        );
        assert_eq!(events_a, events_b);
        assert_eq!(events_a.len(), 2);

        // Inject a stale duplicate of already-compacted tick 5 (carrying order 401 again) directly into
        // peer A's wire inbox: must be ignored safely without re-application or memory growth.
        let mut stale_order_input = TickInput::empty();
        stale_order_input
            .orders
            .push(TickOrder::move_primary(401, [5.0, -5.0]));
        a.app
            .as_mut()
            .unwrap()
            .world_mut()
            .resource_mut::<LockstepWireInbox>()
            .incoming
            .push((
                1002,
                Sr2LockstepWireMsg::InputBatch {
                    from_player: 1002,
                    entries: vec![(5, stale_order_input)],
                },
            ));
        a.poll().expect("stale duplicate must not fail session");
        assert!(a.drain_events().is_empty(), "stale duplicate must never re-emit events");
        assert!(a.ledger_stats().stale_inputs_ignored >= 1);

        // Inject an explicit InputRepairUnavailable for missing future tick end_tick+5 -> session MUST fail
        // explicitly instead of hanging silently or substituting empty input!
        a.app
            .as_mut()
            .unwrap()
            .world_mut()
            .resource_mut::<LockstepWireInbox>()
            .incoming
            .push((
                1002,
                Sr2LockstepWireMsg::InputRepairUnavailable {
                    from_player: 1002,
                    unavailable_ticks: vec![end_tick + 5],
                    earliest_available_tick: end_tick + 10,
                },
            ));
        let err = a
            .poll()
            .expect_err("unrecoverable gap must transition Lockstep session to Failed");
        assert_eq!(a.state(), SessionState::Failed);
        assert!(
            format!("{err:?}").contains("unrecoverable input gap"),
            "unexpected error: {err:?}"
        );
        assert_eq!(a.ledger_stats().unrecoverable_repairs_reported, 1);
    }

    /// Proves that when `calculated >= confirmed + W` (`prediction_window_ticks = 4`),
    /// Rollback pauses simulation cleanly (`reason == "prediction_window_exceeded"`),
    /// keeps network polling/NACKs alive, preserves commands submitted during pause,
    /// and recovers bit-for-bit once delayed inputs arrive.
    #[test]
    fn rollback_prediction_window_exceeded_pauses_and_recovers_without_losing_commands() {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");

        let base_cfg = LightyearSessionConfig {
            signaling_url: sig_url,
            sync_mode: SyncMode::Rollback,
            tick_rate_hz: 30,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 4,
            room_seed_override: Some(77777),
            p2p_start_delay_ticks: 10,
            handshake_timeout: Duration::from_secs(10),
            ..Default::default()
        };

        let mut cfg_a = base_cfg.clone();
        cfg_a.player_id_override = Some(1001);
        // Hold B->A tick 10 for 450ms (> 4 ticks at 30 Hz = 133ms) so Peer A hits W=4 cap at tick 13!
        cfg_a.test_fault_injector = Some(TransportFaultConfig {
            rules: vec![TransportFaultRule::DelayTicks {
                from_tick: 10,
                to_tick: 10,
                delay_ms: 450,
            }],
        });

        let mut cfg_b = base_cfg;
        cfg_b.player_id_override = Some(1002);

        let mut a = LightyearAvianSession::new(cfg_a);
        let mut b = LightyearAvianSession::new(cfg_b);

        a.join("rollback-window-cap").expect("join a");
        b.join("rollback-window-cap").expect("join b");
        drive_pair_until_ready(&mut a, &mut b, Duration::from_secs(10));

        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);
        let end_tick = 32u64;
        let mut b_submitted_order = false;
        let mut a_submitted_during_pause = false;
        let mut saw_window_pause = false;
        let mut events_a = Vec::new();
        let mut events_b = Vec::new();
        let mut ticks_a = BTreeMap::<u64, LockstepTickRecord>::new();
        let mut ticks_b = BTreeMap::<u64, LockstepTickRecord>::new();

        let deadline = std::time::Instant::now() + Duration::from_secs(12);
        while std::time::Instant::now() < deadline
            && (a.progress().unwrap().confirmed != Some(end_tick)
                || b.progress().unwrap().confirmed != Some(end_tick))
        {
            a.poll().expect("poll a");
            b.poll().expect("poll b");

            if b.progress().unwrap().calculated >= 8 && !b_submitted_order {
                b_submitted_order = true;
                b.submit(Command::MoveOrder {
                    id: 601,
                    target: [5.0, -3.0],
                })
                .expect("submit 601 on b");
            }

            step_session_towards_end(&mut a, fixed_dt, end_tick).expect("advance a");
            step_session_towards_end(&mut b, fixed_dt, end_tick).expect("advance b");

            let diag_a = a.diagnostics();
            if diag_a.lockstep_paused && diag_a.prediction_window_pause_count > 0 {
                saw_window_pause = true;
                // Verify calculated NEVER exceeded confirmed + W (4)!
                let prog_a = a.progress().unwrap();
                let conf_a = prog_a.confirmed.unwrap_or(0);
                assert!(
                    prog_a.calculated <= conf_a + 4,
                    "calculated {} exceeded confirmed {} + W(4)",
                    prog_a.calculated,
                    conf_a
                );
                if !a_submitted_during_pause {
                    a_submitted_during_pause = true;
                    a.submit(Command::MoveOrder {
                        id: 501,
                        target: [-6.0, 2.0],
                    })
                    .expect("submit 501 during window pause");
                }
            }

            events_a.extend(a.drain_events());
            events_b.extend(b.drain_events());
            for rec in a.drain_lockstep_tick_records() {
                ticks_a.insert(rec.gameplay_tick, rec);
            }
            for rec in b.drain_lockstep_tick_records() {
                ticks_b.insert(rec.gameplay_tick, rec);
            }
            std::thread::sleep(Duration::from_millis(12));
        }

        assert!(saw_window_pause, "expected Peer A to pause on prediction_window_exceeded");
        assert!(a_submitted_during_pause, "expected command submission during pause");
        let diag_a = a.diagnostics();
        assert!(diag_a.prediction_window_pause_count >= 1);
        assert!(diag_a.rollback_count >= 1, "expected rollback after delayed order 601 arrived");
        assert!(
            a.lockstep_pauses()
                .iter()
                .any(|p| p.reason == "prediction_window_exceeded" && p.polls_during_pause >= 3),
            "expected prediction_window_exceeded pause with active polling: {:?}",
            a.lockstep_pauses()
        );

        assert_eq!(a.progress().unwrap().calculated, end_tick);
        assert_eq!(b.progress().unwrap().calculated, end_tick);
        assert_eq!(a.progress().unwrap().confirmed, Some(end_tick));
        assert_eq!(b.progress().unwrap().confirmed, Some(end_tick));
        assert_eq!(events_a, events_b);
        // Both B's delayed order 601 AND A's command 501 submitted during pause fired exact-once!
        assert_eq!(
            events_a
                .iter()
                .filter(|e| matches!(e, GameEvent::OrderApplied { id: 501, .. }))
                .count(),
            1
        );
        assert_eq!(
            events_a
                .iter()
                .filter(|e| matches!(e, GameEvent::OrderApplied { id: 601, .. }))
                .count(),
            1
        );

        for t in 1..=end_tick {
            let ra = ticks_a.get(&t).expect("tick a");
            let rb = ticks_b.get(&t).expect("tick b");
            assert_eq!(ra.state_hash, rb.state_hash, "state_hash mismatch at tick {t}");
            assert_eq!(
                ra.extended_state_hash, rb.extended_state_hash,
                "extended_state_hash mismatch at tick {t}"
            );
        }
    }

    /// Proves Rollback mode (`W = 4`) handles:
    /// - Burst loss of 15 ticks (> redundancy 10) with a one-shot order inside
    /// - Out-of-order reorder (newer before older) + 3x duplicates
    /// - Held movement predicted continuously while one-shot orders are NEVER repeated
    /// - Exact-once confirmed OrderApplied & Task 1.6.5 effects, zero premature confirmation over holes
    /// - 100% bit-exact state & extended hash parity across 1..=END.
    #[test]
    fn rollback_recovers_burst_loss_reorder_duplicates_and_held_only_prediction() {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");

        let base_cfg = LightyearSessionConfig {
            signaling_url: sig_url,
            sync_mode: SyncMode::Rollback,
            tick_rate_hz: 30,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 4,
            room_seed_override: Some(88888),
            enable_perf_metrics: true,
            p2p_start_delay_ticks: 10,
            handshake_timeout: Duration::from_secs(10),
            ..Default::default()
        };

        let mut cfg_a = base_cfg.clone();
        cfg_a.player_id_override = Some(1001);
        cfg_a.test_fault_injector = Some(TransportFaultConfig {
            rules: vec![
                TransportFaultRule::DropBurstTicks {
                    from_tick: 10,
                    to_tick: 24,
                    max_drops: 50,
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
        });

        let mut cfg_b = base_cfg;
        cfg_b.player_id_override = Some(1002);

        let mut a = LightyearAvianSession::new(cfg_a);
        let mut b = LightyearAvianSession::new(cfg_b);

        a.join("rollback-burst-loss").expect("join a");
        b.join("rollback-burst-loss").expect("join b");
        drive_pair_until_ready(&mut a, &mut b, Duration::from_secs(10));

        // B holds forward movement continuously while issuing one-shot orders inside the burst & reorder.
        b.submit(Command::Input(MoveInput {
            forward: 1,
            strafe: 0,
            turn: 1,
            world_relative: false,
            aim_yaw_q: None,
        }))
        .expect("submit held on b");

        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);
        let end_tick = 44u64;
        let mut sent_701 = false;
        let mut sent_702 = false;
        let mut sent_703 = false;
        let mut events_a = Vec::new();
        let mut events_b = Vec::new();
        let mut effects_a = Vec::new();
        let mut effects_b = Vec::new();
        let mut ticks_a = BTreeMap::<u64, LockstepTickRecord>::new();
        let mut ticks_b = BTreeMap::<u64, LockstepTickRecord>::new();
        let mut saw_provisional_held_without_oneshot = false;

        let deadline = std::time::Instant::now() + Duration::from_secs(14);
        while std::time::Instant::now() < deadline
            && (a.progress().unwrap().confirmed != Some(end_tick)
                || b.progress().unwrap().confirmed != Some(end_tick))
        {
            a.poll().expect("poll a");
            b.poll().expect("poll b");

            let calc_b = b.progress().unwrap().calculated;
            if calc_b >= 12 && !sent_701 {
                sent_701 = true;
                b.submit(Command::MoveOrder {
                    id: 701,
                    target: [6.0, 4.0],
                })
                .expect("submit 701");
            }
            if calc_b >= 28 && !sent_702 {
                sent_702 = true;
                b.submit(Command::MoveOrder {
                    id: 702,
                    target: [-5.0, -5.0],
                })
                .expect("submit 702");
            }
            if calc_b >= 36 && !sent_703 {
                sent_703 = true;
                b.submit_tick_order(TickOrder::cancel_primary(703))
                    .expect("submit 703 cancel");
            }

            step_session_towards_end(&mut a, fixed_dt, end_tick).expect("advance a");
            step_session_towards_end(&mut b, fixed_dt, end_tick).expect("advance b");

            events_a.extend(a.drain_events());
            events_b.extend(b.drain_events());
            effects_a.extend(a.drain_confirmed_effects());
            effects_b.extend(b.drain_confirmed_effects());
            for rec in a.drain_lockstep_tick_records() {
                if rec.is_provisional
                    && let Some(inp_b) = rec.inputs_by_player.get(&1002)
                    && inp_b.held.forward == 1
                    && inp_b.orders.is_empty()
                {
                    saw_provisional_held_without_oneshot = true;
                }
                ticks_a.insert(rec.gameplay_tick, rec);
            }
            for rec in b.drain_lockstep_tick_records() {
                ticks_b.insert(rec.gameplay_tick, rec);
            }
            std::thread::sleep(Duration::from_millis(12));
        }

        assert!(
            saw_provisional_held_without_oneshot,
            "expected predicted remote tick to preserve held movement while never repeating one-shot orders"
        );
        let telemetry = a.perf_metrics();
        assert!(telemetry.rollback_samples.iter().any(|r|
            r.restore_us > 0 && r.replay_frame_us >= r.restore_us
        ), "missing Prepare timing on a real rollback");
        let stats_a = a.ledger_stats();
        assert!(stats_a.nacks_sent > 0 && stats_a.repairs_received > 0, "stats_a={stats_a:?}");
        assert!(stats_a.holes_repaired > 0, "stats_a={stats_a:?}");
        assert!(stats_a.out_of_order_inputs_accepted > 0, "stats_a={stats_a:?}");
        assert!(stats_a.duplicate_inputs_ignored > 0, "stats_a={stats_a:?}");
        assert_eq!(a.progress().unwrap().confirmed, Some(end_tick));
        assert_eq!(b.progress().unwrap().confirmed, Some(end_tick));
        assert_eq!(events_a, events_b);
        assert_eq!(effects_a, effects_b);
        for id in [701u64, 702, 703] {
            assert_eq!(
                events_a
                    .iter()
                    .filter(|e| matches!(e, GameEvent::OrderApplied { id: oid, .. } if *oid == id))
                    .count(),
                1,
                "order {id} must apply exactly once"
            );
        }
        for t in 1..=end_tick {
            let ra = ticks_a.get(&t).expect("tick a");
            let rb = ticks_b.get(&t).expect("tick b");
            assert_eq!(ra.state_hash, rb.state_hash, "state_hash mismatch at tick {t}");
            assert_eq!(
                ra.extended_state_hash, rb.extended_state_hash,
                "extended_state_hash mismatch at tick {t}"
            );
        }
    }

    /// Mandatory negative control unit proof: corrupting a known body's LinearVelocity.x
    /// immediately after stock Lightyear restores `T-1` produces a clean, deterministic
    /// hash divergence starting at EXACTLY tick `T` (never crash or timeout).
    #[test]
    fn rollback_negative_control_velocity_corruption_diverges_at_expected_tick() {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");

        let target_t = 12u64;
        let base_cfg = LightyearSessionConfig {
            signaling_url: sig_url,
            sync_mode: SyncMode::Rollback,
            tick_rate_hz: 30,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 4,
            room_seed_override: Some(99999),
            p2p_start_delay_ticks: 10,
            handshake_timeout: Duration::from_secs(10),
            ..Default::default()
        };

        let mut cfg_a = base_cfg.clone();
        cfg_a.player_id_override = Some(1001);
        cfg_a.test_fault_injector = Some(TransportFaultConfig {
            rules: vec![
                TransportFaultRule::HoldUntilLocalCalculated {
                    from_tick: target_t,
                    to_tick: target_t,
                    release_when_local_calc_ge: target_t + 2,
                },
                TransportFaultRule::CorruptVelocityAfterRestore {
                    target_player: 1002,
                    at_restore_tick: target_t - 1,
                    delta_vx_mm_per_sec: 3_500,
                },
            ],
        });

        let mut cfg_b = base_cfg;
        cfg_b.player_id_override = Some(1002);

        let mut a = LightyearAvianSession::new(cfg_a);
        let mut b = LightyearAvianSession::new(cfg_b);

        a.join("rollback-neg-ctrl").expect("join a");
        b.join("rollback-neg-ctrl").expect("join b");
        drive_pair_until_ready(&mut a, &mut b, Duration::from_secs(10));

        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);
        let end_tick = 22u64;
        let mut sent_b = false;
        let mut ticks_a = BTreeMap::<u64, LockstepTickRecord>::new();
        let mut ticks_b = BTreeMap::<u64, LockstepTickRecord>::new();

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline
            && (a.progress().unwrap().confirmed != Some(end_tick)
                || b.progress().unwrap().confirmed != Some(end_tick))
        {
            a.poll().expect("poll a");
            b.poll().expect("poll b");

            if b.progress().unwrap().calculated >= target_t - 2 && !sent_b {
                sent_b = true;
                b.submit(Command::MoveOrder {
                    id: 801,
                    target: [5.0, 5.0],
                })
                .expect("submit 801");
            }

            step_session_towards_end(&mut a, fixed_dt, end_tick).expect("advance a");
            step_session_towards_end(&mut b, fixed_dt, end_tick).expect("advance b");

            for rec in a.drain_lockstep_tick_records() {
                ticks_a.insert(rec.gameplay_tick, rec);
            }
            for rec in b.drain_lockstep_tick_records() {
                ticks_b.insert(rec.gameplay_tick, rec);
            }
            std::thread::sleep(Duration::from_millis(12));
        }

        assert_eq!(a.state(), SessionState::Ready);
        assert_eq!(b.state(), SessionState::Ready);
        assert!(a.diagnostics().rollback_count >= 1);

        let first_diff_tick = (1..=end_tick).find(|t| {
            ticks_a.get(t).map(|r| &r.extended_state_hash)
                != ticks_b.get(t).map(|r| &r.extended_state_hash)
        });
        assert_eq!(
            first_diff_tick,
            Some(target_t),
            "velocity corruption after restore at T-1 must produce first divergence at EXACT tick T={target_t}"
        );
    }

    /// Remark 1 fail-closed proof #1: if stock Lightyear skips replay on a detected mismatch
    /// (e.g. `RollbackMode::Disabled` or floor blocking restore), `LightyearAvianSession` MUST
    /// transition to `SessionState::Failed` BEFORE advancing `confirmed` or publishing ANY
    /// irreversible `GameEvent::OrderApplied` / `GameEffectRecord` for ticks `>= T`.
    #[test]
    fn rollback_fail_closed_on_skipped_replay_blocks_confirmation_and_effects() {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");

        let target_t = 10u64;
        let base_cfg = LightyearSessionConfig {
            signaling_url: sig_url,
            sync_mode: SyncMode::Rollback,
            tick_rate_hz: 30,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 4,
            room_seed_override: Some(31337),
            p2p_start_delay_ticks: 10,
            handshake_timeout: Duration::from_secs(10),
            ..Default::default()
        };

        let mut cfg_a = base_cfg.clone();
        cfg_a.player_id_override = Some(1001);
        cfg_a.test_fault_injector = Some(TransportFaultConfig {
            rules: vec![TransportFaultRule::HoldUntilLocalCalculated {
                from_tick: target_t,
                to_tick: target_t,
                release_when_local_calc_ge: target_t + 2,
            }],
        });

        let mut cfg_b = base_cfg;
        cfg_b.player_id_override = Some(1002);

        let mut a = LightyearAvianSession::new(cfg_a);
        let mut b = LightyearAvianSession::new(cfg_b);

        a.join("rollback-skip-failclosed").expect("join a");
        b.join("rollback-skip-failclosed").expect("join b");
        drive_pair_until_ready(&mut a, &mut b, Duration::from_secs(10));

        // Sabotage stock Lightyear rollback policy on Peer A ONLY so `run_rollback` skips replay!
        a.app
            .as_mut()
            .unwrap()
            .world_mut()
            .resource_mut::<PredictionManager>()
            .rollback_policy
            .input = RollbackMode::Disabled;

        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);
        let mut sent_b = false;
        let mut failed_err: Option<SessionError> = None;
        let mut events_a = Vec::new();
        let mut effects_a = Vec::new();

        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        while std::time::Instant::now() < deadline && failed_err.is_none() {
            if let Err(err) = a.poll() {
                failed_err = Some(err);
                break;
            }
            b.poll().expect("poll b");

            if b.progress().unwrap().calculated >= target_t - 2 && !sent_b {
                sent_b = true;
                b.submit(Command::MoveOrder {
                    id: 901,
                    target: [6.0, -4.0],
                })
                .expect("submit 901");
            }

            if let Err(err) = a.advance(fixed_dt) {
                failed_err = Some(err);
                break;
            }
            b.advance(fixed_dt).expect("advance b");

            events_a.extend(a.drain_events());
            effects_a.extend(a.drain_confirmed_effects());
            std::thread::sleep(Duration::from_millis(12));
        }

        // Drain any remaining events/effects after failure — MUST NOT contain tick >= target_t!
        events_a.extend(a.drain_events());
        effects_a.extend(a.drain_confirmed_effects());

        let err = failed_err.expect("skipped rollback replay MUST fail closed");
        assert!(
            matches!(err, SessionError::Connection(_)),
            "expected SessionError::Connection, got {err:?}"
        );
        assert_eq!(a.state(), SessionState::Failed);
        assert_eq!(a.progress(), None);
        assert!(
            a.last_error()
                .unwrap_or("")
                .contains("completed rollback trace"),
            "unexpected diagnostic error: {:?}",
            a.last_error()
        );
        assert!(
            !events_a
                .iter()
                .any(|e| matches!(e, GameEvent::OrderApplied { id: 901, .. })),
            "OrderApplied(901) MUST NOT be published when rollback replay failed: {events_a:?}"
        );
        assert!(
            !effects_a.iter().any(|e| e.tick >= target_t),
            "no confirmed effect for tick >= {target_t} may be published when replay failed: {effects_a:?}"
        );
    }

    /// Remark 1 fail-closed proof #2: empty forward step and truncated/counter-mismatched replay
    /// are rejected fail-closed without advancing `calculated`/`confirmed` or publishing effects.
    #[test]
    fn rollback_fail_closed_on_empty_forward_step_and_truncated_replay() {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");

        let base_cfg = LightyearSessionConfig {
            signaling_url: sig_url,
            sync_mode: SyncMode::Rollback,
            tick_rate_hz: 30,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 4,
            room_seed_override: Some(41414),
            p2p_start_delay_ticks: 10,
            handshake_timeout: Duration::from_secs(10),
            ..Default::default()
        };

        let mut cfg_a = base_cfg.clone();
        cfg_a.player_id_override = Some(1001);
        let mut cfg_b = base_cfg;
        cfg_b.player_id_override = Some(1002);

        let mut a = LightyearAvianSession::new(cfg_a);
        let mut b = LightyearAvianSession::new(cfg_b);

        a.join("rollback-empty-fwd").expect("join a");
        b.join("rollback-empty-fwd").expect("join b");
        drive_pair_until_ready(&mut a, &mut b, Duration::from_secs(10));

        // Advance cleanly to tick 3 first.
        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);
        for _ in 0..3 {
            a.poll().unwrap();
            b.poll().unwrap();
            a.advance(fixed_dt).unwrap();
            b.advance(fixed_dt).unwrap();
            std::thread::sleep(Duration::from_millis(12));
        }
        let calc_before = a.progress().unwrap().calculated;
        assert_eq!(calc_before, 3);

        // Unit-test truncated replay & synthetic counter mismatch in `validate_rollback_replay`:
        let dummy_snap = a.snapshot().unwrap().clone();
        let make_step = |tick: u64, is_replay: bool, u: u64, p: u64| -> CapturedStep {
            let mut inputs = BTreeMap::new();
            inputs.insert(1001, TickInput::empty());
            inputs.insert(1002, TickInput::empty());
            CapturedStep {
                gameplay_tick: tick,
                network_tick: tick as u32,
                is_replay,
                is_provisional: false,
                substep_count: 6,
                sim_unit_steps: u,
                sim_physics_steps: p,
                state_hash: "h".to_string(),
                extended_state_hash: "e".to_string(),
                unit_contact_ticks: 0,
                applied_orders: Vec::new(),
                effects: Vec::new(),
                inputs_by_player: inputs,
                snapshot: dummy_snap.clone(),
                checkpoint: None,
                snapshot_save_us: 0,
            }
        };
        let mut journal = SessionInputJournal::default();
        journal.reset_for_session(1, Tick(20), 0, vec![1001, 1002]);
        for t in 10..=12u64 {
            journal.actual_inputs.get_mut(&1001).unwrap().insert(t, TickInput::empty());
            journal.actual_inputs.get_mut(&1002).unwrap().insert(t, TickInput::empty());
            journal.applied_inputs.get_mut(&1001).unwrap().insert(t, TickInput::empty());
            journal.applied_inputs.get_mut(&1002).unwrap().insert(t, TickInput::empty());
        }
        let trace = CompletedRollbackTrace {
            restore_tick: 9,
            replay_from_tick: 10,
            replay_to_tick: 12,
            restore_us: 10,
            duration_us: 100,
        };
        let pre = ArenaSimStepCounters {
            unit_steps: 20,
            physics_steps: 20,
        };
        // Truncated replay (only 2 of 3 ticks): MUST fail!
        let trunc_steps = vec![make_step(10, true, 21, 21), make_step(11, true, 22, 22)];
        let trunc_res = LightyearAvianSession::validate_rollback_replay(
            10,
            12,
            &[1001, 1002],
            pre,
            ArenaSimStepCounters {
                unit_steps: 22,
                physics_steps: 22,
            },
            &trunc_steps,
            &[CompletedRollbackTrace {
                restore_tick: 9,
                replay_from_tick: 10,
                replay_to_tick: 12,
                restore_us: 10,
                duration_us: 100,
            }],
            &journal,
        );
        assert!(trunc_res.is_err(), "truncated replay must be rejected");

        // Fake `is_replay: true` without real physics step increment: MUST fail!
        let full_steps = vec![
            make_step(10, true, 21, 21),
            make_step(11, true, 22, 22),
            make_step(12, true, 23, 23),
        ];
        let fake_counter_res = LightyearAvianSession::validate_rollback_replay(
            10,
            12,
            &[1001, 1002],
            pre,
            pre, // physics/unit counters did NOT advance!
            &full_steps,
            &[trace],
            &journal,
        );
        assert!(
            fake_counter_res.is_err(),
            "missing real sim/physics step increment must be rejected even with is_replay=true"
        );

        // Now sabotage SessionInputJournal on live Peer A so `capture_post_step_observation` captures 0 steps:
        a.app
            .as_mut()
            .unwrap()
            .world_mut()
            .resource_mut::<SessionInputJournal>()
            .enabled = false;
        let err = a
            .advance(fixed_dt)
            .expect_err("empty forward step MUST fail closed");
        assert!(matches!(err, SessionError::Connection(_)));
        assert_eq!(a.state(), SessionState::Failed);
        assert_eq!(
            a.lockstep_executed_tick, calc_before,
            "lockstep_executed_tick must NOT advance when forward step fails"
        );
        assert_eq!(a.progress(), None);
        assert!(a.drain_events().is_empty());
    }

    /// Remark 1 compatibility proof: legitimate repeated rollbacks with remaining holes
    /// (tick 12 held until calc>=14 AND tick 14 separately held until calc>=16) MUST succeed:
    /// first rollback replays 12..=14 while 14 is still provisional (`confirmed` stops at 13),
    /// second rollback replays 14..=16 once 14 arrives (`confirmed` advances to 16), 100% bit-exact!
    #[test]
    fn rollback_legitimate_repeated_rollbacks_with_remaining_holes_succeed() {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");

        let base_cfg = LightyearSessionConfig {
            signaling_url: sig_url,
            sync_mode: SyncMode::Rollback,
            tick_rate_hz: 30,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 6,
            room_seed_override: Some(52525),
            p2p_start_delay_ticks: 10,
            handshake_timeout: Duration::from_secs(10),
            ..Default::default()
        };

        let mut cfg_a = base_cfg.clone();
        cfg_a.player_id_override = Some(1001);
        cfg_a.test_fault_injector = Some(TransportFaultConfig {
            rules: vec![
                // First hold: tick 12 held until local_calc >= 14.
                TransportFaultRule::HoldUntilLocalCalculated {
                    from_tick: 12,
                    to_tick: 12,
                    release_when_local_calc_ge: 14,
                },
                // Second overlapping hold: tick 15 held until local_calc >= 17.
                // When tick 12 releases at calc=14, tick 15 is STILL a hole!
                TransportFaultRule::HoldUntilLocalCalculated {
                    from_tick: 15,
                    to_tick: 15,
                    release_when_local_calc_ge: 17,
                },
            ],
        });

        let mut cfg_b = base_cfg;
        cfg_b.player_id_override = Some(1002);

        let mut a = LightyearAvianSession::new(cfg_a);
        let mut b = LightyearAvianSession::new(cfg_b);

        a.join("rollback-repeated-holes").expect("join a");
        b.join("rollback-repeated-holes").expect("join b");
        drive_pair_until_ready(&mut a, &mut b, Duration::from_secs(10));

        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);
        let end_tick = 26u64;
        let mut sent_911 = false;
        let mut sent_912 = false;
        let mut events_a = Vec::new();
        let mut events_b = Vec::new();
        let mut ticks_a = BTreeMap::<u64, LockstepTickRecord>::new();
        let mut ticks_b = BTreeMap::<u64, LockstepTickRecord>::new();

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline
            && (a.progress().unwrap().confirmed != Some(end_tick)
                || b.progress().unwrap().confirmed != Some(end_tick))
        {
            a.poll().expect("poll a");
            b.poll().expect("poll b");

            let calc_b = b.progress().unwrap().calculated;
            if calc_b >= 10 && !sent_911 {
                sent_911 = true;
                b.submit(Command::MoveOrder {
                    id: 911,
                    target: [5.0, 2.0],
                })
                .expect("submit 911");
            }
            if calc_b >= 13 && !sent_912 {
                sent_912 = true;
                b.submit(Command::MoveOrder {
                    id: 912,
                    target: [-4.0, -3.0],
                })
                .expect("submit 912");
            }

            step_session_towards_end(&mut a, fixed_dt, end_tick).expect("advance a");
            step_session_towards_end(&mut b, fixed_dt, end_tick).expect("advance b");

            events_a.extend(a.drain_events());
            events_b.extend(b.drain_events());
            for rec in a.drain_lockstep_tick_records() {
                ticks_a.insert(rec.gameplay_tick, rec);
            }
            for rec in b.drain_lockstep_tick_records() {
                ticks_b.insert(rec.gameplay_tick, rec);
            }
            std::thread::sleep(Duration::from_millis(12));
        }

        assert_eq!(a.state(), SessionState::Ready);
        assert_eq!(b.state(), SessionState::Ready);
        assert!(
            a.diagnostics().rollback_count >= 2,
            "expected >= 2 legitimate rollbacks across staggered holes, got {}",
            a.diagnostics().rollback_count
        );
        assert_eq!(a.progress().unwrap().confirmed, Some(end_tick));
        assert_eq!(b.progress().unwrap().confirmed, Some(end_tick));
        assert_eq!(events_a, events_b);
        for t in 1..=end_tick {
            let ra = ticks_a.get(&t).expect("tick a");
            let rb = ticks_b.get(&t).expect("tick b");
            assert_eq!(ra.state_hash, rb.state_hash, "state_hash mismatch at tick {t}");
            assert_eq!(
                ra.extended_state_hash, rb.extended_state_hash,
                "extended_state_hash mismatch at tick {t}"
            );
        }
    }

    /// Mandatory Phase 1.6 acceptance proof (manifest §1.6 line 438):
    /// In Avian 3D + stock Lightyear `RollbackPlugin`, roll back a tick `T` where one gameplay
    /// entity (`id=2002`) is spawned and another gameplay entity (`id=2001`) is despawned on the
    /// SAME tick — proving BOTH directions:
    /// 1. Missed trigger: speculative tick T did NOT spawn 2002 / despawn 2001; late input triggers
    ///    rollback -> replay spawns 2002 and despawns 2001, matching golden journal bit-for-bit.
    /// 2. Cancelled speculative trigger: speculative tick T DID spawn 2002 / despawn 2001; late input
    ///    cancels it -> stock Lightyear `RemoveDisable` restores 2001 and `Prepare` despawns 2002,
    ///    matching golden journal bit-for-bit with zero missing or duplicate gameplay IDs.
    #[test]
    fn avian_rollback_simultaneous_spawn_and_despawn_matches_golden_journal() {
        use lightyear_prediction::despawn::PredictionDespawnCommandsExt;

        #[derive(Resource, Default)]
        struct SpawnDespawnTrigger {
            trigger_tick: u64,
            should_swap_on_trigger: bool,
        }

        fn deterministic_spawn_despawn_system(
            mut commands: Commands,
            gate: Res<LockstepTickGate>,
            step_tick: Res<ArenaStepTick>,
            trigger: Res<SpawnDespawnTrigger>,
            units: Query<(Entity, &PlayerUnit)>,
        ) {
            if !gate.should_step() || step_tick.0 != trigger.trigger_tick || !trigger.should_swap_on_trigger {
                return;
            }
            // Despawn gameplay entity 2001 via stock Lightyear `prediction_despawn` (restorable on rollback!)
            for (entity, unit) in &units {
                if unit.id == 2001 {
                    commands.entity(entity).prediction_despawn();
                }
            }
            // Simultaneously spawn gameplay entity 2002 with stock `DeterministicPredicted` (despawned on rollback!)
            if !units.iter().any(|(_, u)| u.id == 2002) {
                let pose = SpawnPose {
                    id: 2002,
                    slot: 3,
                    color_index: 3,
                    position: [2.5, 0.6, -1.5],
                    yaw: 0.0,
                };
                commands.spawn((
                    player_unit_bundle(&pose),
                    DeterministicPredicted {
                        skip_despawn: false,
                        enable_rollback_after: 0,
                    },
                ));
            }
        }

        fn build_world(should_swap: bool) -> (App, Tick) {
            let hz = 30u32;
            let dt = Duration::from_secs_f64(1.0 / f64::from(hz));
            let mut app = App::new();
            app.add_plugins((
                TaskPoolPlugin::default(),
                TimePlugin,
                TransformPlugin,
                StatesPlugin,
            ));
            app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
            app.insert_resource(Time::<Fixed>::from_duration(dt));
            app.add_plugins((
                SyncClientPlugin,
                CorePlugins { tick_duration: dt },
                TransportPlugin,
                MessagePlugin,
                ConnectionPlugin,
                P2PProtocolPlugin,
                LightyearRepliconBackend,
                PredictionMarkerPlugin,
                P2PSessionPlugin,
                LightyearRepliconClientBackend,
                PredictionPlugin,
                DeterministicReplicationPlugin,
            ));
            app.add_plugins(LightyearAvianPlugin {
                replication_mode: AvianReplicationMode::Position {
                    sync_to_transform: false,
                },
                register_physics_components: false,
                rollback_resources: true,
                ..Default::default()
            });
            app.insert_resource(ArenaAvianConfig::new(hz, 9916));
            app.add_plugins(ArenaAvianPlugin::for_lightyear());
            app.add_plugins(Sr2RollbackBridgePlugin);
            app.insert_resource(SpawnDespawnTrigger {
                trigger_tick: 6,
                should_swap_on_trigger: should_swap,
            });
            app.add_systems(
                FixedUpdate,
                deterministic_spawn_despawn_system
                    .after(ArenaAvianSystems::ApplyInputs)
                    .before(ArenaAvianSystems::StepUnits),
            );
            app.insert_resource(LockstepTickGate {
                enabled: true,
                allow_sim_step: false,
            });
            set_physics_paused(app.world_mut(), true);
            app.component::<Position>().replicate_filtered::<With<RigidBody>>().predict();
            app.component::<Rotation>().replicate_filtered::<With<RigidBody>>().predict();
            app.component::<LinearVelocity>().replicate_filtered::<With<RigidBody>>().predict();
            app.component::<AngularVelocity>().replicate_filtered::<With<RigidBody>>().predict();
            app.component::<UnitControlState>().replicate().predict();
            app.resource::<ArenaCollisionStats>().local_rollback();

            let mut pm = PredictionManager::default();
            pm.rollback_policy.state = RollbackMode::Disabled;
            pm.rollback_policy.input = RollbackMode::Check;
            pm.rollback_policy.max_rollback_ticks = 32;
            app.insert_resource(pm);
            app.insert_resource(InputTimelineConfig::default());
            app.finish();
            app.cleanup();

            // Activate P2P topology + synced local timeline so stock Lightyear `PredictionPlugin`
            // and `RollbackSystems` (`Check -> RemoveDisable -> Prepare -> Rollback -> EndRollback`) execute.
            let peer_link = app
                .world_mut()
                .spawn((
                    Client,
                    Transport::default(),
                    Link::default(),
                    Linked,
                    P2P::Joined,
                    LocalId(LightyearPeerId::Netcode(1001)),
                    RemoteId(LightyearPeerId::Netcode(2001)),
                    Connected,
                ))
                .id();
            app.world_mut()
                .resource_mut::<lightyear_connection::network_topology::NetworkingMetadata>()
                .mode = lightyear_connection::network_topology::NetworkTopology::P2P(
                [peer_link].into_iter().collect(),
            );
            app.world_mut()
                .resource_mut::<lightyear_sync::prelude::LocalTimelineSync>()
                .set_synced(true);

            let initial_poses = [
                SpawnPose { id: 1001, slot: 0, color_index: 0, position: [-2.0, 0.6, 0.0], yaw: 0.0 },
                SpawnPose { id: 2001, slot: 1, color_index: 1, position: [1.0, 0.6, 0.5], yaw: 0.0 },
            ];
            {
                let mut cmds = app.world_mut().commands();
                spawn_arena_static_geometry(&mut cmds, ARENA_HALF_EXTENT);
                for p in &initial_poses {
                    cmds.spawn((
                        player_unit_bundle(p),
                        DeterministicPredicted {
                            skip_despawn: true,
                            enable_rollback_after: 0,
                        },
                        Sr2ActionState::default(),
                    ));
                }
            }
            app.world_mut().flush();

            // Prime tick 0 history snapshot
            app.insert_resource(TimeUpdateStrategy::ManualDuration(dt));
            app.update();
            let origin = app.world().resource::<LocalTimeline>().tick();
            app.insert_resource(SessionOriginTick {
                raw_origin: origin,
                base_gameplay_tick: 0,
            });
            app.world_mut()
                .resource_mut::<PredictionManager>()
                .input_rollback_floor = Some(origin);
            app.world_mut()
                .resource_mut::<SessionInputJournal>()
                .reset_for_session(1, origin, 0, vec![1001, 2001, 2002]);
            let mv = TickInput {
                held: MoveInput {
                    forward: 1,
                    strafe: 0,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
                orders: Vec::new(),
            };
            {
                let mut j = app.world_mut().resource_mut::<SessionInputJournal>();
                for t in 1..=12u64 {
                    j.actual_inputs.get_mut(&1001).unwrap().insert(t, mv.clone());
                    j.actual_inputs.get_mut(&2001).unwrap().insert(t, mv.clone());
                    j.actual_inputs.get_mut(&2002).unwrap().insert(t, mv.clone());
                }
            }
            (app, origin)
        }

        let dt = Duration::from_secs_f64(1.0 / 30.0);
        let step_one = |app: &mut App| {
            {
                let w = app.world_mut();
                w.resource_mut::<LockstepTickGate>().allow_sim_step = true;
                set_physics_paused(w, false);
            }
            app.insert_resource(TimeUpdateStrategy::ManualDuration(dt));
            app.update();
            {
                let w = app.world_mut();
                w.resource_mut::<LockstepTickGate>().allow_sim_step = false;
                set_physics_paused(w, true);
            }
        };
        let active_ids = |app: &mut App| -> Vec<PlayerId> {
            let mut ids: Vec<PlayerId> = app
                .world_mut()
                .query::<&PlayerUnit>()
                .iter(app.world())
                .map(|u| u.id)
                .collect();
            ids.sort_unstable();
            ids
        };

        // Case 1: Golden swaps at T=6 ([1001, 2002]). Speculative misses swap until T=8, rolls back to T=6!
        let (mut golden_swap, _) = build_world(true);
        let (mut spec_miss, origin_miss) = build_world(false);
        for _ in 1..=8 {
            step_one(&mut golden_swap);
            step_one(&mut spec_miss);
        }
        assert_eq!(active_ids(&mut golden_swap), vec![1001, 2002]);
        assert_eq!(active_ids(&mut spec_miss), vec![1001, 2001]);

        spec_miss.world_mut().resource_mut::<SpawnDespawnTrigger>().should_swap_on_trigger = true;
        {
            let pm = spec_miss.world().resource::<PredictionManager>();
            pm.earliest_mismatch_input.tick.set_if_lower(Tick(origin_miss.0 + 6));
            pm.earliest_mismatch_input.has_mismatches.store(true, Ordering::Release);
        }
        spec_miss.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
        spec_miss.update();
        assert_eq!(active_ids(&mut spec_miss), vec![1001, 2002], "missed swap must produce exact [1001, 2002]");
        for _ in 9..=10 {
            step_one(&mut golden_swap);
            step_one(&mut spec_miss);
        }
        assert_eq!(
            canonical_snapshot_hash_hex(&project_arena_snapshot(spec_miss.world_mut(), 10)),
            canonical_snapshot_hash_hex(&project_arena_snapshot(golden_swap.world_mut(), 10)),
            "case 1 state_hash must match golden after spawn+despawn rollback"
        );
        assert_eq!(
            canonical_extended_snapshot_hash_hex(&project_extended_arena_snapshot(spec_miss.world_mut(), 10)),
            canonical_extended_snapshot_hash_hex(&project_extended_arena_snapshot(golden_swap.world_mut(), 10)),
            "case 1 extended_state_hash must match golden after spawn+despawn rollback"
        );

        // Case 2 (reverse): Golden does NOT swap ([1001, 2001]). Speculative swapped at T=6, rolls back at T=8!
        let (mut golden_keep, _) = build_world(false);
        let (mut spec_extra, origin_extra) = build_world(true);
        for _ in 1..=8 {
            step_one(&mut golden_keep);
            step_one(&mut spec_extra);
        }
        assert_eq!(active_ids(&mut golden_keep), vec![1001, 2001]);
        assert_eq!(active_ids(&mut spec_extra), vec![1001, 2002]);

        spec_extra.world_mut().resource_mut::<SpawnDespawnTrigger>().should_swap_on_trigger = false;
        {
            let pm = spec_extra.world().resource::<PredictionManager>();
            pm.earliest_mismatch_input.tick.set_if_lower(Tick(origin_extra.0 + 6));
            pm.earliest_mismatch_input.has_mismatches.store(true, Ordering::Release);
        }
        spec_extra.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
        spec_extra.update();
        assert_eq!(active_ids(&mut spec_extra), vec![1001, 2001], "cancelled swap must restore 2001 and despawn 2002");
        for _ in 9..=10 {
            step_one(&mut golden_keep);
            step_one(&mut spec_extra);
        }
        assert_eq!(
            canonical_snapshot_hash_hex(&project_arena_snapshot(spec_extra.world_mut(), 10)),
            canonical_snapshot_hash_hex(&project_arena_snapshot(golden_keep.world_mut(), 10)),
            "case 2 state_hash must match golden after cancelling speculative spawn+despawn"
        );
        assert_eq!(
            canonical_extended_snapshot_hash_hex(&project_extended_arena_snapshot(spec_extra.world_mut(), 10)),
            canonical_extended_snapshot_hash_hex(&project_extended_arena_snapshot(golden_keep.world_mut(), 10)),
            "case 2 extended_state_hash must match golden after cancelling speculative spawn+despawn"
        );
    }

    #[test]
    fn offline_solo_and_simultaneous_dynamic_open_room_join_leave_rejoin() {
        // 1. Offline Solo without signaling server (single Avian 3D world, WASD + RTS + cancel).
        let mut solo = LightyearAvianSession::new(LightyearSessionConfig {
            sync_mode: SyncMode::Rollback,
            tick_rate_hz: 30,
            expected_peers: 1,
            input_delay_ticks: 1,
            prediction_window_ticks: 8,
            state_history_ticks: 32,
            dynamic_membership: true,
            ..Default::default()
        });
        solo.start_offline_solo("arena-solo").expect("start offline solo");
        assert!(solo.is_offline_solo());
        assert_eq!(solo.state(), SessionState::Ready);
        let p0 = solo.snapshot().expect("solo snapshot").players[0].position;

        solo.submit(Command::MoveOrder {
            id: 11,
            target: [10.0, 0.0],
        })
        .expect("submit solo MoveOrder");
        for _ in 0..8 {
            solo.poll().expect("solo poll");
            solo.advance(Duration::from_millis(34)).expect("solo advance");
        }
        let p1 = solo.snapshot().expect("solo snapshot after rts").players[0].clone();
        assert_eq!(p1.move_target, Some([10.0, 0.0]));
        assert!(
            ((p1.position[0] - p0[0]).hypot(p1.position[2] - p0[2])) > 0.05,
            "solo Avian cube must move toward RTS target"
        );
        let evs = solo.drain_events();
        assert_eq!(evs.len(), 1);
        assert!(matches!(evs[0], GameEvent::OrderApplied { id: 11, .. }));

        // Cancel RTS via manual WASD input.
        solo.submit(Command::Input(MoveInput {
            forward: -1,
            strafe: 0,
            turn: 0,
            world_relative: true,
            aim_yaw_q: None,
        }))
        .expect("cancel rts with WASD");
        for _ in 0..4 {
            solo.advance(Duration::from_millis(34)).expect("advance cancel");
        }
        assert_eq!(
            solo.snapshot().expect("after cancel").players[0].move_target,
            None,
            "manual WASD input must cancel RTS MoveTo in offline solo"
        );
        let prog = solo.progress().expect("solo progress");
        assert_eq!(prog.confirmed, Some(prog.calculated));

        // 2. Simultaneous dynamic open-room join (both peers expected_peers == 1, no fixed wait).
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let url = format!("ws://{addr}");
        let make_cfg = || LightyearSessionConfig {
            signaling_url: url.clone(),
            sync_mode: SyncMode::Rollback,
            tick_rate_hz: 30,
            expected_peers: 1,
            input_delay_ticks: 1,
            prediction_window_ticks: 8,
            state_history_ticks: 32,
            dynamic_membership: true,
            handshake_timeout: Duration::from_secs(12),
            ..Default::default()
        };
        let mut a = LightyearAvianSession::new(make_cfg());
        let mut b = LightyearAvianSession::new(make_cfg());
        a.join("open-room-167").expect("a join");
        b.join("open-room-167").expect("b join");

        let deadline = std::time::Instant::now() + Duration::from_secs(12);
        let mut both_two_players = false;
        while std::time::Instant::now() < deadline {
            a.poll().expect("a poll");
            b.poll().expect("b poll");
            if a.state() == SessionState::Ready {
                a.advance(Duration::from_millis(33)).expect("a adv");
            }
            if b.state() == SessionState::Ready {
                b.advance(Duration::from_millis(33)).expect("b adv");
            }
            if a.state() == SessionState::Ready
                && b.state() == SessionState::Ready
                && a.snapshot().is_some_and(|s| s.players.len() == 2)
                && b.snapshot().is_some_and(|s| s.players.len() == 2)
                && a.progress().and_then(|p| p.confirmed).unwrap_or(0) >= 10
                && b.progress().and_then(|p| p.confirmed).unwrap_or(0) >= 10
            {
                both_two_players = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            both_two_players,
            "simultaneous dynamic open-room peers must converge to 2-player roster (a={:?}, b={:?})",
            a.diagnostics(),
            b.diagnostics()
        );
        a.leave();
        b.leave();
    }

    #[test]
    fn two_peers_pilot_aim_change_during_motion_rolls_back_and_converges_bit_exact() {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let url = format!("ws://{addr}");
        let seed = 2026_221u64;

        // Delay B -> A inputs containing tick 12 until A has predicted through tick 15 so A
        // mispredicts B's horizontal aim change + turn during motion and executes a real rollback.
        let mut faults_a = TransportFaultConfig::default();
        faults_a
            .rules
            .push(TransportFaultRule::HoldUntilLocalCalculated {
                from_tick: 12,
                to_tick: 12,
                release_when_local_calc_ge: 15,
            });

        let cfg_a = LightyearSessionConfig {
            signaling_url: url.clone(),
            sync_mode: SyncMode::Rollback,
            tick_rate_hz: 30,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 8,
            state_history_ticks: 32,
            room_seed_override: Some(seed),
            player_id_override: Some(1001),
            handshake_timeout: Duration::from_secs(12),
            test_fault_injector: Some(faults_a),
            ..Default::default()
        };
        let cfg_b = LightyearSessionConfig {
            signaling_url: url,
            sync_mode: SyncMode::Rollback,
            tick_rate_hz: 30,
            expected_peers: 2,
            input_delay_ticks: 1,
            prediction_window_ticks: 8,
            state_history_ticks: 32,
            room_seed_override: Some(seed),
            player_id_override: Some(2002),
            handshake_timeout: Duration::from_secs(12),
            ..Default::default()
        };

        let mut a = LightyearAvianSession::new(cfg_a);
        let mut b = LightyearAvianSession::new(cfg_b);
        a.join("pilot-aim-rollback-221").expect("join a");
        b.join("pilot-aim-rollback-221").expect("join b");
        drive_pair_until_ready(&mut a, &mut b, Duration::from_secs(12));

        let aim_initial = sr2_protocol::quantize_aim_yaw(0.4);
        let aim_shifted = sr2_protocol::quantize_aim_yaw(-2.1);

        // Both start driving forward with initial horizontal aim targets.
        a.submit(Command::Input(MoveInput {
            forward: 1,
            strafe: 0,
            turn: 1,
            world_relative: false,
            aim_yaw_q: Some(sr2_protocol::quantize_aim_yaw(-0.9)),
        }))
        .expect("submit a initial");
        b.submit(Command::Input(MoveInput {
            forward: 1,
            strafe: 0,
            turn: 0,
            world_relative: false,
            aim_yaw_q: Some(aim_initial),
        }))
        .expect("submit b initial");

        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);
        let end_tick = 32u64;
        let mut b_switched = false;
        let mut a_final_by_tick: BTreeMap<u64, (String, String)> = BTreeMap::new();
        let mut b_final_by_tick: BTreeMap<u64, (String, String)> = BTreeMap::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(12);

        while std::time::Instant::now() < deadline {
            let calc_b = b.progress().map_or(0, |p| p.calculated);
            if !b_switched && calc_b >= 10 {
                // Next local input assigned by B with d=1 targets tick 12: change aim & turn during motion.
                b.submit(Command::Input(MoveInput {
                    forward: 1,
                    strafe: 0,
                    turn: -1,
                    world_relative: false,
                    aim_yaw_q: Some(aim_shifted),
                }))
                .expect("submit b aim shift");
                b_switched = true;
            }

            a.poll().expect("poll a");
            b.poll().expect("poll b");
            if a.progress().map_or(0, |p| p.calculated) < end_tick {
                a.advance(fixed_dt).expect("advance a");
            }
            if b.progress().map_or(0, |p| p.calculated) < end_tick {
                b.advance(fixed_dt).expect("advance b");
            }

            for rec in a.drain_lockstep_tick_records() {
                a_final_by_tick.insert(rec.gameplay_tick, (rec.state_hash, rec.extended_state_hash));
            }
            for rec in b.drain_lockstep_tick_records() {
                b_final_by_tick.insert(rec.gameplay_tick, (rec.state_hash, rec.extended_state_hash));
            }

            let conf_a = a.progress().and_then(|p| p.confirmed).unwrap_or(0);
            let conf_b = b.progress().and_then(|p| p.confirmed).unwrap_or(0);
            if conf_a >= end_tick && conf_b >= end_tick {
                break;
            }
            std::thread::sleep(Duration::from_millis(8));
        }

        let conf_a = a.progress().and_then(|p| p.confirmed).unwrap_or(0);
        let conf_b = b.progress().and_then(|p| p.confirmed).unwrap_or(0);
        assert!(
            conf_a >= end_tick && conf_b >= end_tick,
            "both peers must confirm through tick {end_tick}, got conf_a={conf_a} conf_b={conf_b}"
        );
        assert!(
            a.rollback_count > 0,
            "expected peer A to execute a real Lightyear rollback after delayed B aim+turn change"
        );

        for t in 1..=end_tick {
            assert_eq!(
                a_final_by_tick.get(&t),
                b_final_by_tick.get(&t),
                "confirmed tick {t} state_hash / extended_state_hash diverged after rollback"
            );
        }

        let yaws_a = a.player_body_yaws();
        let yaws_b = b.player_body_yaws();
        assert_eq!(yaws_a, yaws_b, "final body_yaw / aim_target_yaw must match bit-for-bit");
        let (b_body_yaw, b_aim_target) = yaws_a[&2002];
        assert!(
            (b_aim_target - sr2_protocol::dequantize_aim_yaw(aim_shifted)).abs() < 1e-5,
            "expected B's aim_target_yaw to reflect shifted aim"
        );
        assert!(
            (b_body_yaw - sr2_protocol::dequantize_aim_yaw(aim_initial)).abs() > 0.2,
            "expected B's upper body to actually rotate toward shifted aim, got {b_body_yaw}"
        );

        a.leave();
        b.leave();
    }
}
