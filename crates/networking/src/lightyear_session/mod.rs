//! Phase 1.6 Lightyear `0.31.0` + Avian 3D `0.8.0` deterministic P2P session behind [`GameSession`].
//!
//! Transport seam:
//! - Matchbox WebRTC `ch0` (unordered unreliable) <-> Lightyear `Link` (`Bytes` / `BytesMut`).
//! - Matchbox WebRTC `ch1` (reliable ordered) <-> SR2 pre-game control handshake (`ControlMessage`).
//! - Explicit peer IDs via `LocalId(PeerId::Netcode(local))` / `RemoteId(PeerId::Netcode(remote))`
//!   with `Connected` / `Unlinked` handled directly on `lightyear_connection::ConnectionPlugin`
//!   (no `RawClient`, no `LocalAddr`, no socket-address dependency).

pub mod config;
pub mod input;
pub mod matchbox_bridge;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use bevy_app::{App, Plugin, PostUpdate, PreUpdate, TaskPoolPlugin};
use bevy_ecs::prelude::*;
use bevy_state::app::StatesPlugin;
use bevy_time::{Fixed, Time, TimePlugin, TimeUpdateStrategy};
use bevy_transform::TransformPlugin;
use bytes::{Bytes, BytesMut};
use lightyear_avian3d::plugin::{AvianReplicationMode, LightyearAvianPlugin};
use lightyear_connection::ConnectionPlugin;
use lightyear_connection::client::{Client, Connected};
use lightyear_connection::p2p::P2P;
use lightyear_core::id::{LocalId, PeerId as LightyearPeerId, RemoteId};
use lightyear_core::plugin::CorePlugins;
use lightyear_core::prelude::{LocalTimeline, Tick};
use lightyear_core::time::Instant;
use lightyear_deterministic_replication::prelude::DeterministicReplicationPlugin;
use lightyear_link::LinkReceiveSystems;
use lightyear_link::prelude::{Link, LinkSystems, Linked, UnlinkReason, Unlinked};
use lightyear_messages::plugin::MessagePlugin;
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
use sr2_arena_avian::{
    ARENA_HALF_EXTENT, AngularVelocity, AppliedOrderLog, ArenaAvianConfig, ArenaAvianPlugin,
    ArenaCollisionStats, ArenaStepTick, LinearVelocity, PendingMoveOrder, Position, RigidBody,
    Rotation, SpawnPose, UnitControlState, canonical_snapshot_hash_hex, compute_spawn_poses,
    player_unit_bundle, project_arena_snapshot, spawn_arena_static_geometry,
};
use sr2_protocol::session::{
    Capabilities, Command, GameEvent, GameSession, Progress, SessionError, SessionState, SyncMode,
};
use sr2_protocol::{
    ArenaSnapshot, MoveInput, PlayerCubeState, PlayerId, SignalingStatus,
};

pub use config::{
    ControlHandshake, ControlMessage, LIGHTYEAR_PROVIDER_NAME, LightyearSessionConfig,
    SR2_LIGHTYEAR_PROTOCOL_VERSION, WireSyncMode,
};
pub use input::{
    LocalCommandInbox, LocalInputMarker, Sr2ActionState, Sr2InputBuffer, Sr2InputPlugin,
    Sr2InputSequence, Sr2TickInput,
};
pub use matchbox_bridge::{
    CHANNEL_CONTROL, CHANNEL_LIGHTYEAR_LINK, DualChannelTraffic, MatchboxP2PTransport,
    MatchboxTransportEvent,
};

/// Base hash for deterministic `InputTarget::PreSpawned` player routing in P2P.
const PLAYER_INPUT_HASH_BASE: u64 = 0x5352_3250_0000_0000;

/// Session-origin raw Lightyear tick (`start_tick - 1`) so first gameplay tick maps to `1`.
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

/// Lightyear IO plugin bridging `MatchboxBridgeQueues` (`ch0`) into `Link::recv` and `Link::send`.
struct MatchboxLinkPlugin;

impl Plugin for MatchboxLinkPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<MatchboxBridgeQueues>();
        app.add_systems(
            PreUpdate,
            matchbox_receive_into_links.in_set(LinkReceiveSystems::BufferToLink),
        );
        app.add_systems(
            PostUpdate,
            matchbox_send_from_links.in_set(LinkSystems::Send),
        );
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
    roster: Option<Res<AgreedRoster>>,
) {
    let Some(roster) = roster else {
        tracing::error!("P2PStarted triggered without AgreedRoster");
        return;
    };
    let start_tick = trigger.start_tick;
    let origin_tick = Tick(start_tick.0.wrapping_sub(1));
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
    pub signaling_status: SignalingStatus,
    pub signaling_error: Option<String>,
    pub last_error: Option<String>,
    pub traffic: DualChannelTraffic,
    pub collision_stats: ArenaCollisionStats,
    pub state_hash: Option<String>,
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
    last_poll_at: Option<Instant>,

    // ch1 pre-game handshake state
    local_player_id: Option<PlayerId>,
    local_handshake: Option<ControlHandshake>,
    hello_sent_to: BTreeSet<PlayerId>,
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

    // Ready-state projections and confirmation-gated event queue
    cached_snapshot: Option<ArenaSnapshot>,
    cached_progress: Option<Progress>,
    cached_state_hash: Option<String>,
    /// Orders executed during simulation, keyed by `(player, order_id) -> applied_tick`.
    staged_orders: BTreeMap<(PlayerId, u64), u64>,
    /// Orders already promoted to `ready_events` (prevents duplicate publication).
    published_orders: BTreeSet<(PlayerId, u64)>,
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
            cached_snapshot: None,
            cached_progress: None,
            cached_state_hash: None,
            staged_orders: BTreeMap::new(),
            published_orders: BTreeSet::new(),
            ready_events: Vec::new(),
        }
    }

    pub fn config(&self) -> &LightyearSessionConfig {
        &self.config
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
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
            None => (0, SignalingStatus::Offline, None, DualChannelTraffic::default()),
        };
        let collision_stats = self
            .app
            .as_ref()
            .and_then(|app| app.world().get_resource::<ArenaCollisionStats>())
            .cloned()
            .unwrap_or_default();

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
            signaling_status,
            signaling_error,
            last_error: self.last_error.clone(),
            traffic,
            collision_stats,
            state_hash: self.cached_state_hash.clone(),
        }
    }

    fn build_headless_app(&self, room: &str) -> App {
        let tick_duration = Duration::from_secs_f64(1.0 / f64::from(self.config.tick_rate_hz));
        let room_seed = self.config.effective_room_seed(room);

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
        let mut pred_manager = PredictionManager::default();
        pred_manager.rollback_policy.state = RollbackMode::Disabled;
        pred_manager.rollback_policy.input = RollbackMode::Check;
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
        let connected = transport.connected_players();
        for peer_player in connected {
            if !self.hello_sent_to.contains(&peer_player)
                && transport.send_control(peer_player, &ControlMessage::Hello(local_hs.clone()))
            {
                self.hello_sent_to.insert(peer_player);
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

    fn refresh_ready_state(&mut self) {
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

        let events = self
            .transport
            .as_mut()
            .map(MatchboxP2PTransport::poll)
            .unwrap_or_default();

        for ev in events {
            match ev {
                MatchboxTransportEvent::LocalAssigned { player_id, .. } => {
                    self.local_player_id = Some(player_id);
                    self.local_handshake = Some(
                        self.config.build_handshake(&self.room_id, player_id),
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
                    from_player,
                    message,
                    ..
                } => match message {
                    ControlMessage::Hello(remote_hs) => {
                        self.send_pending_hellos();
                        if let Some(local_hs) = &self.local_handshake {
                            if let Err(reason) = local_hs.check_compatible(&remote_hs) {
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
                        self.remote_hellos.insert(from_player, remote_hs);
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
                    from_player,
                    error,
                    ..
                } => {
                    let reason = format!(
                        "invalid control message on ch1 from peer {from_player}: {error}"
                    );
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
                MatchboxTransportEvent::LinkPacketReceived {
                    from_player,
                    payload,
                    ..
                } => {
                    if let Some(app) = self.app.as_mut() {
                        app.world_mut()
                            .resource_mut::<MatchboxBridgeQueues>()
                            .inbound
                            .entry(from_player)
                            .or_default()
                            .push_back(payload);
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
                    self.refresh_ready_state();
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
            // Pump network I/O and Lightyear PreUpdate/PostUpdate without advancing gameplay ticks.
            if let Some(app) = self.app.as_mut() {
                app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
                app.update();
            }
            self.flush_outbound_link_packets();
            self.refresh_ready_state();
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
                    .push_back(PendingMoveOrder { id, target });
            }
        }
        Ok(())
    }

    fn advance(&mut self, elapsed: Duration) -> Result<(), SessionError> {
        if self.state != SessionState::Ready {
            return Err(SessionError::NotReady);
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
            "peer B did not observe peer A movement: disp={disp_a_on_b:.3}m"
        );
        assert!(
            disp_b_on_a > 1.0,
            "peer A did not observe peer B movement: disp={disp_b_on_a:.3}m"
        );

        // Verify honest confirmation and exactly one final OrderApplied event for order 17.
        let prog_a = a.progress().unwrap();
        assert!(
            prog_a.confirmed.is_some(),
            "expected real remote input confirmation on peer A, got {prog_a:?}"
        );
        let own_events: Vec<_> = a_order_events
            .into_iter()
            .filter(|e| matches!(e, GameEvent::OrderApplied { player, id, .. } if *player == id_a && *id == 17))
            .collect();
        assert_eq!(own_events.len(), 1, "expected exactly one OrderApplied(17), got {own_events:?}");
    }
}
