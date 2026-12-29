use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use matchbox_socket::{ChannelConfig, PeerState, RtcIceServerConfig, WebRtcSocket};
use sr2_protocol::{PlayerId, SignalingStatus};

use crate::{
    ObservedSignallerBuilder, PeerId, SharedSignalingState, build_room_url, is_local_signaling_url,
    peer_id_to_player_id,
};

use super::config::ControlMessage;

/// Channel 0: unordered, unreliable WebRTC DataChannel carrying Lightyear `Link` packets.
pub const CHANNEL_LIGHTYEAR_LINK: usize = 0;
/// Channel 1: reliable, ordered WebRTC DataChannel carrying SR2 control handshake messages.
pub const CHANNEL_CONTROL: usize = 1;

/// Per-channel traffic counters observed at the Matchbox WebRTC DataChannel boundary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DualChannelTraffic {
    pub ch0_tx_packets: u64,
    pub ch0_rx_packets: u64,
    pub ch0_tx_bytes: u64,
    pub ch0_rx_bytes: u64,
    pub ch1_tx_messages: u64,
    pub ch1_rx_messages: u64,
    pub ch1_tx_bytes: u64,
    pub ch1_rx_bytes: u64,
}

/// Transport events produced by [`MatchboxP2PTransport::poll`].
#[derive(Debug)]
pub enum MatchboxTransportEvent {
    LocalAssigned {
        peer_id: PeerId,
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
    ControlReceived {
        from_peer: PeerId,
        from_player: PlayerId,
        message: Box<ControlMessage>,
    },
    ControlDecodeError {
        from_peer: PeerId,
        from_player: PlayerId,
        error: String,
    },
    LinkPacketReceived {
        from_peer: PeerId,
        from_player: PlayerId,
        payload: Bytes,
    },
    SignalingStatusChanged {
        status: SignalingStatus,
        error: Option<String>,
    },
    FatalError(String),
}

/// Dual-channel Matchbox WebRTC transport dedicated to `net-lightyear`.
///
/// Channel layout:
/// - `ch0`: `ChannelConfig::unreliable()` (`ordered=false, max_retransmits=Some(0)`) -> Lightyear `Link`
/// - `ch1`: `ChannelConfig::reliable()` (`ordered=true, max_retransmits=None`) -> SR2 Control Plane
///
/// This 2-channel layout is intentionally separate from single-channel `NetRoomClient` (`net-reference`).
pub struct MatchboxP2PTransport {
    room_url: String,
    socket: WebRtcSocket,
    shared_signaling_state: Arc<Mutex<SharedSignalingState>>,
    signaling_status: SignalingStatus,
    signaling_error: Option<String>,
    loop_error: Arc<Mutex<Option<String>>>,
    fatal_error: Option<String>,
    local_peer_id: Option<PeerId>,
    local_player_id: Option<PlayerId>,
    connected_peers: BTreeMap<PeerId, PlayerId>,
    player_to_peer: BTreeMap<PlayerId, PeerId>,
    disconnected_peers: BTreeSet<PeerId>,
    stale_disconnected_packets_dropped: u64,
    traffic: DualChannelTraffic,
}

impl MatchboxP2PTransport {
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
            // Channel 0: unordered unreliable datagrams for Lightyear Link.
            .add_channel(ChannelConfig::unreliable())
            // Channel 1: reliable ordered messages for SR2 pre-game handshake & control plane.
            .add_channel(ChannelConfig::reliable());

        if is_local_signaling_url(&room_url) {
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
                .name("sr2-lightyear-webrtc".to_string())
                .spawn(move || {
                    if let Err(err) = smol::block_on(message_loop)
                        && let Ok(mut guard) = loop_error_clone.lock()
                    {
                        *guard = Some(err.to_string());
                    }
                });
        }

        Self {
            room_url,
            socket,
            shared_signaling_state,
            signaling_status: SignalingStatus::Connecting,
            signaling_error: None,
            loop_error,
            fatal_error: None,
            local_peer_id: None,
            local_player_id: None,
            connected_peers: BTreeMap::new(),
            player_to_peer: BTreeMap::new(),
            disconnected_peers: BTreeSet::new(),
            stale_disconnected_packets_dropped: 0,
            traffic: DualChannelTraffic::default(),
        }
    }

    pub fn poll(&mut self) -> Vec<MatchboxTransportEvent> {
        let mut events = Vec::new();

        if let Ok(guard) = self.shared_signaling_state.lock() {
            let next_status = guard.status;
            let next_error = guard.error.clone();
            if next_status != self.signaling_status || next_error != self.signaling_error {
                self.signaling_status = next_status;
                self.signaling_error = next_error.clone();
                events.push(MatchboxTransportEvent::SignalingStatusChanged {
                    status: next_status,
                    error: next_error,
                });
            }
        }

        if let Ok(mut err_guard) = self.loop_error.lock()
            && let Some(err_msg) = err_guard.take()
        {
            self.fatal_error = Some(err_msg.clone());
            events.push(MatchboxTransportEvent::FatalError(err_msg));
            return events;
        }

        if self.fatal_error.is_some() {
            return events;
        }

        if self.local_player_id.is_none()
            && let Some(peer_id) = self.socket.id()
        {
            let player_id = peer_id_to_player_id(peer_id);
            self.local_peer_id = Some(peer_id);
            self.local_player_id = Some(player_id);
            events.push(MatchboxTransportEvent::LocalAssigned { peer_id, player_id });
        }

        let mut disconnected_this_poll: Vec<(PeerId, PlayerId)> = Vec::new();
        match self.socket.try_update_peers() {
            Ok(changes) => {
                for (peer_id, state) in changes {
                    let player_id = peer_id_to_player_id(peer_id);
                    match state {
                        PeerState::Connected => {
                            self.disconnected_peers.remove(&peer_id);
                            self.connected_peers.insert(peer_id, player_id);
                            self.player_to_peer.insert(player_id, peer_id);
                            events.push(MatchboxTransportEvent::PeerConnected {
                                peer_id,
                                player_id,
                            });
                        }
                        PeerState::Disconnected => {
                            let mapped_player = self
                                .connected_peers
                                .get(&peer_id)
                                .copied()
                                .unwrap_or(player_id);
                            disconnected_this_poll.push((peer_id, mapped_player));
                        }
                    }
                }
            }
            Err(err) => {
                let err_msg = format!("Matchbox WebRTC socket closed: {err}");
                self.fatal_error = Some(err_msg.clone());
                events.push(MatchboxTransportEvent::FatalError(err_msg));
                return events;
            }
        }

        if self.local_player_id.is_none()
            && let Some(peer_id) = self.socket.id()
        {
            let player_id = peer_id_to_player_id(peer_id);
            self.local_peer_id = Some(peer_id);
            self.local_player_id = Some(player_id);
            events.push(MatchboxTransportEvent::LocalAssigned { peer_id, player_id });
        }

        // Drain channel 1 (reliable ordered control messages) BEFORE emitting same-poll
        // PeerDisconnected so a final `ControlMessage::Leaving` sent right before socket close
        // is delivered ahead of the disconnect notification (while previously disconnected peers
        // already in `self.disconnected_peers` still have stale packets dropped).
        let control_packets = self.socket.channel_mut(CHANNEL_CONTROL).receive();
        for (from_peer, packet) in control_packets {
            if self.disconnected_peers.contains(&from_peer) {
                self.stale_disconnected_packets_dropped += 1;
                continue;
            }
            let from_player = self
                .connected_peers
                .get(&from_peer)
                .copied()
                .unwrap_or_else(|| peer_id_to_player_id(from_peer));
            self.traffic.ch1_rx_messages += 1;
            self.traffic.ch1_rx_bytes += packet.len() as u64;
            match serde_json::from_slice::<ControlMessage>(&packet) {
                Ok(message) => events.push(MatchboxTransportEvent::ControlReceived {
                    from_peer,
                    from_player,
                    message: Box::new(message),
                }),
                Err(err) => events.push(MatchboxTransportEvent::ControlDecodeError {
                    from_peer,
                    from_player,
                    error: err.to_string(),
                }),
            }
        }

        // Now apply same-poll PeerDisconnected transitions so channel 0 datagrams from departed
        // peers are filtered out immediately.
        for (peer_id, mapped_player) in disconnected_this_poll {
            self.connected_peers.remove(&peer_id);
            if self.player_to_peer.get(&mapped_player) == Some(&peer_id) {
                self.player_to_peer.remove(&mapped_player);
            }
            self.disconnected_peers.insert(peer_id);
            events.push(MatchboxTransportEvent::PeerDisconnected {
                peer_id,
                player_id: mapped_player,
            });
        }

        // Drain channel 0 (unordered unreliable datagrams for Lightyear Link).
        let link_packets = self.socket.channel_mut(CHANNEL_LIGHTYEAR_LINK).receive();
        for (from_peer, payload) in link_packets {
            if self.disconnected_peers.contains(&from_peer) {
                self.stale_disconnected_packets_dropped += 1;
                continue;
            }
            let from_player = self
                .connected_peers
                .get(&from_peer)
                .copied()
                .unwrap_or_else(|| peer_id_to_player_id(from_peer));
            self.traffic.ch0_rx_packets += 1;
            self.traffic.ch0_rx_bytes += payload.len() as u64;
            events.push(MatchboxTransportEvent::LinkPacketReceived {
                from_peer,
                from_player,
                payload,
            });
        }

        events
    }

    /// Sends a reliable ordered control message on `ch1` to a specific `PlayerId`.
    /// Returns `true` if the peer is currently connected and the message was queued on `ch1`.
    pub fn send_control(&mut self, to_player: PlayerId, message: &ControlMessage) -> bool {
        if self.fatal_error.is_some() {
            return false;
        }
        let Some(&peer_id) = self.player_to_peer.get(&to_player) else {
            return false;
        };
        if let Ok(bytes) = serde_json::to_vec(message) {
            self.traffic.ch1_tx_messages += 1;
            self.traffic.ch1_tx_bytes += bytes.len() as u64;
            self.socket
                .channel_mut(CHANNEL_CONTROL)
                .send(Bytes::from(bytes), peer_id);
            return true;
        }
        false
    }

    /// Sends an unreliable unordered Lightyear datagram on `ch0` to a specific `PlayerId`.
    pub fn send_link_packet(&mut self, to_player: PlayerId, payload: Bytes) {
        if self.fatal_error.is_some() {
            return;
        }
        let Some(&peer_id) = self.player_to_peer.get(&to_player) else {
            return;
        };
        self.traffic.ch0_tx_packets += 1;
        self.traffic.ch0_tx_bytes += payload.len() as u64;
        self.socket
            .channel_mut(CHANNEL_LIGHTYEAR_LINK)
            .send(payload, peer_id);
    }

    pub fn room_url(&self) -> &str {
        &self.room_url
    }

    pub fn local_peer_id(&self) -> Option<PeerId> {
        self.local_peer_id
    }

    pub fn local_player_id(&self) -> Option<PlayerId> {
        self.local_player_id
    }

    pub fn send_control_to_peer(&mut self, peer_id: PeerId, message: &ControlMessage) -> bool {
        if self.fatal_error.is_some() || !self.connected_peers.contains_key(&peer_id) {
            return false;
        }
        if let Ok(bytes) = serde_json::to_vec(message) {
            self.traffic.ch1_tx_messages += 1;
            self.traffic.ch1_tx_bytes += bytes.len() as u64;
            self.socket
                .channel_mut(CHANNEL_CONTROL)
                .send(Bytes::from(bytes), peer_id);
            return true;
        }
        false
    }

    /// Rebinds a connected transport `PeerId` to its negotiated gameplay `PlayerId` from `ch1` `Hello`.
    /// Ignores peers that have already disconnected so a same-poll trailing `Hello` can never
    /// resurrect a dead peer in `connected_peers` / `player_to_peer`.
    pub fn bind_peer_player_id(&mut self, peer_id: PeerId, player_id: PlayerId) {
        if self.disconnected_peers.contains(&peer_id) || !self.connected_peers.contains_key(&peer_id)
        {
            return;
        }
        if let Some(old_player) = self.connected_peers.insert(peer_id, player_id)
            && old_player != player_id
            && self.player_to_peer.get(&old_player) == Some(&peer_id)
        {
            self.player_to_peer.remove(&old_player);
        }
        self.player_to_peer.insert(player_id, peer_id);
    }

    pub fn connected_peer_ids(&self) -> Vec<PeerId> {
        self.connected_peers.keys().copied().collect()
    }

    pub fn connected_players(&self) -> Vec<PlayerId> {
        self.player_to_peer.keys().copied().collect()
    }

    pub fn is_player_connected(&self, player_id: PlayerId) -> bool {
        self.player_to_peer.contains_key(&player_id)
    }

    pub fn peer_count(&self) -> usize {
        self.connected_peers.len()
    }

    pub fn connected_player_ids(&self) -> Vec<PlayerId> {
        let mut ids: Vec<PlayerId> = self.connected_peers.values().copied().collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    pub fn signaling_status(&self) -> SignalingStatus {
        self.signaling_status
    }

    pub fn signaling_error(&self) -> Option<&str> {
        self.signaling_error.as_deref()
    }

    pub fn peer_for_player(&self, player_id: PlayerId) -> Option<PeerId> {
        self.player_to_peer.get(&player_id).copied()
    }

    pub fn player_for_peer(&self, peer_id: PeerId) -> Option<PlayerId> {
        self.connected_peers.get(&peer_id).copied()
    }

    pub fn stale_disconnected_packets_dropped(&self) -> u64 {
        self.stale_disconnected_packets_dropped
    }

    pub fn traffic(&self) -> DualChannelTraffic {
        self.traffic
    }
}
