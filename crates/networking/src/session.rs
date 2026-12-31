#[cfg(any(test, feature = "test-hooks"))]
use std::collections::VecDeque;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
#[cfg(any(test, feature = "test-hooks"))]
use std::time::Instant;

use sr2_protocol::session::{
    Capabilities, Command, GameEvent, GameSession, Progress, SessionError, SessionState, SyncMode,
};
use sr2_protocol::{
    ArenaSnapshot, DEFAULT_ROOM_ID, MoveInput, NetConnectionState, NetMessage, PlayerCubeState,
    PlayerId, SignalingStatus, SyncDiagnostics, SyncStatus,
};
use sr2_simulation::ArenaSim;

use crate::{NetEvent, NetRoomClient, NetTrafficStats, PeerId};

#[cfg(any(test, feature = "test-hooks"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReferenceAppImpairmentStats {
    pub packets_seen: u64,
    pub packets_dropped: u64,
    pub packets_delayed: u64,
}

#[cfg(any(test, feature = "test-hooks"))]
struct ReferenceAppImpairment {
    rng_state: u64,
    one_way_delay_ms: u32,
    jitter_ms: u32,
    loss_percent_x100: u32,
    delayed: VecDeque<(Instant, NetEvent)>,
    stats: ReferenceAppImpairmentStats,
}

#[cfg(any(test, feature = "test-hooks"))]
impl ReferenceAppImpairment {
    fn next_u64(&mut self) -> u64 {
        self.rng_state = self.rng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.rng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn filter(&mut self, incoming: Vec<NetEvent>) -> Vec<NetEvent> {
        let now = Instant::now();
        let mut out = Vec::with_capacity(incoming.len());
        let mut still_delayed = VecDeque::new();
        while let Some((release_at, ev)) = self.delayed.pop_front() {
            if now >= release_at {
                out.push(ev);
            } else {
                still_delayed.push_back((release_at, ev));
            }
        }
        self.delayed = still_delayed;

        for ev in incoming {
            let impairable = matches!(
                &ev,
                NetEvent::MessageReceived {
                    message: NetMessage::PlayerInput { .. }
                        | NetMessage::MoveOrder { .. }
                        | NetMessage::StateHashCheck { .. },
                    ..
                }
            );
            if !impairable {
                out.push(ev);
                continue;
            }
            self.stats.packets_seen += 1;
            if self.loss_percent_x100 > 0 {
                let roll = (self.next_u64() % 10_000) as u32;
                if roll < self.loss_percent_x100 {
                    self.stats.packets_dropped += 1;
                    continue;
                }
            }
            let delay_ms = if self.one_way_delay_ms > 0 || self.jitter_ms > 0 {
                let jitter = if self.jitter_ms > 0 {
                    let span = i64::from(self.jitter_ms) * 2 + 1;
                    (self.next_u64() % (span as u64)) as i64 - i64::from(self.jitter_ms)
                } else {
                    0
                };
                (i64::from(self.one_way_delay_ms) + jitter).max(0) as u64
            } else {
                0
            };
            if delay_ms > 0 {
                self.stats.packets_delayed += 1;
                self.delayed.push_back((now + Duration::from_millis(delay_ms), ev));
            } else {
                out.push(ev);
            }
        }
        out
    }
}

/// Deterministic local player ID used while running offline in Solo mode.
pub const SOLO_PLAYER_ID: PlayerId = 0x5010_0001;
const NET_INPUT_HEARTBEAT_SECS: f32 = 0.14;
/// Interval (in simulation ticks) at which the host broadcasts `StateHashCheck` (2.0 s at 15 Hz).
pub const HASH_CHECK_TICK_INTERVAL: u64 = 30;
/// Bounded local post-step canonical hash history depth (240 ticks = 16.0 s at 15 Hz).
///
/// Covers 8 host check intervals and absorbs clock skew plus high-latency network profiles
/// (e.g. `extreme`: 300 ± 100 ms one-way) while bounding memory strictly.
pub const HASH_HISTORY_CAPACITY: usize = 240;
/// Maximum number of queued early (future-tick) `StateHashCheck` messages retained.
pub const PENDING_HASH_CHECK_CAPACITY: usize = 64;
/// Maximum ticks ahead of local `sim.tick` accepted into the pending early-check queue (12 s at 15 Hz).
pub const PENDING_CHECK_MAX_FUTURE_TICKS: u64 = 180;
/// Local tick budget before an unreached queued future check is expired (6 s at 15 Hz).
pub const PENDING_CHECK_EXPIRY_TICKS: u64 = 90;
/// Ticks without a fresh matched host check before `Synced` / `Diverged` / `Recovering`
/// transitions to `Stale` (3 missed host check intervals = 6.0 s at 15 Hz).
pub const SYNC_STALE_AFTER_TICKS: u64 = 90;
/// Tick lead indicating an already-active match (join-in-progress) rather than simultaneous startup.
const LATE_JOIN_TICK_GAP: u64 = 12;
/// Minimum ticks elapsed in a room before advertising `has_active_room = true` in `Hello`.
const ACTIVE_ROOM_MIN_TICKS: u64 = 15;

/// Exact classification of how an incoming or deferred `StateHashCheck` was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashCheckResolution {
    MatchedEqual,
    MatchedDiverged,
    QueuedEarly,
    Duplicate,
    ExpiredOutOfWindow,
    IgnoredWrongHost,
    IgnoredStaleEpoch,
    IgnoredSelf,
}

#[derive(Debug, Clone)]
struct LocalHashEntry {
    state_hash: String,
    expected_host: Option<PlayerId>,
    epoch: u64,
}

#[derive(Debug, Clone)]
struct PendingHashCheck {
    from_player: PlayerId,
    remote_tick: u64,
    remote_hash: String,
    received_at_local_tick: u64,
    epoch: u64,
}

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
        resolution: HashCheckResolution,
        status_after: SyncStatus,
    },
    /// Emitted when a previously queued early `StateHashCheck` resolves (or expires) on a later tick.
    StateHashCheckResolved {
        from_player: PlayerId,
        remote_tick: u64,
        local_tick: u64,
        remote_hash: String,
        local_hash_if_matched: Option<String>,
        resolution: HashCheckResolution,
        status_after: SyncStatus,
    },
    HostChanged {
        previous: Option<PlayerId>,
        current: Option<PlayerId>,
    },
    SignalingStatusChanged {
        status: SignalingStatus,
        error: Option<String>,
    },
    NetError(String),
}

/// Pure headless P2P Arena session (zero-Bevy, `wasm32`-compatible).
///
/// Owns both the deterministic [`ArenaSim`] and the WebRTC [`NetRoomClient`], managing
/// room lifecycle, authoritative `Hello` / `RoomStateSync` convergence (guaranteeing
/// identical `color_index` and state across all peers without mirrored colors), live
/// input heartbeats, RTS move orders, host migration, and bounded-history SHA-256 checks.
///
/// ### State-Hash Diagnostic FSM (`SyncStatus`)
/// - `Unknown`: initial state, Solo mode, or current Host role (the host broadcasts checks and
///   never fabricates a `Synced` status without incoming verification).
/// - `Recovering`: non-host peer waiting for its first valid check in a new epoch (after
///   `RoomStateSync` or host migration).
/// - `Synced`: latest valid check from the epoch's host matched our saved post-step canonical hash.
/// - `Diverged`: latest valid check from the epoch's host disagreed with our saved post-step hash.
/// - `Stale`: non-host peer with active peers whose last matched check (or recovery start) is older
///   than [`SYNC_STALE_AFTER_TICKS`].
pub struct ArenaNetSession {
    sim: ArenaSim,
    prev_players: BTreeMap<PlayerId, PlayerCubeState>,
    local_player_id: Option<PlayerId>,
    net: Option<NetRoomClient>,
    room_id: String,
    signaling_url: String,
    synced_from_host: bool,
    sync_status: SyncStatus,
    sync_epoch: u64,
    epoch_start_local_tick: u64,
    last_checked_tick: Option<u64>,
    last_match_tick: Option<u64>,
    last_check_local_tick: Option<u64>,
    hash_history: BTreeMap<u64, LocalHashEntry>,
    pending_hash_checks: BTreeMap<(PlayerId, u64), PendingHashCheck>,
    matched_check_keys: BTreeSet<(PlayerId, u64)>,
    departed_peers: BTreeSet<PeerId>,
    departed_players: BTreeSet<PlayerId>,
    checks_sent: u64,
    checks_received: u64,
    checks_matched: u64,
    checks_equal: u64,
    checks_mismatched: u64,
    checks_duplicated: u64,
    checks_expired: u64,
    checks_ignored_wrong_host: u64,
    checks_ignored_stale_epoch: u64,
    accumulator: f32,
    last_tick_ms: f32,
    net_heartbeat_timer: f32,
    last_sent_input: MoveInput,
    last_hash_check_tick: u64,
    cached_snapshot: ArenaSnapshot,
    pending_game_events: Vec<GameEvent>,
    contract_idle: bool,
    #[cfg(any(test, feature = "test-hooks"))]
    test_impairment: Option<ReferenceAppImpairment>,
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
        let cached_snapshot = sim.to_snapshot();

        Self {
            sim,
            prev_players,
            local_player_id: Some(SOLO_PLAYER_ID),
            net: None,
            room_id: clean_room,
            signaling_url: signaling_url.into().trim().to_string(),
            synced_from_host: false,
            sync_status: SyncStatus::Unknown,
            sync_epoch: 0,
            epoch_start_local_tick: 0,
            last_checked_tick: None,
            last_match_tick: None,
            last_check_local_tick: None,
            hash_history: BTreeMap::new(),
            pending_hash_checks: BTreeMap::new(),
            matched_check_keys: BTreeSet::new(),
            departed_peers: BTreeSet::new(),
            departed_players: BTreeSet::new(),
            checks_sent: 0,
            checks_received: 0,
            checks_matched: 0,
            checks_equal: 0,
            checks_mismatched: 0,
            checks_duplicated: 0,
            checks_expired: 0,
            checks_ignored_wrong_host: 0,
            checks_ignored_stale_epoch: 0,
            accumulator: 0.0,
            last_tick_ms: 0.0,
            net_heartbeat_timer: 0.0,
            last_sent_input: MoveInput::default(),
            last_hash_check_tick: 0,
            cached_snapshot,
            pending_game_events: Vec::new(),
            contract_idle: false,
            #[cfg(any(test, feature = "test-hooks"))]
            test_impairment: None,
        }
    }

    fn reset_sync_state_for_session(&mut self) {
        self.sync_epoch = self.sync_epoch.wrapping_add(1);
        self.sync_status = SyncStatus::Unknown;
        self.epoch_start_local_tick = self.sim.tick;
        self.last_checked_tick = None;
        self.last_match_tick = None;
        self.last_check_local_tick = None;
        self.hash_history.clear();
        self.pending_hash_checks.clear();
        self.matched_check_keys.clear();
        self.departed_peers.clear();
        self.departed_players.clear();
        self.checks_sent = 0;
        self.checks_received = 0;
        self.checks_matched = 0;
        self.checks_equal = 0;
        self.checks_mismatched = 0;
        self.checks_duplicated = 0;
        self.checks_expired = 0;
        self.checks_ignored_wrong_host = 0;
        self.checks_ignored_stale_epoch = 0;
        self.last_hash_check_tick = self.sim.tick;
    }

    /// Advances the diagnostic epoch on `RoomStateSync` or host migration without wiping
    /// cumulative session counters, invalidating stale pending checks and clearing prior-epoch
    /// check metadata so old host ticks never leak into the new epoch.
    fn begin_new_sync_epoch(&mut self, clear_history: bool) {
        self.sync_epoch = self.sync_epoch.wrapping_add(1);
        self.epoch_start_local_tick = self.sim.tick;
        self.last_checked_tick = None;
        self.last_match_tick = None;
        self.last_check_local_tick = None;
        if !self.pending_hash_checks.is_empty() {
            self.checks_ignored_stale_epoch += self.pending_hash_checks.len() as u64;
            self.pending_hash_checks.clear();
        }
        self.matched_check_keys.clear();
        if clear_history {
            self.hash_history.clear();
            self.last_hash_check_tick = self.sim.tick;
        }
        if self.net.is_none() || self.is_host() || self.peer_count() == 0 {
            self.sync_status = SyncStatus::Unknown;
        } else {
            self.sync_status = SyncStatus::Recovering;
        }
    }

    fn record_local_hash(&mut self, tick: u64, state_hash: String) {
        let entry = LocalHashEntry {
            state_hash,
            expected_host: self.host_player_id(),
            epoch: self.sync_epoch,
        };
        self.hash_history.insert(tick, entry);
        while self.hash_history.len() > HASH_HISTORY_CAPACITY {
            if let Some(&oldest) = self.hash_history.keys().next() {
                self.hash_history.remove(&oldest);
            } else {
                break;
            }
        }
        // Keep matched_check_keys bounded to the active history window as well.
        if let Some(&oldest_tick) = self.hash_history.keys().next() {
            self.matched_check_keys
                .retain(|&(_, t)| t >= oldest_tick);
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
        self.accumulator = 0.0;
        self.last_tick_ms = 0.0;
        self.net_heartbeat_timer = 0.0;
        self.last_sent_input = MoveInput::default();
        self.pending_game_events.clear();
        self.contract_idle = false;
        self.cached_snapshot = self.sim.to_snapshot();
        self.net = Some(NetRoomClient::connect(&clean_sig, &clean_room));
        self.reset_sync_state_for_session();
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
        self.accumulator = 0.0;
        self.last_tick_ms = 0.0;
        self.net_heartbeat_timer = 0.0;
        self.last_sent_input = MoveInput::default();
        self.pending_game_events.clear();
        self.contract_idle = false;
        self.cached_snapshot = self.sim.to_snapshot();
        self.reset_sync_state_for_session();
    }

    /// Updates the signaling URL used for future room joins.
    pub fn set_signaling_url(&mut self, signaling_url: impl Into<String>) {
        let trimmed = signaling_url.into().trim().to_string();
        if !trimmed.is_empty() {
            self.signaling_url = trimmed;
        }
    }

    /// Last measured simulation step time in milliseconds.
    pub fn last_tick_ms(&self) -> f32 {
        self.last_tick_ms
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
        // Capture elected host BEFORE `net.poll()` mutates `connected_peers`, so `PeerDisconnected`
        // (e.g., host crash / SIGKILL) reliably triggers `HostChanged` and a fresh sync epoch.
        let prev_host = self.host_player_id();
        let events = {
            let Some(net) = self.net.as_mut() else {
                return (false, Vec::new());
            };
            net.poll()
        };
        #[cfg(any(test, feature = "test-hooks"))]
        let events = if let Some(imp) = self.test_impairment.as_mut() {
            imp.filter(events)
        } else {
            events
        };
        let res = self.apply_net_events(prev_host, events);
        self.cached_snapshot = self.sim.to_snapshot();
        res
    }

    fn apply_net_events(
        &mut self,
        prev_host: Option<PlayerId>,
        events: Vec<NetEvent>,
    ) -> (bool, Vec<SessionEvent>) {
        let mut significant_change = false;
        let mut observed = Vec::new();
        let mut sync_applied_this_poll = false;

        for event in events {
            match event {
                NetEvent::LocalAssigned { local_id } => {
                    self.local_player_id = Some(local_id);
                    self.departed_players.remove(&local_id);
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
                    self.departed_peers.remove(&peer_id);
                    self.departed_players.remove(&player_id);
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
                    self.departed_peers.insert(peer_id);
                    self.departed_players.insert(player_id);
                    self.sim.remove_player(player_id);
                    self.prev_players.remove(&player_id);
                    observed.push(SessionEvent::PeerDisconnected { peer_id, player_id });
                    significant_change = true;
                }
                NetEvent::MessageReceived {
                    from_peer,
                    from_player,
                    message,
                } => {
                    if self.departed_peers.contains(&from_peer)
                        || self.departed_players.contains(&from_player)
                    {
                        // Drop stale in-flight messages drained after PeerDisconnected / PlayerLeft
                        // so a departed peer cannot be resurrected in ArenaSim.
                        continue;
                    }
                    match message {
                    NetMessage::Hello {
                        player_id,
                        tick: remote_tick,
                        has_active_room: remote_active,
                    } => {
                        if self.departed_players.contains(&player_id) {
                            continue;
                        }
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
                            // Prune any already-departed players that were still present in an
                            // in-flight snapshot sent right before they disconnected.
                            let departed: Vec<PlayerId> =
                                self.departed_players.iter().copied().collect();
                            for departed_id in departed {
                                if Some(departed_id) != self.local_player_id {
                                    self.sim.remove_player(departed_id);
                                }
                            }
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

                            // Snapshot replaced local simulation state: start a fresh diagnostic
                            // epoch and seed history with the post-sync state at `sim.tick`.
                            self.begin_new_sync_epoch(true);
                            let synced_hash = self.sim.state_hash_hex();
                            self.record_local_hash(self.sim.tick, synced_hash);
                            sync_applied_this_poll = true;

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
                        if Some(player_id) != self.local_player_id
                            && !self.departed_players.contains(&player_id)
                        {
                            self.sim.apply_remote_input_update(
                                player_id, input, position, velocity, yaw,
                            );
                        }
                    }
                    NetMessage::MoveOrder { player_id, target } => {
                        if !self.departed_players.contains(&player_id) {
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
                    }
                    NetMessage::PlayerLeft { player_id } => {
                        if Some(player_id) != self.local_player_id {
                            self.departed_peers.insert(from_peer);
                            self.departed_players.insert(player_id);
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
                        let ev = self.process_incoming_hash_check(from_player, tick, state_hash);
                        observed.push(ev);
                    }
                }
                }
                NetEvent::SignalingStatusChanged { status, error } => {
                    observed.push(SessionEvent::SignalingStatusChanged { status, error });
                }
                NetEvent::Error(err) => {
                    observed.push(SessionEvent::NetError(err));
                    significant_change = true;
                }
            }
        }

        let new_host = self.host_player_id();
        if new_host != prev_host {
            // Host election changed (initial join or migration): start a new diagnostic epoch
            // unless `RoomStateSync` already opened one during this poll cycle.
            if prev_host.is_some() && !sync_applied_this_poll {
                self.begin_new_sync_epoch(false);
                if self.is_host() {
                    self.last_hash_check_tick = self.sim.tick;
                }
            } else if self.is_host() {
                self.sync_status = SyncStatus::Unknown;
            }
            observed.push(SessionEvent::HostChanged {
                previous: prev_host,
                current: new_host,
            });
        }

        (significant_change, observed)
    }

    fn process_incoming_hash_check(
        &mut self,
        from_player: PlayerId,
        remote_tick: u64,
        remote_hash: String,
    ) -> SessionEvent {
        let local_tick = self.sim.tick;
        self.checks_received += 1;

        if Some(from_player) == self.local_player_id {
            return SessionEvent::StateHashCheckReceived {
                from_player,
                remote_tick,
                local_tick,
                remote_hash,
                local_hash_if_matched: None,
                resolution: HashCheckResolution::IgnoredSelf,
                status_after: self.sync_status,
            };
        }

        if self.matched_check_keys.contains(&(from_player, remote_tick)) {
            self.checks_duplicated += 1;
            return SessionEvent::StateHashCheckReceived {
                from_player,
                remote_tick,
                local_tick,
                remote_hash,
                local_hash_if_matched: None,
                resolution: HashCheckResolution::Duplicate,
                status_after: self.sync_status,
            };
        }

        if let Some(entry) = self.hash_history.get(&remote_tick).cloned() {
            if entry.epoch != self.sync_epoch {
                self.checks_ignored_stale_epoch += 1;
                return SessionEvent::StateHashCheckReceived {
                    from_player,
                    remote_tick,
                    local_tick,
                    remote_hash,
                    local_hash_if_matched: None,
                    resolution: HashCheckResolution::IgnoredStaleEpoch,
                    status_after: self.sync_status,
                };
            }
            if entry.expected_host != Some(from_player) {
                self.checks_ignored_wrong_host += 1;
                return SessionEvent::StateHashCheckReceived {
                    from_player,
                    remote_tick,
                    local_tick,
                    remote_hash,
                    local_hash_if_matched: None,
                    resolution: HashCheckResolution::IgnoredWrongHost,
                    status_after: self.sync_status,
                };
            }

            let resolution = self.apply_matched_hash_comparison(
                from_player,
                remote_tick,
                &remote_hash,
                &entry.state_hash,
            );
            return SessionEvent::StateHashCheckReceived {
                from_player,
                remote_tick,
                local_tick,
                remote_hash,
                local_hash_if_matched: Some(entry.state_hash),
                resolution,
                status_after: self.sync_status,
            };
        }

        // Check arrived early (host is ahead of local simulation tick): buffer until local tick catches up.
        if remote_tick > local_tick {
            if self.host_player_id() != Some(from_player) {
                self.checks_ignored_wrong_host += 1;
                return SessionEvent::StateHashCheckReceived {
                    from_player,
                    remote_tick,
                    local_tick,
                    remote_hash,
                    local_hash_if_matched: None,
                    resolution: HashCheckResolution::IgnoredWrongHost,
                    status_after: self.sync_status,
                };
            }
            if remote_tick > local_tick.saturating_add(PENDING_CHECK_MAX_FUTURE_TICKS) {
                self.checks_expired += 1;
                return SessionEvent::StateHashCheckReceived {
                    from_player,
                    remote_tick,
                    local_tick,
                    remote_hash,
                    local_hash_if_matched: None,
                    resolution: HashCheckResolution::ExpiredOutOfWindow,
                    status_after: self.sync_status,
                };
            }

            let key = (from_player, remote_tick);
            if self.pending_hash_checks.contains_key(&key) {
                self.checks_duplicated += 1;
                return SessionEvent::StateHashCheckReceived {
                    from_player,
                    remote_tick,
                    local_tick,
                    remote_hash,
                    local_hash_if_matched: None,
                    resolution: HashCheckResolution::Duplicate,
                    status_after: self.sync_status,
                };
            }

            while self.pending_hash_checks.len() >= PENDING_HASH_CHECK_CAPACITY {
                if let Some(&oldest_key) = self.pending_hash_checks.keys().next() {
                    self.pending_hash_checks.remove(&oldest_key);
                    self.checks_expired += 1;
                } else {
                    break;
                }
            }

            self.pending_hash_checks.insert(
                key,
                PendingHashCheck {
                    from_player,
                    remote_tick,
                    remote_hash: remote_hash.clone(),
                    received_at_local_tick: local_tick,
                    epoch: self.sync_epoch,
                },
            );
            return SessionEvent::StateHashCheckReceived {
                from_player,
                remote_tick,
                local_tick,
                remote_hash,
                local_hash_if_matched: None,
                resolution: HashCheckResolution::QueuedEarly,
                status_after: self.sync_status,
            };
        }

        // `remote_tick <= local_tick` but absent from history:
        // either fell out of the bounded history window or predates the current epoch/join.
        let oldest_history_tick = self.hash_history.keys().next().copied();
        let resolution = match oldest_history_tick {
            Some(oldest) if remote_tick < oldest => {
                self.checks_expired += 1;
                HashCheckResolution::ExpiredOutOfWindow
            }
            _ => {
                self.checks_ignored_stale_epoch += 1;
                HashCheckResolution::IgnoredStaleEpoch
            }
        };

        SessionEvent::StateHashCheckReceived {
            from_player,
            remote_tick,
            local_tick,
            remote_hash,
            local_hash_if_matched: None,
            resolution,
            status_after: self.sync_status,
        }
    }

    fn apply_matched_hash_comparison(
        &mut self,
        from_player: PlayerId,
        remote_tick: u64,
        remote_hash: &str,
        local_hash: &str,
    ) -> HashCheckResolution {
        self.matched_check_keys.insert((from_player, remote_tick));
        self.checks_matched += 1;

        let is_equal = remote_hash == local_hash;
        if is_equal {
            self.checks_equal += 1;
            if self.last_match_tick.is_none_or(|prev| remote_tick >= prev) {
                self.last_match_tick = Some(remote_tick);
            }
        } else {
            self.checks_mismatched += 1;
        }

        // Only advance `last_checked_tick` and update `sync_status` when this check is at least
        // as recent as the latest already-verified tick; never let an out-of-order older check
        // overwrite a newer verification result.
        let is_newest_checked = self
            .last_checked_tick
            .is_none_or(|prev| remote_tick >= prev);
        if is_newest_checked {
            self.last_checked_tick = Some(remote_tick);
            self.last_check_local_tick = Some(self.sim.tick);
            let verified_age = self.sim.tick.saturating_sub(remote_tick);
            if verified_age > SYNC_STALE_AFTER_TICKS {
                // The verified tick itself is already older than the staleness window:
                // record the comparison honestly, but do not present stale data as fresh `Synced`.
                self.sync_status = SyncStatus::Stale;
            } else if is_equal {
                self.sync_status = SyncStatus::Synced;
            } else {
                self.sync_status = SyncStatus::Diverged;
            }
        }

        if is_equal {
            HashCheckResolution::MatchedEqual
        } else {
            HashCheckResolution::MatchedDiverged
        }
    }

    fn drain_pending_checks_at_current_tick(&mut self) -> Vec<SessionEvent> {
        let local_tick = self.sim.tick;
        let oldest_history = self.hash_history.keys().next().copied();
        let mut resolved_events = Vec::new();

        let keys: Vec<(PlayerId, u64)> = self.pending_hash_checks.keys().copied().collect();
        for key in keys {
            let Some(pending) = self.pending_hash_checks.get(&key).cloned() else {
                continue;
            };

            if pending.epoch != self.sync_epoch {
                self.pending_hash_checks.remove(&key);
                self.checks_ignored_stale_epoch += 1;
                resolved_events.push(SessionEvent::StateHashCheckResolved {
                    from_player: pending.from_player,
                    remote_tick: pending.remote_tick,
                    local_tick,
                    remote_hash: pending.remote_hash,
                    local_hash_if_matched: None,
                    resolution: HashCheckResolution::IgnoredStaleEpoch,
                    status_after: self.sync_status,
                });
                continue;
            }

            if let Some(entry) = self.hash_history.get(&pending.remote_tick).cloned() {
                self.pending_hash_checks.remove(&key);
                if entry.epoch != self.sync_epoch {
                    self.checks_ignored_stale_epoch += 1;
                    resolved_events.push(SessionEvent::StateHashCheckResolved {
                        from_player: pending.from_player,
                        remote_tick: pending.remote_tick,
                        local_tick,
                        remote_hash: pending.remote_hash,
                        local_hash_if_matched: None,
                        resolution: HashCheckResolution::IgnoredStaleEpoch,
                        status_after: self.sync_status,
                    });
                } else if entry.expected_host != Some(pending.from_player) {
                    self.checks_ignored_wrong_host += 1;
                    resolved_events.push(SessionEvent::StateHashCheckResolved {
                        from_player: pending.from_player,
                        remote_tick: pending.remote_tick,
                        local_tick,
                        remote_hash: pending.remote_hash,
                        local_hash_if_matched: None,
                        resolution: HashCheckResolution::IgnoredWrongHost,
                        status_after: self.sync_status,
                    });
                } else if self
                    .matched_check_keys
                    .contains(&(pending.from_player, pending.remote_tick))
                {
                    self.checks_duplicated += 1;
                    resolved_events.push(SessionEvent::StateHashCheckResolved {
                        from_player: pending.from_player,
                        remote_tick: pending.remote_tick,
                        local_tick,
                        remote_hash: pending.remote_hash,
                        local_hash_if_matched: None,
                        resolution: HashCheckResolution::Duplicate,
                        status_after: self.sync_status,
                    });
                } else {
                    let resolution = self.apply_matched_hash_comparison(
                        pending.from_player,
                        pending.remote_tick,
                        &pending.remote_hash,
                        &entry.state_hash,
                    );
                    resolved_events.push(SessionEvent::StateHashCheckResolved {
                        from_player: pending.from_player,
                        remote_tick: pending.remote_tick,
                        local_tick,
                        remote_hash: pending.remote_hash,
                        local_hash_if_matched: Some(entry.state_hash),
                        resolution,
                        status_after: self.sync_status,
                    });
                }
                continue;
            }

            let expired_by_wait =
                local_tick > pending.received_at_local_tick.saturating_add(PENDING_CHECK_EXPIRY_TICKS);
            let expired_behind_window =
                oldest_history.is_some_and(|oldest| pending.remote_tick < oldest);
            if expired_by_wait || expired_behind_window {
                self.pending_hash_checks.remove(&key);
                self.checks_expired += 1;
                resolved_events.push(SessionEvent::StateHashCheckResolved {
                    from_player: pending.from_player,
                    remote_tick: pending.remote_tick,
                    local_tick,
                    remote_hash: pending.remote_hash,
                    local_hash_if_matched: None,
                    resolution: HashCheckResolution::ExpiredOutOfWindow,
                    status_after: self.sync_status,
                });
            }
        }

        resolved_events
    }

    fn update_sync_staleness(&mut self) {
        if self.net.is_none() || self.is_host() || self.peer_count() == 0 {
            self.sync_status = SyncStatus::Unknown;
            return;
        }

        let current_tick = self.sim.tick;
        match self.sync_status {
            SyncStatus::Synced | SyncStatus::Diverged => {
                // Measure staleness against the actual verified tick (`last_checked_tick`),
                // falling back to `last_check_local_tick` only if absent.
                let ref_tick = self.last_checked_tick.or(self.last_check_local_tick);
                if let Some(checked) = ref_tick
                    && current_tick.saturating_sub(checked) > SYNC_STALE_AFTER_TICKS
                {
                    self.sync_status = SyncStatus::Stale;
                }
            }
            SyncStatus::Recovering => {
                if current_tick.saturating_sub(self.epoch_start_local_tick)
                    > SYNC_STALE_AFTER_TICKS
                {
                    self.sync_status = SyncStatus::Stale;
                }
            }
            SyncStatus::Unknown | SyncStatus::Stale => {}
        }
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

    /// Advances the arena simulation by one fixed tick, records the post-step canonical hash
    /// in bounded history, resolves queued early checks, updates staleness, and broadcasts
    /// periodic host SHA-256 checks.
    pub fn step_tick(&mut self) {
        let _ = self.step_tick_observed();
    }

    /// Advances the arena simulation by one fixed tick and returns all observed hash-check
    /// events emitted during this step (deferred check resolutions and/or host broadcasts).
    pub fn step_tick_observed(&mut self) -> Vec<SessionEvent> {
        self.prev_players = self.sim.players().clone();
        self.sim.step();

        let tick = self.sim.tick;
        let state_hash = self.sim.state_hash_hex();
        self.cached_snapshot = self.sim.to_snapshot();
        self.record_local_hash(tick, state_hash.clone());

        let mut events = self.drain_pending_checks_at_current_tick();
        self.update_sync_staleness();

        if tick >= self.last_hash_check_tick + HASH_CHECK_TICK_INTERVAL {
            self.last_hash_check_tick = tick;
            if let Some(net) = self.net.as_mut()
                && net.is_host()
                && net.peer_count() > 0
            {
                net.broadcast(&NetMessage::StateHashCheck {
                    tick,
                    state_hash: state_hash.clone(),
                });
                self.checks_sent += 1;
                events.push(SessionEvent::StateHashCheckSent { tick, state_hash });
            }
        }
        events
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
        mut on_tick: impl FnMut(&Self, Vec<SessionEvent>),
    ) -> (f32, f32) {
        let fixed_dt = self.sim.dt;
        self.accumulator += raw_dt.clamp(0.0, max_frame_dt.max(0.0));
        while self.accumulator >= fixed_dt {
            #[cfg(not(target_arch = "wasm32"))]
            let t0 = std::time::Instant::now();

            let evs = self.step_tick_observed();

            #[cfg(not(target_arch = "wasm32"))]
            {
                self.last_tick_ms = t0.elapsed().as_secs_f32() * 1000.0;
            }

            on_tick(self, evs);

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

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn set_test_network_profile(
        &mut self,
        seed: u64,
        one_way_delay_ms: u32,
        jitter_ms: u32,
        loss_percent_x100: u32,
    ) {
        self.test_impairment = Some(ReferenceAppImpairment {
            rng_state: seed,
            one_way_delay_ms,
            jitter_ms,
            loss_percent_x100,
            delayed: VecDeque::new(),
            stats: ReferenceAppImpairmentStats::default(),
        });
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub fn test_impairment_stats(&self) -> Option<ReferenceAppImpairmentStats> {
        self.test_impairment.as_ref().map(|i| i.stats.clone())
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

    pub fn signaling_status(&self) -> SignalingStatus {
        self.net
            .as_ref()
            .map(NetRoomClient::signaling_status)
            .unwrap_or(SignalingStatus::Offline)
    }

    pub fn signaling_error(&self) -> Option<&str> {
        self.net.as_ref().and_then(NetRoomClient::signaling_error)
    }

    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    pub fn signaling_url(&self) -> &str {
        &self.signaling_url
    }

    /// Returns `true` strictly when [`Self::sync_status`] is [`SyncStatus::Synced`].
    /// Never returns `true` when no verification data exists (`Unknown`, `Recovering`, `Stale`).
    pub fn sync_ok(&self) -> bool {
        self.sync_status == SyncStatus::Synced
    }

    pub fn sync_status(&self) -> SyncStatus {
        self.sync_status
    }

    pub fn sync_diagnostics(&self) -> SyncDiagnostics {
        let ticks_since_last_check = self
            .last_checked_tick
            .map(|t| self.sim.tick.saturating_sub(t));
        SyncDiagnostics {
            status: self.sync_status,
            epoch: self.sync_epoch,
            is_host: self.is_host(),
            last_checked_tick: self.last_checked_tick,
            last_match_tick: self.last_match_tick,
            ticks_since_last_check,
            history_depth: self.hash_history.len(),
            pending_checks: self.pending_hash_checks.len(),
            checks_sent: self.checks_sent,
            checks_received: self.checks_received,
            checks_matched: self.checks_matched,
            checks_equal: self.checks_equal,
            checks_mismatched: self.checks_mismatched,
            checks_duplicated: self.checks_duplicated,
            checks_expired: self.checks_expired,
            checks_ignored_wrong_host: self.checks_ignored_wrong_host,
            checks_ignored_stale_epoch: self.checks_ignored_stale_epoch,
        }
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

    /// Use the same seeded layout as the benchmark's logical slots. Transport IDs
    /// remain untouched. Only called after the full mesh has joined, before tick 1.
    #[cfg(feature = "test-hooks")]
    pub fn test_start_layout(&mut self, seed: u64, roles: &[PlayerId]) -> bool {
        let ids: BTreeSet<_> = roles.iter().copied().collect();
        if ids.len() != roles.len() || ids != self.sim.players().keys().copied().collect() {
            return false;
        }
        let mut layout = ArenaSim::new(self.sim.tick_rate_hz, seed);
        for i in 0..roles.len() {
            layout.spawn_player(1001 + i as u64);
        }
        let mut snap = layout.to_snapshot();
        for (player, &id) in snap.players.iter_mut().zip(roles) {
            player.id = id;
        }
        #[cfg(feature = "net-lightyear")]
        {
            let logical = (1001..1001 + roles.len() as u64).collect::<Vec<_>>();
            let poses = sr2_arena_avian::compute_spawn_poses(seed, snap.arena_half_extent, &logical);
            for (player, pose) in snap.players.iter_mut().zip(poses) {
                player.position = pose.position;
                player.yaw = pose.yaw;
                player.color_index = pose.color_index;
            }
        }
        self.sim.apply_snapshot(&snap);
        self.prev_players = self.sim.players().clone();
        self.last_hash_check_tick = 0;
        self.begin_new_sync_epoch(true);
        self.record_local_hash(0, self.sim.state_hash_hex());
        true
    }

    /// Test-only hook (never compiled into game builds) that injects a local XZ position
    /// perturbation on `target_player` to verify built-in and observer divergence detection.
    #[cfg(feature = "test-hooks")]
    pub fn test_inject_position_delta(
        &mut self,
        target_player: PlayerId,
        dx: f32,
        dz: f32,
    ) -> bool {
        self.sim
            .test_inject_player_position_delta(target_player, dx, dz)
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

impl GameSession for ArenaNetSession {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            mode: SyncMode::StateSync,
            late_join: true,
            host_migration: true,
        }
    }

    fn state(&self) -> SessionState {
        if self.contract_idle {
            return SessionState::Idle;
        }
        match self.net_state() {
            NetConnectionState::Solo => {
                if self.local_player_id.is_some() {
                    SessionState::Ready
                } else {
                    SessionState::Idle
                }
            }
            NetConnectionState::Connecting => SessionState::Connecting,
            NetConnectionState::Connected => {
                if self.local_player_id.is_some() {
                    SessionState::Ready
                } else {
                    SessionState::Connecting
                }
            }
            NetConnectionState::Error => SessionState::Failed,
        }
    }

    fn join(&mut self, room: &str) -> Result<(), SessionError> {
        if self.state() != SessionState::Idle && self.state() != SessionState::Failed {
            return Err(SessionError::AlreadyJoined);
        }
        let sig = self.signaling_url.clone();
        self.join_room(room, sig);
        Ok(())
    }

    fn leave(&mut self) {
        if let (Some(net), Some(local_id)) = (self.net.as_mut(), self.local_player_id) {
            net.broadcast(&NetMessage::PlayerLeft {
                player_id: local_id,
            });
        }
        self.net = None;
        self.local_player_id = None;
        self.prev_players.clear();
        self.pending_game_events.clear();
        self.accumulator = 0.0;
        self.last_tick_ms = 0.0;
        self.net_heartbeat_timer = 0.0;
        self.last_sent_input = MoveInput::default();
        self.contract_idle = true;
    }

    fn poll(&mut self) -> Result<(), SessionError> {
        if self.contract_idle {
            return Ok(());
        }
        let _ = self.poll_network();
        if self.net_state() == NetConnectionState::Error {
            return Err(SessionError::Connection(
                self.net_error()
                    .unwrap_or("reference WebRTC connection failed")
                    .to_string(),
            ));
        }
        Ok(())
    }

    fn submit(&mut self, command: Command) -> Result<(), SessionError> {
        if self.state() != SessionState::Ready {
            return Err(SessionError::NotReady);
        }
        match command {
            Command::Input(mv) => {
                self.set_local_input(mv, 0.0);
                self.cached_snapshot = self.sim.to_snapshot();
            }
            Command::MoveOrder { id, target } => {
                let Some(local_id) = self.local_player_id else {
                    return Err(SessionError::NotReady);
                };
                self.issue_local_move_order(target[0], target[1]);
                self.cached_snapshot = self.sim.to_snapshot();
                self.pending_game_events.push(GameEvent::OrderApplied {
                    epoch: self.sync_epoch.max(1),
                    tick: self.sim.tick,
                    player: local_id,
                    id,
                });
            }
        }
        Ok(())
    }

    fn advance(&mut self, elapsed: Duration) -> Result<(), SessionError> {
        if self.state() != SessionState::Ready {
            return Err(SessionError::NotReady);
        }
        let dt_secs = elapsed.as_secs_f32();
        if self.net.is_some() {
            self.set_local_input(self.last_sent_input, dt_secs);
        }
        let _ = self.step_fixed(dt_secs, dt_secs);
        self.cached_snapshot = self.sim.to_snapshot();
        Ok(())
    }

    fn local_player_id(&self) -> Option<PlayerId> {
        (self.state() == SessionState::Ready)
            .then_some(self.local_player_id)
            .flatten()
    }

    fn progress(&self) -> Option<Progress> {
        (self.state() == SessionState::Ready).then_some(Progress {
            epoch: self.sync_epoch.max(1),
            calculated: self.sim.tick,
            confirmed: None,
        })
    }

    fn snapshot(&self) -> Option<&ArenaSnapshot> {
        (self.state() == SessionState::Ready).then_some(&self.cached_snapshot)
    }

    fn drain_events(&mut self) -> Vec<GameEvent> {
        std::mem::take(&mut self.pending_game_events)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn arena_net_session_game_session_contract_and_no_fake_confirmations() {
        use super::*;
        let mut s = ArenaNetSession::new_solo(15, "arena-1", sr2_protocol::DEFAULT_SIGNALING_URL);
        assert_eq!(s.capabilities().mode, SyncMode::StateSync);
        assert_eq!(s.state(), SessionState::Ready);
        assert_eq!(s.local_player_id(), Some(SOLO_PLAYER_ID));
        let p0 = s.progress().expect("progress while Ready");
        assert_eq!(p0.confirmed, None, "StateSync must never invent confirmed ticks");

        s.submit(Command::MoveOrder {
            id: 77,
            target: [6.0, -4.0],
        })
        .expect("submit MoveOrder");
        s.advance(Duration::from_millis(200)).expect("advance");
        let p1 = s.progress().expect("progress after advance");
        assert!(p1.calculated >= 2);
        assert_eq!(p1.confirmed, None);

        let evs = s.drain_events();
        assert_eq!(evs.len(), 1);
        assert!(matches!(evs[0], GameEvent::OrderApplied { id: 77, .. }));
        assert!(s.drain_events().is_empty());

        let snap = s.snapshot().expect("snapshot");
        assert_eq!(snap.players.len(), 1);
        assert_eq!(snap.players[0].move_target, Some([6.0, -4.0]));

        s.leave();
        assert_eq!(s.state(), SessionState::Idle);
        assert_eq!(s.local_player_id(), None);
        assert_eq!(s.progress(), None);
        assert_eq!(s.snapshot(), None);
        assert_eq!(
            s.advance(Duration::from_millis(66)),
            Err(SessionError::NotReady)
        );
    }
    use super::*;
    use sr2_protocol::DEFAULT_SIGNALING_URL;

    fn make_session_with_saved_history(local_id: PlayerId, host_id: PlayerId) -> ArenaNetSession {
        let mut session = ArenaNetSession::new_solo(15, "diag-test", DEFAULT_SIGNALING_URL);
        session.local_player_id = Some(local_id);
        session.sim.remove_player(SOLO_PLAYER_ID);
        session.sim.spawn_player(host_id);
        session.sim.spawn_player(local_id);
        // Simulate non-host history entries as if connected to `host_id`
        session.sync_epoch = 1;
        session
    }

    #[test]
    fn solo_session_steps_and_handles_move_orders() {
        let mut session = ArenaNetSession::new_solo(15, "solo-test", DEFAULT_SIGNALING_URL);
        assert_eq!(session.net_state(), NetConnectionState::Solo);
        assert_eq!(session.peer_count(), 0);
        assert!(session.is_host());
        assert_eq!(session.sync_status(), SyncStatus::Unknown);
        assert!(!session.sync_ok(), "must never report sync_ok=true without verification");
        assert_eq!(session.local_player_id(), Some(SOLO_PLAYER_ID));
        assert_eq!(session.players().len(), 1);

        session.issue_local_move_order(5.0, -4.0);
        for _ in 0..45 {
            session.step_tick();
        }
        assert_eq!(session.sim().tick, 45);
        assert_eq!(session.sync_diagnostics().history_depth, 45);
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

    #[test]
    fn hash_check_handles_late_duplicate_wrong_host_expired_and_divergence() {
        let host_id = 100;
        let local_id = 200;
        let rogue_id = 300;
        let mut session = make_session_with_saved_history(local_id, host_id);

        // Step 10 ticks and record host_id as expected host for ticks 1..=10
        let mut hashes = BTreeMap::new();
        for _ in 0..10 {
            session.sim.step();
            let t = session.sim.tick;
            let h = session.sim.state_hash_hex();
            hashes.insert(t, h.clone());
            session.hash_history.insert(
                t,
                LocalHashEntry {
                    state_hash: h,
                    expected_host: Some(host_id),
                    epoch: session.sync_epoch,
                },
            );
        }

        // 1. Late check (tick 6 arrives while local is at tick 10) -> MatchedEqual -> Synced
        let ev = session.process_incoming_hash_check(host_id, 6, hashes[&6].clone());
        assert!(matches!(
            ev,
            SessionEvent::StateHashCheckReceived {
                resolution: HashCheckResolution::MatchedEqual,
                status_after: SyncStatus::Synced,
                ..
            }
        ));
        assert_eq!(session.sync_status(), SyncStatus::Synced);
        assert!(session.sync_ok());
        assert_eq!(session.sync_diagnostics().last_checked_tick, Some(6));

        // 2. Duplicate check for tick 6 -> Duplicate
        let dup = session.process_incoming_hash_check(host_id, 6, hashes[&6].clone());
        assert!(matches!(
            dup,
            SessionEvent::StateHashCheckReceived {
                resolution: HashCheckResolution::Duplicate,
                ..
            }
        ));
        assert_eq!(session.sync_diagnostics().checks_duplicated, 1);

        // 3. Wrong-host check for tick 7 -> IgnoredWrongHost
        let wrong = session.process_incoming_hash_check(rogue_id, 7, hashes[&7].clone());
        assert!(matches!(
            wrong,
            SessionEvent::StateHashCheckReceived {
                resolution: HashCheckResolution::IgnoredWrongHost,
                ..
            }
        ));
        assert_eq!(session.sync_diagnostics().checks_ignored_wrong_host, 1);

        // 4. Intentional mismatch for tick 8 -> MatchedDiverged -> Diverged
        let div = session.process_incoming_hash_check(host_id, 8, "deadbeef".to_string());
        assert!(matches!(
            div,
            SessionEvent::StateHashCheckReceived {
                resolution: HashCheckResolution::MatchedDiverged,
                status_after: SyncStatus::Diverged,
                ..
            }
        ));
        assert_eq!(session.sync_status(), SyncStatus::Diverged);
        assert!(!session.sync_ok());

        // 5. Out-of-window check (tick 0 < oldest tick 1) -> ExpiredOutOfWindow
        let exp = session.process_incoming_hash_check(host_id, 0, "old".to_string());
        assert!(matches!(
            exp,
            SessionEvent::StateHashCheckReceived {
                resolution: HashCheckResolution::ExpiredOutOfWindow,
                ..
            }
        ));
        assert_eq!(session.sync_diagnostics().checks_expired, 1);

        // 6. Stale epoch check: bump epoch and send tick 9 from old epoch -> IgnoredStaleEpoch
        session.sync_epoch += 1;
        let stale = session.process_incoming_hash_check(host_id, 9, hashes[&9].clone());
        assert!(matches!(
            stale,
            SessionEvent::StateHashCheckReceived {
                resolution: HashCheckResolution::IgnoredStaleEpoch,
                ..
            }
        ));
        assert_eq!(session.sync_diagnostics().checks_ignored_stale_epoch, 1);
    }

    #[test]
    fn hash_check_queues_early_and_resolves_when_local_tick_reaches_target() {
        let host_id = 100;
        let local_id = 200;
        let mut session = make_session_with_saved_history(local_id, host_id);

        // Precompute exact hash at tick 5 on an identical reference sim
        let mut ref_sim = session.sim.clone();
        for _ in 0..5 {
            ref_sim.step();
        }
        let target_hash = ref_sim.state_hash_hex();

        // Advance session to tick 3 (2 ticks behind host)
        for _ in 0..3 {
            session.sim.step();
            let t = session.sim.tick;
            let h = session.sim.state_hash_hex();
            session.hash_history.insert(
                t,
                LocalHashEntry {
                    state_hash: h,
                    expected_host: Some(host_id),
                    epoch: session.sync_epoch,
                },
            );
        }

        // Queue early check for tick 5 directly (simulating host check arriving 2 ticks early)
        session.pending_hash_checks.insert(
            (host_id, 5),
            PendingHashCheck {
                from_player: host_id,
                remote_tick: 5,
                remote_hash: target_hash,
                received_at_local_tick: 3,
                epoch: session.sync_epoch,
            },
        );
        assert_eq!(session.sync_status(), SyncStatus::Unknown);

        // Step to tick 4: still pending
        session.sim.step();
        let h4 = session.sim.state_hash_hex();
        session.hash_history.insert(
            4,
            LocalHashEntry {
                state_hash: h4,
                expected_host: Some(host_id),
                epoch: session.sync_epoch,
            },
        );
        let evs4 = session.drain_pending_checks_at_current_tick();
        assert!(evs4.is_empty());
        assert_eq!(session.sync_status(), SyncStatus::Unknown);

        // Step to tick 5: queued check resolves and matches!
        session.sim.step();
        let h5 = session.sim.state_hash_hex();
        session.hash_history.insert(
            5,
            LocalHashEntry {
                state_hash: h5,
                expected_host: Some(host_id),
                epoch: session.sync_epoch,
            },
        );
        let evs5 = session.drain_pending_checks_at_current_tick();
        assert_eq!(evs5.len(), 1);
        assert!(matches!(
            evs5[0],
            SessionEvent::StateHashCheckResolved {
                remote_tick: 5,
                resolution: HashCheckResolution::MatchedEqual,
                status_after: SyncStatus::Synced,
                ..
            }
        ));
        assert_eq!(session.sync_status(), SyncStatus::Synced);
    }

    #[test]
    fn hash_history_is_strictly_bounded_to_capacity() {
        let mut session = ArenaNetSession::new_solo(15, "cap-test", DEFAULT_SIGNALING_URL);
        for _ in 0..(HASH_HISTORY_CAPACITY + 50) {
            session.step_tick();
        }
        assert_eq!(session.sync_diagnostics().history_depth, HASH_HISTORY_CAPACITY);
    }

    #[test]
    fn out_of_order_and_stale_late_checks_preserve_freshness_and_epoch_resets_metadata() {
        let host_id = 100;
        let local_id = 200;
        let mut session = make_session_with_saved_history(local_id, host_id);

        let mut hashes = BTreeMap::new();
        for _ in 0..130 {
            session.sim.step();
            let t = session.sim.tick;
            let h = session.sim.state_hash_hex();
            hashes.insert(t, h.clone());
            session.hash_history.insert(
                t,
                LocalHashEntry {
                    state_hash: h,
                    expected_host: Some(host_id),
                    epoch: session.sync_epoch,
                },
            );
        }

        // 1. A late check whose verified tick age exceeds SYNC_STALE_AFTER_TICKS (130 - 10 = 120 > 90)
        //    must be counted as matched/equal, but MUST NOT present stale data as fresh `Synced`!
        let old_ev = session.process_incoming_hash_check(host_id, 10, hashes[&10].clone());
        assert!(matches!(
            old_ev,
            SessionEvent::StateHashCheckReceived {
                resolution: HashCheckResolution::MatchedEqual,
                status_after: SyncStatus::Stale,
                ..
            }
        ));
        assert_eq!(session.sync_status(), SyncStatus::Stale);
        assert!(!session.sync_ok());
        assert_eq!(session.sync_diagnostics().last_checked_tick, Some(10));
        assert_eq!(session.sync_diagnostics().ticks_since_last_check, Some(120));

        // 2. Fresh check at tick 120 transitions to Synced.
        let fresh_ev = session.process_incoming_hash_check(host_id, 120, hashes[&120].clone());
        assert!(matches!(
            fresh_ev,
            SessionEvent::StateHashCheckReceived {
                resolution: HashCheckResolution::MatchedEqual,
                status_after: SyncStatus::Synced,
                ..
            }
        ));
        assert_eq!(session.sync_status(), SyncStatus::Synced);
        assert_eq!(session.sync_diagnostics().last_checked_tick, Some(120));

        // 3. An out-of-order older check (tick 90 < 120) with a mismatch MUST be counted in
        //    mismatched/matched, but MUST NOT regress `last_checked_tick` or overwrite `Synced`!
        let older_ev = session.process_incoming_hash_check(host_id, 90, "wrong_old".to_string());
        assert!(matches!(
            older_ev,
            SessionEvent::StateHashCheckReceived {
                resolution: HashCheckResolution::MatchedDiverged,
                status_after: SyncStatus::Synced,
                ..
            }
        ));
        assert_eq!(session.sync_status(), SyncStatus::Synced);
        assert_eq!(session.sync_diagnostics().last_checked_tick, Some(120));
        assert_eq!(session.sync_diagnostics().checks_mismatched, 1);

        // 4. Epoch reset clears prior-epoch check metadata completely.
        session.begin_new_sync_epoch(false);
        let diag = session.sync_diagnostics();
        assert_eq!(diag.last_checked_tick, None);
        assert_eq!(diag.last_match_tick, None);
        assert_eq!(diag.ticks_since_last_check, None);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn disconnected_peer_is_never_resurrected_by_in_flight_player_input_or_move_order() {
        let dead_peer = PeerId(uuid::Uuid::new_v4());
        let dead_player = crate::peer_id_to_player_id(dead_peer);
        let local_id = 0xCAFE_0001;

        let mut session = ArenaNetSession::new_solo(15, "ghost-repro", DEFAULT_SIGNALING_URL);
        session.local_player_id = Some(local_id);
        session.sim.remove_player(SOLO_PLAYER_ID);
        session.sim.spawn_player(local_id);

        // Peer connects normally -> present in simulation.
        let prev_host = session.host_player_id();
        session.apply_net_events(
            prev_host,
            vec![NetEvent::PeerConnected {
                peer_id: dead_peer,
                player_id: dead_player,
            }],
        );
        assert!(session.players().contains_key(&dead_player));

        // Same poll batch delivers PeerDisconnected followed by an in-flight PlayerInput and
        // MoveOrder that were buffered on the DataChannel right before SIGKILL.
        let prev_host = session.host_player_id();
        session.apply_net_events(
            prev_host,
            vec![
                NetEvent::PeerDisconnected {
                    peer_id: dead_peer,
                    player_id: dead_player,
                },
                NetEvent::MessageReceived {
                    from_peer: dead_peer,
                    from_player: dead_player,
                    message: NetMessage::PlayerInput {
                        player_id: dead_player,
                        tick: 210,
                        input: MoveInput {
                            forward: 1,
                            strafe: 0,
                            turn: 0,
                            world_relative: true,
                            aim_yaw_q: None,
                        },
                        position: [1.0, 0.6, 2.0],
                        velocity: [9.5, 0.0, 0.0],
                        yaw: 0.0,
                    },
                },
                NetEvent::MessageReceived {
                    from_peer: dead_peer,
                    from_player: dead_player,
                    message: NetMessage::MoveOrder {
                        player_id: dead_player,
                        target: [5.0, 5.0],
                    },
                },
            ],
        );

        assert!(
            !session.players().contains_key(&dead_player),
            "dead peer must never be resurrected as a ghost player by in-flight messages"
        );
        assert_eq!(session.players().len(), 1);
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn two_peers_over_webrtc_reach_synced_and_transition_to_stale_if_checks_stop() {
        use std::time::{Duration, Instant};

        let addr = crate::signaling::spawn_signaling_server("127.0.0.1:0").unwrap();
        let sig_url = format!("ws://{addr}");
        let mut a = ArenaNetSession::new_solo(15, "sync-fsm-live", &sig_url);
        let mut b = ArenaNetSession::new_solo(15, "sync-fsm-live", &sig_url);
        a.join_room("sync-fsm-live", &sig_url);
        b.join_room("sync-fsm-live", &sig_url);

        // Wait until connected and at least one periodic check (>35 ticks) completes
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut non_host_synced = false;
        while Instant::now() < deadline && !non_host_synced {
            a.poll_network();
            b.poll_network();
            a.step_tick();
            b.step_tick();
            let (host, follower) = if a.is_host() { (&a, &b) } else { (&b, &a) };
            if host.peer_count() == 1
                && follower.peer_count() == 1
                && follower.sync_status() == SyncStatus::Synced
            {
                assert_eq!(host.sync_status(), SyncStatus::Unknown);
                assert!(follower.sync_diagnostics().checks_equal >= 1);
                non_host_synced = true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(non_host_synced, "follower never reached Synced over live WebRTC");

        // Advance follower alone by > SYNC_STALE_AFTER_TICKS without host checks -> must become Stale!
        let follower = if a.is_host() { &mut b } else { &mut a };
        for _ in 0..(SYNC_STALE_AFTER_TICKS + 5) {
            follower.step_tick();
        }
        assert_eq!(follower.sync_status(), SyncStatus::Stale);
        assert!(!follower.sync_ok());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn host_disconnect_triggers_host_changed_and_new_sync_epoch_on_survivors() {
        use std::time::{Duration, Instant};

        let addr = crate::signaling::spawn_signaling_server("127.0.0.1:0").unwrap();
        let sig_url = format!("ws://{addr}");
        let mut sessions = [
            ArenaNetSession::new_solo(15, "host-mig-epoch", &sig_url),
            ArenaNetSession::new_solo(15, "host-mig-epoch", &sig_url),
            ArenaNetSession::new_solo(15, "host-mig-epoch", &sig_url),
        ];
        for s in &mut sessions {
            s.join_room("host-mig-epoch", &sig_url);
        }

        // Wait until all 3 connect and both followers reach Synced under the initial host.
        let deadline = Instant::now() + Duration::from_secs(14);
        let mut initial_ready = false;
        while Instant::now() < deadline && !initial_ready {
            for s in &mut sessions {
                s.poll_network();
                s.step_tick();
            }
            initial_ready = sessions
                .iter()
                .all(|s| s.peer_count() == 2 && (s.is_host() || s.sync_status() == SyncStatus::Synced));
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(initial_ready, "3-peer session did not converge to Synced");

        let host_idx = sessions.iter().position(|s| s.is_host()).unwrap();
        let old_host_id = sessions[host_idx].local_player_id().unwrap();
        let survivor_indices: Vec<usize> = (0..3).filter(|&i| i != host_idx).collect();
        let pre_epochs: Vec<u64> = survivor_indices
            .iter()
            .map(|&i| sessions[i].sync_diagnostics().epoch)
            .collect();

        // Abruptly drop the host's WebRTC client without sending PlayerLeft (simulating crash).
        sessions[host_idx].net = None;

        // Survivors must observe PeerDisconnected -> HostChanged + epoch advance + Recovering/Unknown.
        let mig_deadline = Instant::now() + Duration::from_secs(12);
        let mut saw_host_changed = [false, false];
        let mut saw_non_host_recovering = false;
        while Instant::now() < mig_deadline && !(saw_host_changed[0] && saw_host_changed[1]) {
            for (pos, &idx) in survivor_indices.iter().enumerate() {
                let (_, evs) = sessions[idx].poll_network_observed();
                for ev in evs {
                    if let SessionEvent::HostChanged { previous, current } = ev
                        && previous == Some(old_host_id)
                        && current != Some(old_host_id)
                    {
                        saw_host_changed[pos] = true;
                        if !sessions[idx].is_host()
                            && sessions[idx].sync_status() == SyncStatus::Recovering
                        {
                            saw_non_host_recovering = true;
                        }
                    }
                }
                sessions[idx].step_tick();
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(
            saw_host_changed[0] && saw_host_changed[1],
            "both survivors must emit SessionEvent::HostChanged on host disconnect"
        );
        assert!(
            saw_non_host_recovering,
            "surviving non-host must transition to SyncStatus::Recovering on host disconnect"
        );
        for (pos, &idx) in survivor_indices.iter().enumerate() {
            assert!(
                sessions[idx].sync_diagnostics().epoch > pre_epochs[pos],
                "survivor sync_epoch must advance on host migration"
            );
        }
    }
}
