use std::collections::BTreeMap;
#[cfg(feature = "net-reference")]
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(feature = "net-lightyear")]
pub mod lightyear_session;
#[cfg(feature = "net-reference")]
pub mod session;
#[cfg(not(target_arch = "wasm32"))]
pub mod signaling;

#[cfg(feature = "net-lightyear")]
pub use lightyear_session::{
    AppliedOrderSummary, ArenaJournalReplayResult, ArenaJournalSpec, ArenaJournalTickDigest,
    CommandLatencyKind, CommandLatencyRecord, ConfirmedWorldHistory, ContiguousInputLedger,
    ControlHandshake, ControlMessage, DEFAULT_CONFIRMED_EFFECT_CAP, DEFAULT_EPOCH_TRANSITION_CAP,
    DEFAULT_LEDGER_HISTORY_WINDOW, DEFAULT_PAUSE_RECORD_CAP, DEFAULT_ROLLBACK_CORRECTION_CAP,
    DEFAULT_TICK_RECORD_RING_CAP, DualChannelTraffic, DynamicRoomStats, EpochTransitionRecord,
    GameEffectKind, GameEffectRecord, LOCKSTEP_INPUT_REDUNDANCY, LedgerStats,
    LightyearAvianSession, LightyearSessionConfig, LightyearSessionDiagnostics,
    LockstepPauseRecord, LockstepTickRecord, MatchboxP2PTransport, MemoryFootprintStats,
    RollbackCorrectionRecord, RollbackCpuSample, SR2_LIGHTYEAR_PROTOCOL_VERSION,
    SessionPerfMetrics, TickCpuSample, elect_room_coordinator, replay_arena_journal,
    replay_checkpoint_tail, unwrap_ch0_epoch_packet, wrap_ch0_epoch_packet,
};
#[cfg(all(feature = "net-lightyear", any(test, feature = "test-hooks")))]
pub use lightyear_session::{
    AppImpairmentStats, DEFAULT_DELIVERY_LOG_CAP, FaultDeliveryEvent, TransportFaultConfig,
    TransportFaultRule,
};

pub use matchbox_socket::PeerId;
#[cfg(feature = "net-reference")]
pub use session::{
    ArenaNetSession, HASH_CHECK_TICK_INTERVAL, HASH_HISTORY_CAPACITY, HashCheckResolution,
    PENDING_CHECK_EXPIRY_TICKS, PENDING_CHECK_MAX_FUTURE_TICKS, PENDING_HASH_CHECK_CAPACITY,
    SYNC_STALE_AFTER_TICKS, SessionEvent,
};
use matchbox_socket::{
    PeerEvent as MatchboxPeerEvent, PeerRequest as MatchboxPeerRequest, Signaller,
    SignallerBuilder, SignalingError,
};
#[cfg(feature = "net-reference")]
use matchbox_socket::{PeerState, RtcIceServerConfig, WebRtcSocket};
use sr2_protocol::{DEFAULT_ROOM_ID, PlayerId, SignalingStatus, fnv1a_64};
#[cfg(feature = "net-reference")]
use sr2_protocol::{NetConnectionState, NetMessage};

/// Returns `true` when the signaling URL targets localhost / loopback, where external STUN
/// servers are unnecessary and can stall browser `wait_for_ice_gathering_complete`.
pub fn is_local_signaling_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    let after_scheme = lower
        .strip_prefix("ws://")
        .or_else(|| lower.strip_prefix("wss://"))
        .unwrap_or(&lower);
    let host_port = after_scheme.split('/').next().unwrap_or("");
    let host = if let Some(rest) = host_port.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1" | "0.0.0.0")
}

/// Derives a deterministic, non-zero 64-bit `PlayerId` from a Matchbox `PeerId` UUID.
pub fn peer_id_to_player_id(peer_id: PeerId) -> PlayerId {
    let hash = fnv1a_64(peer_id.0.as_bytes());
    if hash == 0 { 1 } else { hash }
}

/// Builds a normalized Matchbox room WebSocket URL from a signaling base URL and room ID.
pub fn build_room_url(signaling_url: &str, room_id: &str) -> String {
    let base = signaling_url.trim().trim_end_matches('/');
    let trimmed_room = room_id.trim();
    let clean_room: String = trimmed_room
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    let final_room = if clean_room.is_empty() {
        DEFAULT_ROOM_ID
    } else {
        clean_room.as_str()
    };
    format!("{base}/{final_room}")
}

/// Deterministic Host Election: returns the smallest `PlayerId` among all active participants.
pub fn elect_host(
    local_id: Option<PlayerId>,
    remote_ids: impl IntoIterator<Item = PlayerId>,
) -> Option<PlayerId> {
    local_id.into_iter().chain(remote_ids).min()
}

/// Encodes a `NetMessage` into compact UTF-8 JSON bytes for WebRTC DataChannels.
#[cfg(feature = "net-reference")]
pub fn encode_message(msg: &NetMessage) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(msg)
}

/// Decodes a `NetMessage` from UTF-8 JSON bytes received over WebRTC DataChannels.
#[cfg(feature = "net-reference")]
pub fn decode_message(bytes: &[u8]) -> Result<NetMessage, serde_json::Error> {
    serde_json::from_slice(bytes)
}

/// Events surfaced by [`NetRoomClient::poll`] to the game loop.
#[cfg(feature = "net-reference")]
#[derive(Debug, Clone, PartialEq)]
pub enum NetEvent {
    LocalAssigned {
        local_id: PlayerId,
    },
    PeerConnected {
        peer_id: PeerId,
        player_id: PlayerId,
    },
    PeerDisconnected {
        peer_id: PeerId,
        player_id: PlayerId,
    },
    MessageReceived {
        from_peer: PeerId,
        from_player: PlayerId,
        message: NetMessage,
    },
    /// Emitted when the auxiliary signaling WebSocket changes state (e.g., `Connected` -> `Lost`)
    /// independently of established WebRTC DataChannels.
    SignalingStatusChanged {
        status: SignalingStatus,
        error: Option<String>,
    },
    Error(String),
}

#[derive(Debug, Clone)]
pub(crate) struct SharedSignalingState {
    pub(crate) status: SignalingStatus,
    pub(crate) error: Option<String>,
}

impl SharedSignalingState {
    pub(crate) fn set(&mut self, status: SignalingStatus, error: Option<String>) {
        self.status = status;
        self.error = error;
    }
}

#[derive(Debug)]
pub(crate) struct ObservedSignallerBuilder {
    state: Arc<Mutex<SharedSignalingState>>,
}

impl ObservedSignallerBuilder {
    pub(crate) fn new(state: Arc<Mutex<SharedSignalingState>>) -> Self {
        Self { state }
    }

    fn update_state(&self, status: SignalingStatus, error: Option<String>) {
        if let Ok(mut guard) = self.state.lock() {
            guard.set(status, error);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct ObservedNativeSignaller {
    websocket_stream: async_tungstenite::WebSocketStream<async_tungstenite::smol::ConnectStream>,
    state: Arc<Mutex<SharedSignalingState>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl ObservedNativeSignaller {
    fn mark_lost(&self, reason: String) {
        if let Ok(mut guard) = self.state.lock() {
            guard.set(SignalingStatus::Lost, Some(reason));
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[matchbox_socket::async_trait::async_trait]
impl SignallerBuilder for ObservedSignallerBuilder {
    async fn new_signaller(
        &self,
        mut attempts: Option<u16>,
        room_url: String,
    ) -> Result<Box<dyn Signaller>, SignalingError> {
        self.update_state(SignalingStatus::Connecting, None);
        let websocket_stream = 'signaling: loop {
            match async_tungstenite::smol::connect_async(&room_url)
                .await
                .map_err(SignalingError::from)
            {
                Ok((wss, _)) => break wss,
                Err(e) => {
                    if let Some(rem) = attempts.as_mut() {
                        if *rem <= 1 {
                            self.update_state(SignalingStatus::Lost, Some(e.to_string()));
                            return Err(SignalingError::NegotiationFailed(Box::new(e)));
                        }
                        *rem -= 1;
                        smol::Timer::after(Duration::from_secs(3)).await;
                        continue 'signaling;
                    }
                    smol::Timer::after(Duration::from_secs(3)).await;
                    continue 'signaling;
                }
            }
        };
        self.update_state(SignalingStatus::Connected, None);
        Ok(Box::new(ObservedNativeSignaller {
            websocket_stream,
            state: Arc::clone(&self.state),
        }))
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[matchbox_socket::async_trait::async_trait]
impl Signaller for ObservedNativeSignaller {
    async fn send(&mut self, request: MatchboxPeerRequest) -> Result<(), SignalingError> {
        let payload = serde_json::to_string(&request).expect("serializing signaling request");
        match self
            .websocket_stream
            .send(async_tungstenite::tungstenite::Message::Text(payload.into()))
            .await
            .map_err(SignalingError::from)
        {
            Ok(()) => Ok(()),
            Err(err) => {
                self.mark_lost(err.to_string());
                Err(err)
            }
        }
    }

    async fn next_message(&mut self) -> Result<MatchboxPeerEvent, SignalingError> {
        use async_tungstenite::tungstenite::Message;
        use futures::StreamExt;

        let text = match self.websocket_stream.next().await {
            Some(Ok(Message::Text(text))) => Ok(text),
            Some(Ok(Message::Close(frame))) => {
                let reason = match frame {
                    Some(f) => format!("signaling WebSocket closed ({}: {})", f.code, f.reason),
                    None => "signaling WebSocket closed by server".to_string(),
                };
                self.mark_lost(reason);
                Err(SignalingError::StreamExhausted)
            }
            Some(Ok(_)) => Err(SignalingError::UnknownFormat),
            Some(Err(err)) => {
                let se = SignalingError::from(err);
                self.mark_lost(se.to_string());
                Err(se)
            }
            None => {
                self.mark_lost("signaling WebSocket stream exhausted".to_string());
                Err(SignalingError::StreamExhausted)
            }
        }?;
        serde_json::from_str(&text).map_err(|_| SignalingError::UnknownFormat)
    }
}

#[cfg(target_arch = "wasm32")]
struct ObservedWasmSignaller {
    websocket_stream: futures::stream::Fuse<ws_stream_wasm::WsStream>,
    state: Arc<Mutex<SharedSignalingState>>,
}

#[cfg(target_arch = "wasm32")]
impl ObservedWasmSignaller {
    fn mark_lost(&self, reason: String) {
        if let Ok(mut guard) = self.state.lock() {
            guard.set(SignalingStatus::Lost, Some(reason));
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[matchbox_socket::async_trait::async_trait(?Send)]
impl SignallerBuilder for ObservedSignallerBuilder {
    async fn new_signaller(
        &self,
        mut attempts: Option<u16>,
        room_url: String,
    ) -> Result<Box<dyn Signaller>, SignalingError> {
        use futures::StreamExt;

        self.update_state(SignalingStatus::Connecting, None);
        let websocket_stream = 'signaling: loop {
            match ws_stream_wasm::WsMeta::connect(&room_url, None)
                .await
                .map_err(SignalingError::from)
            {
                Ok((_, wss)) => break wss.fuse(),
                Err(e) => {
                    if let Some(rem) = attempts.as_mut() {
                        if *rem <= 1 {
                            self.update_state(SignalingStatus::Lost, Some(e.to_string()));
                            return Err(SignalingError::NegotiationFailed(Box::new(e)));
                        }
                        *rem -= 1;
                        futures_timer::Delay::new(Duration::from_secs(3)).await;
                        continue 'signaling;
                    }
                    futures_timer::Delay::new(Duration::from_secs(3)).await;
                    continue 'signaling;
                }
            }
        };
        self.update_state(SignalingStatus::Connected, None);
        Ok(Box::new(ObservedWasmSignaller {
            websocket_stream,
            state: Arc::clone(&self.state),
        }))
    }
}

#[cfg(target_arch = "wasm32")]
#[matchbox_socket::async_trait::async_trait(?Send)]
impl Signaller for ObservedWasmSignaller {
    async fn send(&mut self, request: MatchboxPeerRequest) -> Result<(), SignalingError> {
        use futures::SinkExt;

        let payload = serde_json::to_string(&request).expect("serializing signaling request");
        match self
            .websocket_stream
            .send(ws_stream_wasm::WsMessage::Text(payload))
            .await
            .map_err(SignalingError::from)
        {
            Ok(()) => Ok(()),
            Err(err) => {
                self.mark_lost(err.to_string());
                Err(err)
            }
        }
    }

    async fn next_message(&mut self) -> Result<MatchboxPeerEvent, SignalingError> {
        use futures::StreamExt;

        let text = match self.websocket_stream.next().await {
            Some(ws_stream_wasm::WsMessage::Text(text)) => Ok(text),
            Some(_) => Err(SignalingError::UnknownFormat),
            None => {
                self.mark_lost("signaling WebSocket stream exhausted".to_string());
                Err(SignalingError::StreamExhausted)
            }
        }?;
        serde_json::from_str(&text).map_err(|_| SignalingError::UnknownFormat)
    }
}

/// Application-level payload traffic counters for a single peer (UTF-8 JSON bytes sent/received).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeerTrafficStats {
    pub tx_messages: u64,
    pub rx_messages: u64,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
}

/// Aggregated and per-peer application-layer traffic counters for [`NetRoomClient`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetTrafficStats {
    pub tx_messages: u64,
    pub rx_messages: u64,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub per_peer: BTreeMap<PlayerId, PeerTrafficStats>,
}

/// Cross-platform WebRTC P2P room client built on `matchbox_socket`.
///
/// Works identically on Web (`wasm32`, browser WebRTC) and Native Linux (`webrtc-rs` + `rustls`),
/// with no hard peer limit.
#[cfg(feature = "net-reference")]
pub struct NetRoomClient {
    room_id: String,
    signaling_url: String,
    room_url: String,
    state: NetConnectionState,
    last_error: Option<String>,
    signaling_status: SignalingStatus,
    signaling_error: Option<String>,
    shared_signaling_state: Arc<Mutex<SharedSignalingState>>,
    socket: WebRtcSocket,
    local_peer_id: Option<PeerId>,
    local_id: Option<PlayerId>,
    connected_peers: BTreeMap<PeerId, PlayerId>,
    disconnected_peers: BTreeSet<PeerId>,
    traffic: NetTrafficStats,
    loop_error: Arc<Mutex<Option<String>>>,
}

#[cfg(feature = "net-reference")]
impl NetRoomClient {
    /// Connects to a Matchbox signaling server room and spawns the async WebRTC message loop.
    pub fn connect(signaling_url: &str, room_id: &str) -> Self {
        let room_url = build_room_url(signaling_url, room_id);
        let shared_signaling_state = Arc::new(Mutex::new(SharedSignalingState {
            status: SignalingStatus::Connecting,
            error: None,
        }));
        let mut builder = WebRtcSocket::builder(&room_url)
            .reconnect_attempts(Some(2))
            .signaling_keep_alive_interval(Some(Duration::from_secs(5)))
            .signaller_builder(Arc::new(ObservedSignallerBuilder::new(Arc::clone(
                &shared_signaling_state,
            ))))
            .add_reliable_channel();

        if is_local_signaling_url(&room_url) {
            // Avoid external STUN timeouts/ERR_ADDRESS_UNREACHABLE stalls on localhost/loopback
            builder = builder.ice_server(RtcIceServerConfig {
                urls: vec![],
                ..Default::default()
            });
        }

        let (socket, message_loop) = builder.build();

        let loop_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let loop_error_clone = Arc::clone(&loop_error);

        #[cfg(target_arch = "wasm32")]
        {
            wasm_bindgen_futures::spawn_local(async move {
                if let Err(err) = message_loop.await {
                    if let Ok(mut guard) = loop_error_clone.lock() {
                        *guard = Some(err.to_string());
                    }
                }
            });
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = std::thread::Builder::new()
                .name("sr2-webrtc-loop".to_string())
                .spawn(move || {
                    if let Err(err) = smol::block_on(message_loop)
                        && let Ok(mut guard) = loop_error_clone.lock()
                    {
                        *guard = Some(err.to_string());
                    }
                });
        }

        Self {
            room_id: room_id.trim().to_string(),
            signaling_url: signaling_url.trim().to_string(),
            room_url,
            state: NetConnectionState::Connecting,
            last_error: None,
            signaling_status: SignalingStatus::Connecting,
            signaling_error: None,
            shared_signaling_state,
            socket,
            local_peer_id: None,
            local_id: None,
            connected_peers: BTreeMap::new(),
            disconnected_peers: BTreeSet::new(),
            traffic: NetTrafficStats::default(),
            loop_error,
        }
    }

    /// Non-blocking poll invoked once per frame from Bevy `Update`.
    pub fn poll(&mut self) -> Vec<NetEvent> {
        let mut events = Vec::new();

        // Sync auxiliary signaling channel status independently from active WebRTC DataChannels.
        if let Ok(guard) = self.shared_signaling_state.lock() {
            let next_status = guard.status;
            let next_error = guard.error.clone();
            if next_status != self.signaling_status || next_error != self.signaling_error {
                self.signaling_status = next_status;
                self.signaling_error = next_error.clone();
                events.push(NetEvent::SignalingStatusChanged {
                    status: next_status,
                    error: next_error,
                });
            }
        }

        if let Ok(mut err_guard) = self.loop_error.lock()
            && let Some(err_msg) = err_guard.take()
        {
            self.state = NetConnectionState::Error;
            self.last_error = Some(err_msg.clone());
            events.push(NetEvent::Error(err_msg));
        }

        if self.state == NetConnectionState::Error {
            return events;
        }

        // Check local ID assignment before peer transitions so LocalAssigned precedes PeerConnected.
        if self.local_id.is_none()
            && let Some(peer_id) = self.socket.id()
        {
            let local_id = peer_id_to_player_id(peer_id);
            self.local_peer_id = Some(peer_id);
            self.local_id = Some(local_id);
            self.state = NetConnectionState::Connected;
            events.push(NetEvent::LocalAssigned { local_id });
        }

        match self.socket.try_update_peers() {
            Ok(peer_changes) => {
                for (peer_id, peer_state) in peer_changes {
                    let player_id = peer_id_to_player_id(peer_id);
                    match peer_state {
                        PeerState::Connected => {
                            self.disconnected_peers.remove(&peer_id);
                            self.connected_peers.insert(peer_id, player_id);
                            events.push(NetEvent::PeerConnected { peer_id, player_id });
                        }
                        PeerState::Disconnected => {
                            self.connected_peers.remove(&peer_id);
                            self.disconnected_peers.insert(peer_id);
                            events.push(NetEvent::PeerDisconnected { peer_id, player_id });
                        }
                    }
                }
            }
            Err(err) => {
                let err_msg = format!("Signaling channel closed: {err}");
                self.state = NetConnectionState::Error;
                self.last_error = Some(err_msg.clone());
                events.push(NetEvent::Error(err_msg));
                return events;
            }
        }

        if self.local_id.is_none()
            && let Some(peer_id) = self.socket.id()
        {
            let local_id = peer_id_to_player_id(peer_id);
            self.local_peer_id = Some(peer_id);
            self.local_id = Some(local_id);
            self.state = NetConnectionState::Connected;
            events.push(NetEvent::LocalAssigned { local_id });
        }

        let incoming = self.socket.channel_mut(0).receive();
        for (from_peer, packet) in incoming {
            if self.disconnected_peers.contains(&from_peer) {
                // Ignore stale in-flight DataChannel packets drained after PeerDisconnected / PlayerLeft
                // so a departed peer can never be resurrected in ArenaSim.
                continue;
            }
            let from_player = self
                .connected_peers
                .get(&from_peer)
                .copied()
                .unwrap_or_else(|| peer_id_to_player_id(from_peer));
            let byte_len = packet.len() as u64;
            self.traffic.rx_messages += 1;
            self.traffic.rx_bytes += byte_len;
            let entry = self.traffic.per_peer.entry(from_player).or_default();
            entry.rx_messages += 1;
            entry.rx_bytes += byte_len;

            if let Ok(message) = decode_message(&packet) {
                events.push(NetEvent::MessageReceived {
                    from_peer,
                    from_player,
                    message,
                });
            }
        }

        events
    }

    /// Sends a reliable ordered message to a single connected peer.
    pub fn send_to(&mut self, peer_id: PeerId, msg: &NetMessage) {
        if self.state == NetConnectionState::Error {
            return;
        }
        if let Ok(bytes) = encode_message(msg) {
            let byte_len = bytes.len() as u64;
            let target_player = self
                .connected_peers
                .get(&peer_id)
                .copied()
                .unwrap_or_else(|| peer_id_to_player_id(peer_id));
            self.traffic.tx_messages += 1;
            self.traffic.tx_bytes += byte_len;
            let entry = self.traffic.per_peer.entry(target_player).or_default();
            entry.tx_messages += 1;
            entry.tx_bytes += byte_len;
            self.socket.channel_mut(0).send(bytes.into(), peer_id);
        }
    }

    /// Broadcasts a reliable ordered message to all connected peers in deterministic `PeerId` order.
    pub fn broadcast(&mut self, msg: &NetMessage) {
        if self.state == NetConnectionState::Error || self.connected_peers.is_empty() {
            return;
        }
        let Ok(bytes) = encode_message(msg) else {
            return;
        };
        let byte_len = bytes.len() as u64;
        let peers: Vec<(PeerId, PlayerId)> = self
            .connected_peers
            .iter()
            .map(|(&pid, &plid)| (pid, plid))
            .collect();
        let channel = self.socket.channel_mut(0);
        for (peer_id, player_id) in peers {
            self.traffic.tx_messages += 1;
            self.traffic.tx_bytes += byte_len;
            let entry = self.traffic.per_peer.entry(player_id).or_default();
            entry.tx_messages += 1;
            entry.tx_bytes += byte_len;
            channel.send(bytes.clone().into(), peer_id);
        }
    }

    pub fn state(&self) -> NetConnectionState {
        self.state
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn signaling_status(&self) -> SignalingStatus {
        self.signaling_status
    }

    pub fn signaling_error(&self) -> Option<&str> {
        self.signaling_error.as_deref()
    }

    pub fn room_id(&self) -> &str {
        &self.room_id
    }

    pub fn signaling_url(&self) -> &str {
        &self.signaling_url
    }

    pub fn room_url(&self) -> &str {
        &self.room_url
    }

    pub fn local_peer_id(&self) -> Option<PeerId> {
        self.local_peer_id
    }

    pub fn local_player_id(&self) -> Option<PlayerId> {
        self.local_id
    }

    pub fn peer_count(&self) -> usize {
        self.connected_peers.len()
    }

    pub fn connected_peers(&self) -> &BTreeMap<PeerId, PlayerId> {
        &self.connected_peers
    }

    pub fn connected_player_ids(&self) -> Vec<PlayerId> {
        self.connected_peers.values().copied().collect()
    }

    pub fn traffic_stats(&self) -> &NetTrafficStats {
        &self.traffic
    }

    pub fn host_player_id(&self) -> Option<PlayerId> {
        elect_host(self.local_id, self.connected_peers.values().copied())
    }

    pub fn is_host(&self) -> bool {
        match (self.local_id, self.host_player_id()) {
            (Some(local), Some(host)) => local == host,
            _ => false,
        }
    }

    /// Immediately removes a peer from the connected peer set (e.g., upon explicit `PlayerLeft`).
    pub fn forget_peer(&mut self, peer_id: PeerId) {
        self.connected_peers.remove(&peer_id);
        self.disconnected_peers.insert(peer_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "net-reference")]
    use sr2_protocol::MoveInput;

    #[test]
    fn room_url_formatting_handles_slashes_and_empty_room() {
        assert_eq!(
            build_room_url("ws://127.0.0.1:3536/", "arena-1"),
            "ws://127.0.0.1:3536/arena-1"
        );
        assert_eq!(
            build_room_url("ws://localhost:3536", "  my room/!# "),
            "ws://localhost:3536/myroom"
        );
        assert_eq!(
            build_room_url("ws://127.0.0.1:3536", "   "),
            "ws://127.0.0.1:3536/arena-1"
        );
        assert!(is_local_signaling_url("ws://127.0.0.1:3536/arena-1"));
        assert!(is_local_signaling_url("ws://localhost:3536/arena-1"));
        assert!(is_local_signaling_url("ws://[::1]:3536/arena-1"));
        assert!(!is_local_signaling_url("wss://signal.example.com/arena-1"));
    }

    #[test]
    fn host_election_is_deterministic_regardless_of_order() {
        let host_a = elect_host(Some(300), [100, 500, 200]);
        let host_b = elect_host(Some(500), [200, 300, 100]);
        assert_eq!(host_a, Some(100));
        assert_eq!(host_a, host_b);
        assert_eq!(elect_host(None, []), None);
    }

    #[cfg(feature = "net-reference")]
    #[test]
    fn net_message_wire_roundtrip() {
        let msg = NetMessage::PlayerInput {
            player_id: 42,
            tick: 150,
            input: MoveInput {
                forward: 1,
                strafe: -1,
                turn: 0,
                world_relative: true,
                aim_yaw_q: None,
            },
            position: [1.0, 0.6, -2.5],
            velocity: [3.0, 0.0, -4.0],
            yaw: 1.25,
        };
        let encoded = encode_message(&msg).expect("encode NetMessage");
        let decoded = decode_message(&encoded).expect("decode NetMessage");
        assert_eq!(decoded, msg);
    }

    #[cfg(all(feature = "net-reference", not(target_arch = "wasm32")))]
    #[test]
    fn two_peers_connect_over_webrtc_and_exchange_messages() {
        use std::time::{Duration, Instant};

        let addr = signaling::spawn_signaling_server("127.0.0.1:0")
            .expect("spawn local signaling server");
        let sig_url = format!("ws://{addr}");

        let mut peer_a = NetRoomClient::connect(&sig_url, "webrtc-smoke");
        let mut peer_b = NetRoomClient::connect(&sig_url, "webrtc-smoke");

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut a_connected = false;
        let mut b_connected = false;

        while Instant::now() < deadline && !(a_connected && b_connected) {
            for ev in peer_a.poll() {
                if matches!(ev, NetEvent::PeerConnected { .. }) {
                    a_connected = true;
                }
            }
            for ev in peer_b.poll() {
                if matches!(ev, NetEvent::PeerConnected { .. }) {
                    b_connected = true;
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        assert!(a_connected && b_connected, "WebRTC peers failed to connect");
        assert_eq!(peer_a.peer_count(), 1);
        assert_eq!(peer_b.peer_count(), 1);
        assert_eq!(peer_a.host_player_id(), peer_b.host_player_id());
        assert_ne!(peer_a.is_host(), peer_b.is_host());

        let hello = NetMessage::Hello {
            player_id: peer_a.local_player_id().unwrap(),
            tick: 7,
            has_active_room: true,
        };
        peer_a.broadcast(&hello);

        let mut received = None;
        let msg_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < msg_deadline && received.is_none() {
            let _ = peer_a.poll();
            for ev in peer_b.poll() {
                if let NetEvent::MessageReceived { message, .. } = ev {
                    received = Some(message);
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        assert_eq!(received, Some(hello));
    }

    #[cfg(all(feature = "net-reference", not(target_arch = "wasm32")))]
    #[test]
    fn signaling_loss_surfaces_diagnostic_while_preserving_active_webrtc_channels() {
        use std::time::{Duration, Instant};

        let mut server = signaling::spawn_signaling_server_handle("127.0.0.1:0")
            .expect("spawn shutdownable signaling server");
        let sig_url = format!("ws://{}", server.addr());

        let mut peer_a = NetRoomClient::connect(&sig_url, "net12-unit");
        let mut peer_b = NetRoomClient::connect(&sig_url, "net12-unit");

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && (peer_a.peer_count() < 1 || peer_b.peer_count() < 1) {
            let _ = peer_a.poll();
            let _ = peer_b.poll();
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(peer_a.peer_count(), 1);
        assert_eq!(peer_b.peer_count(), 1);
        assert_eq!(peer_a.signaling_status(), SignalingStatus::Connected);
        assert_eq!(peer_b.signaling_status(), SignalingStatus::Connected);

        // Kill signaling server without notifying peers via PeerLeft.
        server.shutdown();

        let loss_deadline = Instant::now() + Duration::from_secs(5);
        let mut a_saw_event = false;
        let mut b_saw_event = false;
        while Instant::now() < loss_deadline
            && (peer_a.signaling_status() != SignalingStatus::Lost
                || peer_b.signaling_status() != SignalingStatus::Lost)
        {
            for ev in peer_a.poll() {
                if matches!(
                    ev,
                    NetEvent::SignalingStatusChanged {
                        status: SignalingStatus::Lost,
                        error: Some(_),
                    }
                ) {
                    a_saw_event = true;
                }
            }
            for ev in peer_b.poll() {
                if matches!(
                    ev,
                    NetEvent::SignalingStatusChanged {
                        status: SignalingStatus::Lost,
                        error: Some(_),
                    }
                ) {
                    b_saw_event = true;
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }

        assert_eq!(peer_a.signaling_status(), SignalingStatus::Lost);
        assert_eq!(peer_b.signaling_status(), SignalingStatus::Lost);
        assert!(peer_a.signaling_error().is_some());
        assert!(peer_b.signaling_error().is_some());
        assert!(a_saw_event && b_saw_event);

        // Existing WebRTC room must stay Connected with zero fatal net_error.
        assert_eq!(peer_a.state(), NetConnectionState::Connected);
        assert_eq!(peer_b.state(), NetConnectionState::Connected);
        assert!(peer_a.last_error().is_none());
        assert!(peer_b.last_error().is_none());
        assert_eq!(peer_a.peer_count(), 1);
        assert_eq!(peer_b.peer_count(), 1);

        // Active DataChannel must continue delivering game messages after signaling loss.
        let order = NetMessage::MoveOrder {
            player_id: peer_a.local_player_id().unwrap(),
            target: [6.5, -4.25],
        };
        peer_a.broadcast(&order);

        let mut received = None;
        let msg_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < msg_deadline && received.is_none() {
            let _ = peer_a.poll();
            for ev in peer_b.poll() {
                if let NetEvent::MessageReceived { message, .. } = ev {
                    received = Some(message);
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(received, Some(order));

        // Newcomer C cannot join while signaling is down, and must not disturb A or B.
        let mut peer_c = NetRoomClient::connect(&sig_url, "net12-unit");
        let c_deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < c_deadline && peer_c.state() != NetConnectionState::Error {
            let _ = peer_a.poll();
            let _ = peer_b.poll();
            let _ = peer_c.poll();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(peer_c.state(), NetConnectionState::Error);
        assert_eq!(peer_c.signaling_status(), SignalingStatus::Lost);
        assert_eq!(peer_c.peer_count(), 0);
        assert_eq!(peer_a.state(), NetConnectionState::Connected);
        assert_eq!(peer_b.state(), NetConnectionState::Connected);
        assert_eq!(peer_a.peer_count(), 1);
        assert_eq!(peer_b.peer_count(), 1);
    }
}
