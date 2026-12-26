use std::collections::BTreeMap;

use sr2_protocol::{
    ArenaSnapshot, DEFAULT_ROOM_ID, MoveInput, NetConnectionState, NetMessage, PlayerCubeState,
    PlayerId,
};
use sr2_simulation::ArenaSim;

use crate::{NetEvent, NetRoomClient, NetTrafficStats, PeerId};

/// Purely observational lifecycle & protocol events emitted by [`ArenaNetSession`]
/// for external harnesses and telemetry without altering replication behavior.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    LocalAssigned {
        peer_id: Option<PeerId>,
        player_id: PlayerId,
    },
    PeerConnected {
        peer_id: PeerId,
        player_id: PlayerId,
    },
    PeerDisconnected {
        peer_id: PeerId,
        player_id: PlayerId,
    },
    RoomStateSyncSent {
        target_player: PlayerId,
        tick: u64,
        player_count: usize,
    },
    RoomStateSyncApplied {
        from_player: PlayerId,
        snapshot_tick: u64,
        prev_local_tick: u64,
        player_count: usize,
    },
    MoveOrderReceived {
        from_player: PlayerId,
        player_id: PlayerId,
        target: [f32; 2],
    },
    PlayerLeftReceived {
        player_id: PlayerId,
    },
    StateHashCheckSent {
        tick: u64,
        state_hash: String,
    },
    StateHashCheckReceived {
        from_player: PlayerId,
        remote_tick: u64,
        local_tick: u64,
        remote_hash: String,
        local_hash_if_matched: Option<String>,
        matched_tick: bool,
        hashes_equal: Option<bool>,
    },
    HostChanged {
        previous: Option<PlayerId>,
        current: Option<PlayerId>,
    },
    NetError(String),
}

/// Deterministic local player ID used while running offline in Solo mode.
pub const SOLO_PLAYER_ID: PlayerId = 0x5010_0001;
const NET_INPUT_HEARTBEAT_SECS: f32 = 0.14;
const HASH_CHECK_TICK_INTERVAL: u64 = 30;
/// Tick lead indicating an already-active match (join-in-progress) rather than simultaneous startup.
const LATE_JOIN_TICK_GAP: u64 = 12;
/// Minimum ticks elapsed in a room before advertising `has_active_room = true` in `Hello`.
const ACTIVE_ROOM_MIN_TICKS: u64 = 15;

/// Pure headless P2P Arena session (zero-Bevy, `wasm32`-compatible).
///
/// Owns both the deterministic [`ArenaSim`] and the WebRTC [`NetRoomClient`], managing
/// room lifecycle, authoritative `Hello` / `RoomStateSync` convergence (guaranteeing
/// identical `color_index` and state across all peers without mirrored colors), live
/// input heartbeats, RTS move orders, host migration, and periodic SHA-256 hash checks.
pub struct ArenaNetSession {
    sim: ArenaSim,
    prev_players: BTreeMap<PlayerId, PlayerCubeState>,
    local_player_id: Option<PlayerId>,
    net: Option<NetRoomClient>,
    room_id: String,
    signaling_url: String,
    synced_from_host: bool,
    sync_ok: bool,
    accumulator: f32,
    last_tick_ms: f32,
    net_heartbeat_timer: f32,
    last_sent_input: MoveInput,
    last_hash_check_tick: u64,
}

impl ArenaNetSession {
    /// Creates a new offline Solo session with a single local player cube spawned.
    pub fn new_solo(
        tick_rate_hz: u32,
        room_id: impl Into<String>,
        signaling_url: impl Into<String>,
    ) -> Self {
        let raw_room = room_id.into();
        let clean_room = if raw_room.trim().is_empty() {
            DEFAULT_ROOM_ID.to_string()
        } else {
            raw_room.trim().to_string()
        };
        let mut sim = ArenaSim::for_room(tick_rate_hz, &clean_room);
        sim.spawn_player(SOLO_PLAYER_ID);
        let prev_players = sim.players().clone();

        Self {
            sim,
            prev_players,
            local_player_id: Some(SOLO_PLAYER_ID),
            net: None,
            room_id: clean_room,
            signaling_url: signaling_url.into().trim().to_string(),
            synced_from_host: false,
            sync_ok: true,
            accumulator: 0.0,
            last_tick_ms: 0.0,
            net_heartbeat_timer: 0.0,
            last_sent_input: MoveInput::default(),
            last_hash_check_tick: 0,
        }
    }

    /// Connects to a WebRTC P2P room over the given Matchbox signaling URL.
    pub fn join_room(&mut self, room_id: impl Into<String>, signaling_url: impl Into<String>) {
        let raw_room = room_id.into();
        let clean_room = if raw_room.trim().is_empty() {
            DEFAULT_ROOM_ID.to_string()
        } else {
            raw_room.trim().to_string()
        };
        let raw_sig = signaling_url.into();
        let clean_sig = if raw_sig.trim().is_empty() {
            self.signaling_url.clone()
        } else {
            raw_sig.trim().to_string()
        };

        self.room_id = clean_room.clone();
        self.signaling_url = clean_sig.clone();
        self.sim = ArenaSim::for_room(self.sim.tick_rate_hz, &clean_room);
        self.prev_players.clear();
        self.local_player_id = None;
        self.synced_from_host = false;
        self.sync_ok = true;
        self.accumulator = 0.0;
        self.last_tick_ms = 0.0;
        self.net_heartbeat_timer = 0.0;
        self.last_sent_input = MoveInput::default();
        self.last_hash_check_tick = 0;
        self.net = Some(NetRoomClient::connect(&clean_sig, &clean_room));
    }

    /// Cleanly leaves the current P2P room and returns to offline Solo mode.
    pub fn leave_room(&mut self) {
        if let (Some(net), Some(local_id)) = (self.net.as_mut(), self.local_player_id) {
            net.broadcast(&NetMessage::PlayerLeft {
                player_id: local_id,
            });
        }
        self.net = None;
        self.sim = ArenaSim::for_room(self.sim.tick_rate_hz, &self.room_id);
        self.sim.spawn_player(SOLO_PLAYER_ID);
        self.prev_players = self.sim.players().clone();
        self.local_player_id = Some(SOLO_PLAYER_ID);
        self.synced_from_host = false;
        self.sync_ok = true;
        self.accumulator = 0.0;
        self.last_tick_ms = 0.0;
        self.net_heartbeat_timer = 0.0;
        self.last_sent_input = MoveInput::default();
        self.last_hash_check_tick = 0;
    }

    /// Updates the simulation tick rate (Hz) and resets the fixed-step accumulator.
    pub fn set_tick_rate(&mut self, tick_rate_hz: u32) {
        self.sim.set_tick_rate(tick_rate_hz);
        self.accumulator = 0.0;
    }

    /// Polls WebRTC peer lifecycle and message events.
    ///
    /// Returns `true` if any state- or roster-changing network event was processed
    /// (useful for triggering immediate HUD telemetry refresh).
    pub fn poll_network(&mut self) -> bool {
        self.poll_network_observed().0
    }

    /// Polls WebRTC peer lifecycle and message events, returning both the significant-change
    /// flag and a structured list of observed [`SessionEvent`]s.
    pub fn poll_network_observed(&mut self) -> (bool, Vec<SessionEvent>) {
        let prev_host = self.host_player_id();
        let events = {
            let Some(net) = self.net.as_mut() else {
                return (false, Vec::new());
            };
            net.poll()
        };

        let mut significant_change = false;
        let mut observed = Vec::new();

        for event in events {
            match event {
                NetEvent::LocalAssigned { local_id } => {
                    self.local_player_id = Some(local_id);
                    self.sim.spawn_player(local_id);
                    self.prev_players = self.sim.players().clone();
                    let hello = self.make_hello(local_id);
                    let local_peer = self.local_peer_id();
                    if let Some(net) = self.net.as_mut() {
                        net.broadcast(&hello);
                    }
                    observed.push(SessionEvent::LocalAssigned {
                        peer_id: local_peer,
                        player_id: local_id,
                    });
                    significant_change = true;
                }
                NetEvent::PeerConnected { peer_id, player_id } => {
                    self.sim.spawn_player(player_id);
                    if let Some(local_id) = self.local_player_id {
                        let hello = self.make_hello(local_id);
                        if let Some(net) = self.net.as_mut() {
                            net.send_to(peer_id, &hello);
                        }
                    }
                    observed.push(SessionEvent::PeerConnected { peer_id, player_id });
                    significant_change = true;
                }
                NetEvent::PeerDisconnected { peer_id, player_id } => {
                    self.sim.remove_player(player_id);
                    self.prev_players.remove(&player_id);
                    observed.push(SessionEvent::PeerDisconnected { peer_id, player_id });
                    significant_change = true;
                }
                NetEvent::MessageReceived {
                    from_peer,
                    from_player,
                    message,
                } => match message {
                    NetMessage::Hello {
                        player_id,
                        tick: remote_tick,
                        has_active_room: remote_active,
                    } => {
                        let authoritative =
                            self.should_send_sync_on_hello(player_id, remote_tick, remote_active);

                        if authoritative {
                            self.sim.spawn_player(player_id);
                            let snapshot = self.sim.to_snapshot();
                            let snap_tick = snapshot.tick;
                            let player_count = snapshot.players.len();
                            if let Some(net) = self.net.as_mut() {
                                net.broadcast(&NetMessage::RoomStateSync { snapshot });
                            }
                            observed.push(SessionEvent::RoomStateSyncSent {
                                target_player: player_id,
                                tick: snap_tick,
                                player_count,
                            });
                        } else {
                            // Ensure peer is visible even before the authoritative snapshot arrives
                            self.sim.spawn_player(player_id);
                        }
                        significant_change = true;
                    }
                    NetMessage::RoomStateSync { snapshot } => {
                        if self.should_apply_sync(from_player, &snapshot) {
                            let prev_local_tick = self.sim.tick;
                            let snapshot_tick = snapshot.tick;
                            self.sim.apply_snapshot(&snapshot);
                            self.synced_from_host = true;

                            if let Some(local_id) = self.local_player_id {
                                let just_added = self.sim.player(local_id).is_none();
                                self.sim.spawn_player(local_id);
                                if just_added
                                    && let Some(p) = self.sim.player(local_id).cloned()
                                {
                                    let tick = self.sim.tick;
                                    if let Some(net) = self.net.as_mut() {
                                        net.broadcast(&NetMessage::PlayerInput {
                                            player_id: local_id,
                                            tick,
                                            input: p.input,
                                            position: p.position,
                                            velocity: p.velocity,
                                            yaw: p.yaw,
                                        });
                                    }
                                }
                            }
                            self.prev_players = self.sim.players().clone();
                            observed.push(SessionEvent::RoomStateSyncApplied {
                                from_player,
                                snapshot_tick,
                                prev_local_tick,
                                player_count: self.sim.player_count(),
                            });
                            significant_change = true;
                        }
                    }
                    NetMessage::PlayerInput {
                        player_id,
                        input,
                        position,
                        velocity,
                        yaw,
                        ..
                    } => {
                        if Some(player_id) != self.local_player_id {
                            self.sim.apply_remote_input_update(
                                player_id, input, position, velocity, yaw,
                            );
                        }
                    }
                    NetMessage::MoveOrder { player_id, target } => {
                        self.sim.set_player_input(
                            player_id,
                            MoveInput {
                                world_relative: true,
                                ..MoveInput::default()
                            },
                        );
                        self.sim.set_move_target(player_id, target[0], target[1]);
                        observed.push(SessionEvent::MoveOrderReceived {
                            from_player,
                            player_id,
                            target,
                        });
                    }
                    NetMessage::PlayerLeft { player_id } => {
                        if Some(player_id) != self.local_player_id {
                            self.sim.remove_player(player_id);
                            self.prev_players.remove(&player_id);
                            if let Some(net) = self.net.as_mut() {
                                net.forget_peer(from_peer);
                            }
                            observed.push(SessionEvent::PlayerLeftReceived { player_id });
                            significant_change = true;
                        }
                    }
                    NetMessage::StateHashCheck { tick, state_hash } => {
                        let local_tick = self.sim.tick;
                        let matched_tick =
                            tick == local_tick && Some(from_player) != self.local_player_id;
                        let (local_hash_if_matched, hashes_equal) = if matched_tick {
                            let local_hash = self.sim.state_hash_hex();
                            let eq = state_hash == local_hash;
                            self.sync_ok = eq;
                            (Some(local_hash), Some(eq))
                        } else {
                            (None, None)
                        };
                        observed.push(SessionEvent::StateHashCheckReceived {
                            from_player,
                            remote_tick: tick,
                            local_tick,
                            remote_hash: state_hash,
                            local_hash_if_matched,
                            matched_tick,
                            hashes_equal,
                        });
                    }
                },
                NetEvent::Error(err) => {
                    observed.push(SessionEvent::NetError(err));
                    significant_change = true;
                }
            }
        }

        let new_host = self.host_player_id();
        if new_host != prev_host {
            observed.push(SessionEvent::HostChanged {
                previous: prev_host,
                current: new_host,
            });
        }

        (significant_change, observed)
    }

    /// Sets the local player's movement input and broadcasts updates on change or periodic heartbeat.
    pub fn set_local_input(&mut self, input: MoveInput, dt_secs: f32) {
        let Some(local_id) = self.local_player_id else {
            return;
        };

        self.sim.set_player_input(local_id, input);

        self.net_heartbeat_timer += dt_secs.max(0.0);
        let input_changed = input != self.last_sent_input;
        let heartbeat_due = self.net_heartbeat_timer >= NET_INPUT_HEARTBEAT_SECS;

        if (input_changed || heartbeat_due)
            && let Some(p) = self.sim.player(local_id).cloned()
        {
            let tick = self.sim.tick;
            let has_peers = self.net.as_ref().is_some_and(|n| n.peer_count() > 0);
            if has_peers {
                self.last_sent_input = input;
                self.net_heartbeat_timer = 0.0;
                if let Some(net) = self.net.as_mut() {
                    net.broadcast(&NetMessage::PlayerInput {
                        player_id: local_id,
                        tick,
                        input,
                        position: p.position,
                        velocity: p.velocity,
                        yaw: p.yaw,
                    });
                }
            }
        }
    }

    /// Issues an RTS click-to-move order for the local player and replicates it to all peers.
    pub fn issue_local_move_order(&mut self, x: f32, z: f32) {
        let Some(local_id) = self.local_player_id else {
            return;
        };

        let zero_input = MoveInput {
            world_relative: true,
            ..MoveInput::default()
        };
        self.sim.set_player_input(local_id, zero_input);
        self.sim.set_move_target(local_id, x, z);
        self.last_sent_input = zero_input;

        if let Some(net) = self.net.as_mut()
            && net.peer_count() > 0
        {
            net.broadcast(&NetMessage::MoveOrder {
                player_id: local_id,
                target: [x, z],
            });
        }
    }

    /// Advances the arena simulation by one fixed tick and broadcasts periodic host SHA-256 checks.
    pub fn step_tick(&mut self) {
        let _ = self.step_tick_observed();
    }

    /// Advances the arena simulation by one fixed tick and returns an observed
    /// `SessionEvent::StateHashCheckSent` if this peer broadcast a periodic hash check.
    pub fn step_tick_observed(&mut self) -> Option<SessionEvent> {
        self.prev_players = self.sim.players().clone();
        self.sim.step();

        if self.sim.tick >= self.last_hash_check_tick + HASH_CHECK_TICK_INTERVAL {
            self.last_hash_check_tick = self.sim.tick;
            let tick = self.sim.tick;
            let state_hash = self.sim.state_hash_hex();
            if let Some(net) = self.net.as_mut()
                && net.is_host()
                && net.peer_count() > 0
            {
                net.broadcast(&NetMessage::StateHashCheck {
                    tick,
                    state_hash: state_hash.clone(),
                });
                return Some(SessionEvent::StateHashCheckSent { tick, state_hash });
            }
        }
        None
    }

    /// Advances the fixed-timestep accumulator by `raw_dt` (clamped to `max_frame_dt`).
    ///
    /// Returns `(interpolation_alpha, last_tick_ms)`.
    pub fn step_fixed(&mut self, raw_dt: f32, max_frame_dt: f32) -> (f32, f32) {
        self.step_fixed_observed(raw_dt, max_frame_dt, |_, _| {})
    }

    /// Advances the fixed-timestep accumulator by `raw_dt`, invoking `on_tick` immediately
    /// after **every** fixed step (including multiple steps in a single frame).
    pub fn step_fixed_observed(
        &mut self,
        raw_dt: f32,
        max_frame_dt: f32,
        mut on_tick: impl FnMut(&Self, Option<SessionEvent>),
    ) -> (f32, f32) {
        let fixed_dt = self.sim.dt;
        self.accumulator += raw_dt.clamp(0.0, max_frame_dt.max(0.0));
        while self.accumulator >= fixed_dt {
            #[cfg(not(target_arch = "wasm32"))]
            let t0 = std::time::Instant::now();

            let ev = self.step_tick_observed();

            #[cfg(not(target_arch = "wasm32"))]
            {
                self.last_tick_ms = t0.elapsed().as_secs_f32() * 1000.0;
            }

            on_tick(self, ev);

            self.accumulator -= fixed_dt;
        }
        (self.alpha(), self.last_tick_ms)
    }

    pub fn sim(&self) -> &ArenaSim {
        &self.sim
    }

    pub fn prev_players(&self) -> &BTreeMap<PlayerId, PlayerCubeState> {
        &self.prev_players
    }

    pub fn local_peer_id(&self) -> Option<PeerId> {
        self.net.as_ref().and_then(NetRoomClient::local_peer_id)
    }

    pub fn local_player_id(&self) -> Option<PlayerId> {
        self.local_player_id
    }

    pub fn connected_peers(&self) -> Vec<(PeerId, PlayerId)> {
        self.net
            .as_ref()
            .map(|n| {
                n.connected_peers()
                    .iter()
                    .map(|(&peer, &player)| (peer, player))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn traffic_stats(&self) -> Option<&NetTrafficStats> {
        self.net.as_ref().map(NetRoomClient::traffic_stats)
    }

    pub fn host_player_id(&self) -> Option<PlayerId> {
        self.net
            .as_ref()
            .and_then(NetRoomClient::host_player_id)
            .or(self.local_player_id)
    }

    pub fn is_host(&self) -> bool {
        self.net.as_ref().map(NetRoomClient::is_host).unwrap_or(true)
    }

    pub fn peer_count(&self) -> usize {
        self.net
            .as_ref()
            .map(NetRoomClient::peer_count)
            .unwrap_or(0)
    }

    pub fn net_state(&self) -> NetConnectionState {
        self.net
            .as_ref()
            .map(NetRoomClient::state)
            .unwrap_or(NetConnectionState::Solo)
    }

    pub fn net_error(&self) -> Option<&str> {
        self.net.as_ref().and_then(NetRoomClient::last_error)
    }

    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    pub fn signaling_url(&self) -> &str {
        &self.signaling_url
    }

    pub fn sync_ok(&self) -> bool {
        self.sync_ok
    }

    pub fn synced_from_host(&self) -> bool {
        self.synced_from_host
    }

    pub fn players(&self) -> &BTreeMap<PlayerId, PlayerCubeState> {
        self.sim.players()
    }

    pub fn alpha(&self) -> f32 {
        (self.accumulator / self.sim.dt).clamp(0.0, 1.0)
    }

    fn make_hello(&self, local_id: PlayerId) -> NetMessage {
        NetMessage::Hello {
            player_id: local_id,
            tick: self.sim.tick,
            has_active_room: self.sim.tick >= ACTIVE_ROOM_MIN_TICKS || self.synced_from_host,
        }
    }

    fn is_established_host_excluding(&self, newcomer: PlayerId) -> bool {
        let Some(local_id) = self.local_player_id else {
            return false;
        };
        let lowest_existing = self
            .sim
            .players()
            .keys()
            .copied()
            .filter(|&id| id != newcomer)
            .min();
        lowest_existing == Some(local_id)
    }

    fn should_send_sync_on_hello(
        &self,
        remote_id: PlayerId,
        remote_tick: u64,
        remote_has_active_room: bool,
    ) -> bool {
        let Some(local_id) = self.local_player_id else {
            return false;
        };

        // Case 1: Late join-in-progress — we belong to an established active room.
        // The lowest existing PlayerId (excluding the newcomer) broadcasts the authoritative snapshot.
        if self.sim.tick > remote_tick.saturating_add(LATE_JOIN_TICK_GAP) {
            return self.is_established_host_excluding(remote_id);
        }

        // Case 2: We are the late joiner connecting into an older active room.
        if remote_tick > self.sim.tick.saturating_add(LATE_JOIN_TICK_GAP) {
            return false;
        }

        // Case 3: Both peers are already in an established room and we already synced from host.
        if remote_has_active_room
            && self.synced_from_host
            && self.sim.player(remote_id).is_some()
            && self.sim.tick >= ACTIVE_ROOM_MIN_TICKS
        {
            return false;
        }

        // Case 4: Simultaneous room startup — canonical host (smallest PlayerId) is authoritative.
        self.host_player_id() == Some(local_id) && self.is_established_host_excluding(remote_id)
    }

    fn should_apply_sync(&self, from_player: PlayerId, snapshot: &ArenaSnapshot) -> bool {
        let Some(local_id) = self.local_player_id else {
            return true;
        };
        if from_player == local_id {
            return false;
        }

        // Case 1: Sender belongs to an older active match -> we are catching up as a late joiner.
        if snapshot.tick > self.sim.tick.saturating_add(LATE_JOIN_TICK_GAP) {
            return true;
        }

        // Case 2: We are in an older active match -> ignore stale tick-0 snapshots from newcomers.
        if self.sim.tick > snapshot.tick.saturating_add(LATE_JOIN_TICK_GAP) {
            return false;
        }

        // Case 3: Sender is the canonical host (min PlayerId) -> always authoritative!
        // Ensures simultaneous-join color/pose consistency even if we already spawned locally.
        if self.host_player_id() == Some(from_player) {
            return true;
        }

        // Case 4: Late-join announcement from the pre-existing established host when the newcomer
        // happened to receive a smaller PlayerId than the established host.
        let host_included = self
            .host_player_id()
            .is_none_or(|hid| snapshot.players.iter().any(|p| p.id == hid));
        if from_player < local_id
            && host_included
            && snapshot.players.len() >= self.sim.player_count()
        {
            return true;
        }

        // Case 5: Initial sync fallback during partial mesh formation.
        !self.synced_from_host && snapshot.players.len() >= self.sim.player_count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sr2_protocol::DEFAULT_SIGNALING_URL;

    #[test]
    fn solo_session_steps_and_handles_move_orders() {
        let mut session = ArenaNetSession::new_solo(15, "solo-test", DEFAULT_SIGNALING_URL);
        assert_eq!(session.net_state(), NetConnectionState::Solo);
        assert_eq!(session.peer_count(), 0);
        assert!(session.is_host());
        assert_eq!(session.local_player_id(), Some(SOLO_PLAYER_ID));
        assert_eq!(session.players().len(), 1);

        session.issue_local_move_order(5.0, -4.0);
        for _ in 0..45 {
            session.step_tick();
        }
        assert_eq!(session.sim().tick, 45);
        let p = session.players().get(&SOLO_PLAYER_ID).unwrap();
        let dx = p.position[0] - 5.0;
        let dz = p.position[2] - (-4.0);
        let dist = (dx * dx + dz * dz).sqrt();
        assert!(dist < 0.6, "expected solo cube near target, dist={dist}");
    }

    #[test]
    fn step_fixed_advances_accumulator_and_alpha() {
        let mut session = ArenaNetSession::new_solo(15, "fixed-test", DEFAULT_SIGNALING_URL);
        let (alpha, _) = session.step_fixed(0.033, 0.1);
        assert_eq!(session.sim().tick, 0);
        assert!(alpha > 0.45 && alpha < 0.55, "alpha={alpha}");

        let (alpha2, _) = session.step_fixed(0.05, 0.1);
        assert_eq!(session.sim().tick, 1);
        assert!(alpha2 >= 0.0 && alpha2 <= 1.0);
    }
}
