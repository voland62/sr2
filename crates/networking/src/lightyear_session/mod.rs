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
#[cfg(any(test, feature = "test-hooks"))]
pub mod fault_injector;
pub mod input;
pub mod ledger;
pub mod matchbox_bridge;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use bevy_app::{App, Plugin, PostUpdate, PreUpdate, TaskPoolPlugin};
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
use lightyear_deterministic_replication::prelude::DeterministicReplicationPlugin;
use lightyear_link::LinkReceiveSystems;
use lightyear_link::prelude::{Link, LinkSystems, Linked, UnlinkReason, Unlinked};
use lightyear_messages::plugin::{MessagePlugin, MessageSystems};
use lightyear_messages::prelude::{AppMessageExt, MessageReceiver, MessageSender};
use lightyear_p2p::P2PProtocolPlugin;
use lightyear_p2p::prelude::{P2PSession, P2PSessionPlugin, P2PStart, P2PStarted};
use lightyear_prediction::manager::{LastConfirmedInput, PredictionManager, RollbackMode};
use lightyear_prediction::plugin::{PredictionMarkerPlugin, PredictionPlugin};
use lightyear_prediction::prelude::PredictionBuilderExt;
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
    ArenaCollisionStats, ArenaSimStepCounters, ArenaStepTick, ArenaUnitInput, LinearVelocity,
    LockstepTickGate, PlayerUnit, Position, RigidBody, Rotation, SpawnPose, UnitControlState,
    canonical_snapshot_hash_hex, compute_spawn_poses, physics_substep_count, player_unit_bundle,
    project_arena_snapshot, set_physics_paused, spawn_arena_static_geometry,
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
#[cfg(any(test, feature = "test-hooks"))]
pub use fault_injector::{
    DEFAULT_DELIVERY_LOG_CAP, FaultDeliveryEvent, TransportFaultConfig, TransportFaultInjector,
    TransportFaultRule,
};
pub use input::{
    LocalCommandInbox, LocalInputMarker, Sr2ActionState, Sr2InputBuffer, Sr2InputPlugin,
    Sr2InputSequence, Sr2TickInput,
};
pub use ledger::{
    AppliedOrderSummary, ContiguousInputLedger, DEFAULT_LEDGER_HISTORY_WINDOW,
    DEFAULT_PAUSE_RECORD_CAP, DEFAULT_TICK_RECORD_RING_CAP, LOCKSTEP_INPUT_REDUNDANCY, LedgerStats,
    LockstepPauseRecord, LockstepTickRecord, RepairResponse, Sr2LockstepWireMsg,
};
pub use matchbox_bridge::{
    CHANNEL_CONTROL, CHANNEL_LIGHTYEAR_LINK, DualChannelTraffic, MatchboxP2PTransport,
    MatchboxTransportEvent,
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
    fn contains(&self, key: &(PlayerId, u64)) -> bool {
        self.set.contains(key)
    }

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

    fn clear(&mut self) {
        self.set.clear();
        self.order.clear();
    }
}

/// Unordered unreliable Lightyear channel carrying [`Sr2LockstepWireMsg`] packets over `ch0`.
pub struct Sr2LockstepChannel;

/// Session-origin raw Lightyear tick (`start_tick - 1` for Rollback, `start_tick` for Lockstep).
#[derive(Resource, Clone, Copy, Debug)]
pub struct SessionOriginTick(pub Tick);

/// Agreed pre-game roster and spawn layout verified on `ch1` before `P2PStart`.
#[derive(Resource, Clone, Debug)]
struct AgreedRoster {
    local_id: PlayerId,
    poses: Vec<SpawnPose>,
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

/// Decoded inbound Lockstep wire messages drained during `PreUpdate` (after `MessageSystems::Receive`,
/// before Lightyear clears `MessageReceiver` in `Last`).
#[derive(Resource, Default)]
struct LockstepWireInbox {
    incoming: Vec<(PlayerId, Sr2LockstepWireMsg)>,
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
    // In Rollback mode, FixedMain steps start_tick immediately after P2PStarted -> origin = start_tick - 1.
    // In strict Lockstep mode, LockstepTickGate blocks that initial unconfirmed step -> origin = start_tick,
    // so gameplay tick 1 executes on raw tick start_tick + 1 once all peers' actual inputs arrive.
    let origin_tick = if gate.enabled {
        start_tick
    } else {
        Tick(start_tick.0.wrapping_sub(1))
    };
    commands.insert_resource(SessionOriginTick(origin_tick));
    commands.insert_resource(ArenaStepTick(0));
    commands.insert_resource(P2PReadyMarker { start_tick });

    spawn_arena_static_geometry(&mut commands, config.arena_half_extent);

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
}

/// Diagnostic telemetry exposed alongside [`GameSession`] for harnesses and Web smoke checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LightyearSessionDiagnostics {
    pub state: SessionState,
    pub room_id: String,
    pub local_player_id: Option<PlayerId>,
    pub peer_count: usize,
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
    pub lockstep_paused: bool,
    pub lockstep_waiting_for_tick: Option<u64>,
    pub lockstep_pause_count: u64,
    pub lockstep_total_pause_ms: u64,
    pub lockstep_polls_while_paused: u64,
    pub lockstep_tick_records_dropped: u64,
    pub lockstep_pauses_dropped: u64,
    pub ledger_stats: LedgerStats,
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
    last_error: Option<String>,
    transport: Option<MatchboxP2PTransport>,
    app: Option<App>,
    connect_started_at: Option<Instant>,
    ready_started_at: Option<Instant>,
    last_poll_at: Option<Instant>,

    // ch1 pre-game handshake state
    local_player_id: Option<PlayerId>,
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

    // Ready-state projections and confirmation-gated event queue
    cached_snapshot: Option<ArenaSnapshot>,
    cached_progress: Option<Progress>,
    cached_state_hash: Option<String>,
    /// Orders executed during simulation, keyed by `(player, order_id) -> applied_tick`.
    staged_orders: BTreeMap<(PlayerId, u64), u64>,
    /// Bounded FIFO window of orders already promoted to `ready_events` (prevents duplicate publication).
    published_orders: PublishedOrderWindow,
    ready_events: Vec<GameEvent>,
}

impl LightyearAvianSession {
    pub fn new(config: LightyearSessionConfig) -> Self {
        Self {
            config,
            state: SessionState::Idle,
            room_id: String::new(),
            epoch: 0,
            last_error: None,
            transport: None,
            app: None,
            connect_started_at: None,
            ready_started_at: None,
            last_poll_at: None,
            local_player_id: None,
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
            cached_snapshot: None,
            cached_progress: None,
            cached_state_hash: None,
            staged_orders: BTreeMap::new(),
            published_orders: PublishedOrderWindow::default(),
            ready_events: Vec::new(),
        }
    }

    pub fn config(&self) -> &LightyearSessionConfig {
        &self.config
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

        LightyearSessionDiagnostics {
            state: self.state,
            room_id: self.room_id.clone(),
            local_player_id: self.local_player_id,
            peer_count,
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
            ledger_stats: self.ledger_stats(),
        }
    }

    fn fixed_tick_duration(&self) -> Duration {
        Duration::from_secs_f64(1.0 / f64::from(self.config.tick_rate_hz))
    }

    fn build_headless_app(&self, room: &str) -> App {
        let tick_duration = self.fixed_tick_duration();
        let room_seed = self.config.effective_room_seed(room);
        let is_lockstep = self.is_lockstep();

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

        // Register SR2's ch0 unordered-unreliable channel & wire message for contiguous
        // per-tick Lockstep input exchange and NACK/repair gap recovery on the same Lightyear Link.
        app.add_channel::<Sr2LockstepChannel>(ChannelSettings {
            mode: ChannelMode::UnorderedUnreliable,
            ..Default::default()
        })
        .add_direction(NetworkDirection::Bidirectional);
        app.register_message::<Sr2LockstepWireMsg>()
            .add_direction(NetworkDirection::Bidirectional);

        app.add_plugins(MatchboxLinkPlugin);
        app.add_plugins(Sr2InputPlugin::default());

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

        // In strict Lockstep, gate ArenaAvianSystems and pause Avian Time<Physics> until
        // every player's actual tick input has been admitted for the next tick.
        if is_lockstep {
            app.insert_resource(LockstepTickGate {
                enabled: true,
                allow_sim_step: false,
            });
            set_physics_paused(app.world_mut(), true);
        }

        // Register Avian canonical physics state and SR2 unit control state into prediction history.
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

        // Configure input-only prediction (state-sync pose corrections disabled).
        // In strict Lockstep, disable speculative rollback so only admitted verified ticks step.
        let mut pred_manager = PredictionManager::default();
        pred_manager.rollback_policy.state = RollbackMode::Disabled;
        pred_manager.rollback_policy.input = if is_lockstep {
            RollbackMode::Disabled
        } else {
            RollbackMode::Check
        };
        pred_manager.rollback_policy.max_rollback_ticks =
            self.config.prediction_window_ticks.max(16);
        app.insert_resource(pred_manager);

        let max_predicted = match self.config.sync_mode {
            SyncMode::Lockstep => 0,
            SyncMode::Rollback | SyncMode::StateSync => self.config.prediction_window_ticks,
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
        err
    }

    fn reset_internal_state(&mut self) {
        self.transport = None;
        self.app = None;
        self.connect_started_at = None;
        self.ready_started_at = None;
        self.last_poll_at = None;
        self.local_player_id = None;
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
        self.cached_snapshot = None;
        self.cached_progress = None;
        self.cached_state_hash = None;
        self.staged_orders.clear();
        self.published_orders.clear();
        self.ready_events.clear();
        self.last_error = None;
    }

    fn send_pending_hellos(&mut self) {
        let Some(local_hs) = self.local_handshake.clone() else {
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
        let Some(transport) = self.transport.as_mut() else {
            return;
        };
        let outbound = {
            let mut queues = app.world_mut().resource_mut::<MatchboxBridgeQueues>();
            std::mem::take(&mut queues.outbound)
        };
        for (to_player, payload) in outbound {
            transport.send_link_packet(to_player, payload);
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
            injector.process(now, incoming)
        } else {
            let wall_ms = now.saturating_duration_since(_now_origin).as_millis() as u64;
            for (from_player, msg) in &incoming {
                if self.lockstep_delivery_log.len() >= DEFAULT_DELIVERY_LOG_CAP {
                    self.lockstep_delivery_log.pop_front();
                    self.lockstep_delivery_log_dropped += 1;
                }
                self.lockstep_delivery_log.push_back(FaultDeliveryEvent {
                    wall_ms,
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
        let mut outbound_wire: Vec<(PlayerId, Sr2LockstepWireMsg)> = Vec::new();
        let mut unrecoverable_err: Option<String> = None;
        if let Some(ledger) = self.lockstep_ledger.as_mut() {
            for (from_player, msg) in deliverable {
                match msg {
                    Sr2LockstepWireMsg::InputBatch { entries, .. } => {
                        ledger.ingest_remote_entries(from_player, false, entries);
                    }
                    Sr2LockstepWireMsg::InputRepair { entries, .. } => {
                        ledger.ingest_remote_entries(from_player, true, entries);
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
                                "unrecoverable lockstep input gap from peer {from_player}: missing tick(s) {blocking:?} were already compacted (earliest_available_tick={earliest_available_tick})"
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

        // Periodically issue targeted NACKs if we are paused or a hole was detected.
        let waiting_tick = self
            .lockstep_active_pause
            .as_ref()
            .map(|p| p.waiting_for_tick);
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

        // Keep re-sending latest local InputBatch periodically while paused so a peer
        // waiting on our ticks recovers cleanly even after unreliable ch0 loss.
        let should_resend_batch = self.lockstep_active_pause.is_some()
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
        let lead_in = u64::from(self.config.input_delay_ticks);
        let mut produced_any = false;

        loop {
            let latest = self
                .lockstep_ledger
                .as_ref()
                .map_or(0, ContiguousInputLedger::latest_local_tick);
            if latest >= target_tick {
                break;
            }
            let next_local_tick = latest + 1;
            let tick_input = if next_local_tick <= lead_in {
                TickInput::empty()
            } else if let Some(app) = self.app.as_mut() {
                app.world_mut()
                    .resource_mut::<LocalCommandInbox>()
                    .take_tick_input()
            } else {
                TickInput::empty()
            };

            if let Some(ledger) = self.lockstep_ledger.as_mut()
                && ledger.record_local_input(next_local_tick, tick_input)
            {
                produced_any = true;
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

    fn open_or_update_lockstep_pause(&mut self, waiting_for_tick: u64, missing_peers: Vec<PlayerId>) {
        let now = Instant::now();
        if let Some(active) = self.lockstep_active_pause.as_mut() {
            if active.waiting_for_tick == waiting_for_tick {
                active.missing_peers = missing_peers;
                return;
            }
            self.close_lockstep_pause(now);
        }
        let pause_index = self.lockstep_completed_pause_count + 1;
        self.lockstep_active_pause = Some(ActiveLockstepPause {
            pause_index,
            paused_at_tick: self.lockstep_executed_tick,
            waiting_for_tick,
            missing_peers,
            reason: "waiting_for_remote_input".to_string(),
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
            let mut query = world.query::<(&PlayerUnit, &mut ArenaUnitInput, &mut Sr2ActionState)>();
            for (unit, mut arena_input, mut action_state) in query.iter_mut(world) {
                if let Some(inp) = inputs_by_player.get(&unit.id) {
                    arena_input.tick_input = inp.clone();
                    action_state.0 = Sr2TickInput(inp.clone());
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
        app.insert_resource(TimeUpdateStrategy::ManualDuration(fixed_dt));
        app.update();

        // Immediately re-engage strict Lockstep gate & pause Avian physics after the single tick.
        let (
            network_tick,
            substep_count,
            sim_counters,
            applied_records,
            unit_contact_ticks,
            snapshot,
        ) = {
            let world = app.world_mut();
            world.resource_mut::<LockstepTickGate>().allow_sim_step = false;
            set_physics_paused(world, true);

            let net_tick = world.resource::<LocalTimeline>().tick().0;
            let substeps = physics_substep_count(world);
            let counters = *world.resource::<ArenaSimStepCounters>();
            let applied = world.resource_mut::<AppliedOrderLog>().drain_all();
            let contacts = world.resource::<ArenaCollisionStats>().unit_contact_ticks;
            let snap = project_arena_snapshot(world, tick);
            (net_tick, substeps, counters, applied, contacts, snap)
        };

        self.flush_outbound_link_packets();
        self.lockstep_executed_tick = tick;

        if let Some(ledger) = self.lockstep_ledger.as_mut() {
            ledger.compact_through(tick);
        }

        let state_hash = canonical_snapshot_hash_hex(&snapshot);
        let mut applied_summaries = Vec::with_capacity(applied_records.len());
        for rec in applied_records {
            applied_summaries.push(AppliedOrderSummary {
                tick: rec.tick,
                player: rec.player,
                order_id: rec.order_id,
                kind: rec.kind,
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
            }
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
            gameplay_tick: tick,
            network_tick,
            substep_count,
            sim_unit_steps: sim_counters.unit_steps,
            sim_physics_steps: sim_counters.physics_steps,
            confirmed_tick: confirmed,
            wall_ms,
            state_hash: state_hash.clone(),
            unit_contact_ticks,
            applied_orders: applied_summaries,
            inputs_by_player,
            snapshot: snapshot.clone(),
        });

        self.cached_snapshot = Some(snapshot);
        self.cached_state_hash = Some(state_hash);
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
            let initial_snapshot = build_initial_snapshot(
                self.config.tick_rate_hz,
                room_seed,
                ARENA_HALF_EXTENT,
                &poses,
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

                app.insert_resource(AgreedRoster {
                    local_id,
                    poses: local_poses,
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
            let hash = canonical_snapshot_hash_hex(&snap);
            self.cached_snapshot = Some(snap);
            self.cached_state_hash = Some(hash);
        }
        self.cached_progress = Some(Progress {
            epoch: self.epoch,
            calculated: 0,
            confirmed: None,
        });

        // Pre-produce explicit empty lead-in inputs for ticks 1..=input_delay_ticks so peers
        // can begin Lockstep execution immediately once remote lead-in ticks arrive.
        if self.config.input_delay_ticks > 0 {
            self.produce_local_lockstep_inputs_up_to(u64::from(self.config.input_delay_ticks));
        }
    }

    fn refresh_ready_state(&mut self) {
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
            return;
        }

        let Some(app) = self.app.as_mut() else {
            return;
        };
        let Some(start_tick) = self.p2p_start_tick else {
            return;
        };

        let origin_raw = start_tick.0.wrapping_sub(1);
        let local_raw = app.world().resource::<LocalTimeline>().tick().0;
        let calculated = if local_raw >= origin_raw {
            u64::from(local_raw - origin_raw)
        } else {
            0
        };

        // Drain newly executed orders from ArenaAvian into our confirmation-gated staging table.
        let newly_applied = app
            .world_mut()
            .resource_mut::<AppliedOrderLog>()
            .drain_all();
        for rec in newly_applied {
            let key = (rec.player, rec.order_id);
            if !self.published_orders.contains(&key) {
                self.staged_orders.insert(key, rec.tick);
            }
        }

        // Compute honest confirmed tick from Lightyear's LastConfirmedInput across all remote peers.
        // Never invent or fake a confirmation tick before real remote inputs arrive for >= start_tick.
        let prev_confirmed = self.cached_progress.and_then(|p| p.confirmed);
        let candidate_confirmed = app
            .world()
            .get_resource::<LastConfirmedInput>()
            .and_then(|lci| {
                if !lci.received_for_all_clients {
                    return None;
                }
                let raw = lci.get()?;
                if raw < start_tick {
                    return None;
                }
                let rel = u64::from(raw.0.wrapping_sub(origin_raw));
                Some(rel.min(calculated))
            });

        let confirmed = match (prev_confirmed, candidate_confirmed) {
            (Some(prev), Some(cand)) => Some(prev.max(cand).min(calculated)),
            (Some(prev), None) => Some(prev.min(calculated)),
            (None, Some(cand)) => Some(cand.min(calculated)),
            (None, None) => None,
        };

        // Release final OrderApplied events ONLY once `applied_tick <= confirmed`.
        if let Some(confirmed_tick) = confirmed {
            let mut promoted = Vec::new();
            for (&(player, order_id), &applied_tick) in &self.staged_orders {
                if applied_tick <= confirmed_tick
                    && self.published_orders.insert((player, order_id))
                {
                    promoted.push((applied_tick, player, order_id));
                }
            }
            promoted.sort_unstable();
            for (tick, player, id) in promoted {
                self.staged_orders.remove(&(player, id));
                self.ready_events.push(GameEvent::OrderApplied {
                    epoch: self.epoch,
                    tick,
                    player,
                    id,
                });
            }
        }

        let snapshot = project_arena_snapshot(app.world_mut(), calculated);
        let state_hash = canonical_snapshot_hash_hex(&snapshot);
        self.cached_snapshot = Some(snapshot);
        self.cached_state_hash = Some(state_hash);
        self.cached_progress = Some(Progress {
            epoch: self.epoch,
            calculated,
            confirmed,
        });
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
            late_join: false,
            host_migration: false,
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
                    self.local_handshake = Some(
                        self.config.build_handshake(&self.room_id, effective_local),
                    );
                    self.send_pending_hellos();
                }
                MatchboxTransportEvent::PeerConnected { .. } => {
                    self.send_pending_hellos();
                }
                MatchboxTransportEvent::PeerDisconnected { player_id, .. } => {
                    if let (Some(app), Some(&link_entity)) =
                        (self.app.as_mut(), self.peer_links.get(&player_id))
                    {
                        if let Ok(mut entity_mut) = app.world_mut().get_entity_mut(link_entity) {
                            entity_mut.insert(Unlinked {
                                reason: UnlinkReason::ByPeer(format!(
                                    "WebRTC peer {player_id} disconnected"
                                )),
                            });
                        }
                    }
                    if self.state == SessionState::Connecting && self.ch1_handshake_complete {
                        return Err(self.fail_with(SessionError::Connection(format!(
                            "peer {player_id} disconnected during P2P start barrier"
                        ))));
                    }
                }
                MatchboxTransportEvent::ControlReceived {
                    from_peer,
                    from_player,
                    message,
                } => match message {
                    ControlMessage::Hello(remote_hs) => {
                        let negotiated_remote_id = remote_hs.player_id;
                        if let Some(t) = self.transport.as_mut() {
                            t.bind_peer_player_id(from_peer, negotiated_remote_id);
                        }
                        self.send_pending_hellos();
                        if let Some(local_hs) = &self.local_handshake {
                            if let Err(reason) = local_hs.check_compatible(&remote_hs) {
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
                        }
                        self.remote_hellos.insert(negotiated_remote_id, remote_hs);
                    }
                    ControlMessage::RosterConfirm {
                        roster,
                        initial_state_hash,
                    } => {
                        self.remote_confirms
                            .insert(from_player, (roster, initial_state_hash));
                    }
                    ControlMessage::Reject { reason } => {
                        return Err(self.fail_with(SessionError::Rejected(reason)));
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
                    from_player,
                    payload,
                    ..
                } => {
                    if let Some(app) = self.app.as_mut() {
                        let mut queues = app.world_mut().resource_mut::<MatchboxBridgeQueues>();
                        let q = queues.inbound.entry(from_player).or_default();
                        if q.len() >= MAX_INBOUND_LINK_QUEUE_PER_PEER {
                            q.pop_front();
                        }
                        q.push_back(payload);
                    }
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
            self.send_pending_hellos();
            self.try_advance_ch1_handshake()?;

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
                        self.refresh_ready_state();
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
                    "timed out after {:?} waiting for ch1 handshake / P2PStart (peers={}, ch1_complete={}, p2p_triggered={})",
                    self.config.handshake_timeout,
                    self.transport.as_ref().map_or(0, |t| t.peer_count()),
                    self.ch1_handshake_complete,
                    self.p2p_start_triggered
                );
                return Err(self.fail_with(SessionError::Connection(msg)));
            }
        } else if self.state == SessionState::Ready {
            if self.is_lockstep() {
                self.pump_lockstep_network()?;
                self.refresh_ready_state();
            } else {
                // Pump network I/O and Lightyear PreUpdate/PostUpdate without advancing gameplay ticks.
                if let Some(app) = self.app.as_mut() {
                    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
                    app.update();
                }
                self.flush_outbound_link_packets();
                self.refresh_ready_state();
            }
        }

        Ok(())
    }

    fn submit(&mut self, command: Command) -> Result<(), SessionError> {
        if self.state != SessionState::Ready {
            return Err(SessionError::NotReady);
        }
        let app = self.app.as_mut().ok_or(SessionError::NotReady)?;
        let mut inbox = app.world_mut().resource_mut::<LocalCommandInbox>();
        match command {
            Command::Input(mv) => {
                inbox.held_input = mv.clamped();
            }
            Command::MoveOrder { id, target } => {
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
        if self.is_lockstep() {
            let fixed_dt = self.fixed_tick_duration();
            self.lockstep_accumulator += elapsed;
            if let Some(active) = self.lockstep_active_pause.as_mut() {
                active.advance_calls_during_pause += 1;
            }

            // First drain any freshly delivered network inputs without advancing simulation.
            self.pump_lockstep_network()?;

            while self.lockstep_accumulator >= fixed_dt {
                let next_tick = self.lockstep_executed_tick + 1;
                let produce_up_to = next_tick + u64::from(self.config.input_delay_ticks);
                self.produce_local_lockstep_inputs_up_to(produce_up_to);

                let maybe_inputs = self
                    .lockstep_ledger
                    .as_ref()
                    .and_then(|l| l.collect_tick_inputs(next_tick));

                if let Some(inputs_by_player) = maybe_inputs {
                    self.close_lockstep_pause(Instant::now());
                    self.lockstep_accumulator -= fixed_dt;
                    self.execute_admitted_lockstep_tick(next_tick, inputs_by_player);
                } else {
                    let missing = self
                        .lockstep_ledger
                        .as_ref()
                        .map(|l| l.missing_peers_for(next_tick))
                        .unwrap_or_default();
                    self.open_or_update_lockstep_pause(next_tick, missing);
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

            self.refresh_ready_state();
            return Ok(());
        }

        let app = self.app.as_mut().ok_or(SessionError::NotReady)?;
        app.insert_resource(TimeUpdateStrategy::ManualDuration(elapsed));
        app.update();
        self.flush_outbound_link_packets();
        self.refresh_ready_state();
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

            // Deliberately pass 3 fixed steps in a single advance() call to prove multi-step gating!
            let step_a = if a.progress().unwrap().calculated == 3 {
                fixed_dt * 3
            } else {
                fixed_dt
            };
            if a.progress().unwrap().calculated < end_tick {
                a.advance(step_a).expect("advance a");
            }
            if b.progress().unwrap().calculated < end_tick {
                b.advance(fixed_dt).expect("advance b");
            }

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

            if a.progress().unwrap().calculated < end_tick {
                a.advance(fixed_dt).expect("advance a");
            }
            if b.progress().unwrap().calculated < end_tick {
                b.advance(fixed_dt).expect("advance b");
            }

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

            if a.progress().unwrap().calculated < end_tick {
                let step = if a.is_lockstep_paused() {
                    fixed_dt * 3
                } else {
                    fixed_dt
                };
                a.advance(step).expect("advance a");
            }
            if b.progress().unwrap().calculated < end_tick {
                b.advance(fixed_dt).expect("advance b");
            }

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

            if a.progress().unwrap().calculated < end_tick {
                a.advance(fixed_dt).expect("advance a");
            }
            if b.progress().unwrap().calculated < end_tick {
                b.advance(fixed_dt).expect("advance b");
            }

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
            format!("{err:?}").contains("unrecoverable lockstep input gap"),
            "unexpected error: {err:?}"
        );
        assert_eq!(a.ledger_stats().unrecoverable_repairs_reported, 1);
    }
}
