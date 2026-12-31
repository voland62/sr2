//! Factory and thin diagnostic adapter binding [`sr2_protocol::session::GameSession`]
//! implementations (`net-reference` and `net-lightyear`) into the shared Bevy arena scene.
//!
//! Guarantees:
//! - Only ONE simulation world exists per peer (never runs `ArenaSim` alongside Avian 3D).
//! - Explicit provider/sync selection with strict validation and NO automatic fallback on errors.
//! - Zero Bevy types in `sr2_protocol::session`.

use std::collections::BTreeMap;
use std::time::Duration;

#[cfg(feature = "net-reference")]
use sr2_networking::ArenaNetSession;
#[cfg(feature = "net-lightyear")]
use sr2_networking::{LightyearAvianSession, LightyearSessionConfig};
use sr2_protocol::session::{
    Capabilities, Command, GameEvent, GameSession, Progress, SessionError, SessionState,
};
use sr2_protocol::{
    ArenaSnapshot, DEFAULT_ROOM_ID, NetConnectionState, NetProvider, NetSyncMode, PlatformConfig,
    PlayerId, SignalingStatus, SyncStatus,
};

#[cfg(not(any(feature = "net-reference", feature = "net-lightyear")))]
compile_error!(
    "sr2-client-bevy requires at least one networking backend feature: `net-reference` or `net-lightyear`"
);

enum BackendSession {
    #[cfg(feature = "net-reference")]
    Reference(ArenaNetSession),
    #[cfg(feature = "net-lightyear")]
    Lightyear(Box<LightyearAvianSession>),
}

/// Client-facing adapter owning a single [`GameSession`] backend selected by factory config.
pub struct ArenaSessionAdapter {
    provider: NetProvider,
    sync_mode: NetSyncMode,
    input_delay_ticks: u16,
    prediction_window_ticks: u16,
    history_window_ticks: u16,
    room_id: String,
    signaling_url: String,
    last_error: Option<String>,
    backend: BackendSession,
}

impl ArenaSessionAdapter {
    /// Validates both network parameter compatibility AND compile-time feature availability.
    /// Returns an explicit error instead of ever silently substituting a different backend.
    pub fn validate_config(config: &PlatformConfig) -> Result<(), String> {
        config.validate_network_config()?;
        match config.net_provider {
            NetProvider::Reference => {
                #[cfg(not(feature = "net-reference"))]
                {
                    return Err(
                        "provider 'reference' is not compiled into this binary (rebuild with --features net-reference)"
                            .to_string(),
                    );
                }
            }
            NetProvider::Lightyear => {
                #[cfg(not(feature = "net-lightyear"))]
                {
                    return Err(
                        "provider 'lightyear' is not compiled into this binary (rebuild with --features net-lightyear)"
                            .to_string(),
                    );
                }
            }
        }
        Ok(())
    }

    /// Creates a new session adapter initialized in offline Solo mode (no signaling server needed),
    /// ready to either run locally or connect via [`Self::join_room`].
    pub fn from_config(config: &PlatformConfig) -> Result<Self, String> {
        Self::validate_config(config)?;

        let room_id = config
            .initial_room_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_ROOM_ID)
            .to_string();
        let signaling_url = config.signaling_url.trim().to_string();

        let backend = match config.net_provider {
            NetProvider::Reference => {
                #[cfg(feature = "net-reference")]
                {
                    BackendSession::Reference(ArenaNetSession::new_solo(
                        config.tick_rate_hz,
                        room_id.clone(),
                        signaling_url.clone(),
                    ))
                }
                #[cfg(not(feature = "net-reference"))]
                {
                    unreachable!("validated above")
                }
            }
            NetProvider::Lightyear => {
                #[cfg(feature = "net-lightyear")]
                {
                    let ly_cfg = LightyearSessionConfig {
                        signaling_url: signaling_url.clone(),
                        sync_mode: config.net_sync_mode.into(),
                        tick_rate_hz: config.tick_rate_hz,
                        // Open dynamic room 1 -> 2..6 without blocking on a fixed peer count.
                        expected_peers: 1,
                        dynamic_membership: true,
                        input_delay_ticks: config.input_delay_ticks,
                        prediction_window_ticks: config.prediction_window_ticks,
                        state_history_ticks: config.history_window_ticks,
                        // Replay history (H) and the confirmed command ledger are independent.
                        // Keep the network default ledger for slow late joins (512 inputs).
                        room_seed_override: config.room_seed_override,
                        p2p_start_delay_ticks: config.tick_rate_hz.clamp(12, 60) as u16,
                        enable_perf_metrics: false,
                        ..Default::default()
                    };
                    ly_cfg
                        .validate()
                        .map_err(|err| format!("invalid lightyear session config: {err:?}"))?;
                    let mut session = LightyearAvianSession::new(ly_cfg);
                    session
                        .start_offline_solo(&room_id)
                        .map_err(|err| format!("failed to start offline Avian solo: {err:?}"))?;
                    BackendSession::Lightyear(Box::new(session))
                }
                #[cfg(not(feature = "net-lightyear"))]
                {
                    unreachable!("validated above")
                }
            }
        };

        Ok(Self {
            provider: config.net_provider,
            sync_mode: config.net_sync_mode,
            input_delay_ticks: config.input_delay_ticks,
            prediction_window_ticks: config.prediction_window_ticks,
            history_window_ticks: config.history_window_ticks,
            room_id,
            signaling_url,
            last_error: None,
            backend,
        })
    }

    pub fn provider(&self) -> NetProvider {
        self.provider
    }

    pub fn sync_mode(&self) -> NetSyncMode {
        self.sync_mode
    }

    pub fn input_delay_ticks(&self) -> u16 {
        self.input_delay_ticks
    }

    pub fn prediction_window_ticks(&self) -> u16 {
        self.prediction_window_ticks
    }

    pub fn history_window_ticks(&self) -> u16 {
        self.history_window_ticks
    }

    pub fn room_id(&self) -> &str {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.room_id(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => {
                let r = s.room_id();
                if r.is_empty() { &self.room_id } else { r }
            }
        }
    }

    pub fn signaling_url(&self) -> &str {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.signaling_url(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.signaling_url(),
        }
    }

    pub fn tick_rate_hz(&self) -> u32 {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.sim().tick_rate_hz,
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.config().tick_rate_hz,
        }
    }

    pub fn seed(&self) -> u64 {
        self.snapshot().map_or(0, |s| s.room_seed)
    }

    /// Leaves any active solo or networked match and joins a real WebRTC P2P room.
    /// Never switches provider on error — surfaces failure explicitly in `net_error()`.
    pub fn join_room(&mut self, room_id: String, signaling_url: String) {
        let clean_room = if room_id.trim().is_empty() {
            DEFAULT_ROOM_ID.to_string()
        } else {
            room_id.trim().to_string()
        };
        let clean_sig = if signaling_url.trim().is_empty() {
            self.signaling_url.clone()
        } else {
            signaling_url.trim().to_string()
        };
        self.room_id = clean_room.clone();
        self.signaling_url = clean_sig.clone();
        self.last_error = None;

        match &mut self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => {
                s.join_room(clean_room, clean_sig);
            }
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => {
                s.leave();
                s.set_signaling_url(clean_sig);
                if let Err(err) = s.join(&clean_room) {
                    self.last_error = Some(format!("{err:?}"));
                }
            }
        }
    }

    /// Cleanly leaves any networked room and restarts offline Solo mode on the same backend.
    pub fn leave_to_solo(&mut self) {
        self.last_error = None;
        match &mut self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => {
                s.leave_room();
            }
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => {
                s.leave();
                if let Err(err) = s.start_offline_solo(&self.room_id) {
                    self.last_error = Some(format!("{err:?}"));
                }
            }
        }
    }

    /// Updates simulation tick rate (takes effect immediately in solo/reference; on Lightyear
    /// only allowed while offline solo so networked rooms never drift mid-epoch).
    pub fn set_tick_rate_hz(&mut self, tick_rate_hz: u32) {
        match &mut self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => {
                s.set_tick_rate(tick_rate_hz);
            }
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => {
                if s.is_offline_solo() || s.state() == SessionState::Idle {
                    s.set_tick_rate_hz(tick_rate_hz);
                    if s.is_offline_solo() {
                        let _ = s.start_offline_solo(&self.room_id);
                    }
                }
            }
        }
    }

    pub fn is_offline_solo(&self) -> bool {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.net_state() == NetConnectionState::Solo,
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.is_offline_solo(),
        }
    }

    pub fn net_state(&self) -> NetConnectionState {
        if self.last_error.is_some() {
            return NetConnectionState::Error;
        }
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.net_state(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => {
                if s.is_offline_solo() {
                    NetConnectionState::Solo
                } else {
                    match s.state() {
                        SessionState::Idle => NetConnectionState::Solo,
                        SessionState::Connecting => NetConnectionState::Connecting,
                        SessionState::Ready => NetConnectionState::Connected,
                        SessionState::Failed => NetConnectionState::Error,
                    }
                }
            }
        }
    }

    pub fn net_error(&self) -> Option<String> {
        if let Some(err) = &self.last_error {
            return Some(err.clone());
        }
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.net_error().map(str::to_string),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.last_error().map(str::to_string),
        }
    }

    pub fn signaling_status(&self) -> SignalingStatus {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.signaling_status(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => {
                if s.is_offline_solo() {
                    SignalingStatus::Offline
                } else {
                    s.diagnostics().signaling_status
                }
            }
        }
    }

    pub fn signaling_error(&self) -> Option<String> {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.signaling_error().map(str::to_string),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.diagnostics().signaling_error,
        }
    }

    pub fn host_player_id(&self) -> Option<PlayerId> {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.host_player_id(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.host_player_id(),
        }
    }

    /// Returns `(body_yaw, aim_target_yaw)` for each active player robot in the live session.
    pub fn player_body_yaws(&mut self) -> BTreeMap<PlayerId, (f32, f32)> {
        match &mut self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s
                .sim()
                .players()
                .values()
                .map(|p| (p.id, (p.yaw, p.yaw)))
                .collect(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.player_body_yaws(),
        }
    }

    pub fn is_host(&self) -> bool {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.is_host(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.is_host(),
        }
    }

    pub fn peer_count(&self) -> usize {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.peer_count(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => {
                if s.is_offline_solo() {
                    0
                } else {
                    s.diagnostics().connected_peers.len()
                }
            }
        }
    }

    pub fn sync_status(&self) -> SyncStatus {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.sync_status(),
            #[cfg(feature = "net-lightyear")]
            // Input confirmation does not establish a remote state-hash match.
            // Full snapshots are compared independently by the graphical verifier.
            BackendSession::Lightyear(s) if s.is_epoch_transition_in_progress() => SyncStatus::Recovering,
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(_) => SyncStatus::Unknown,
        }
    }

    pub fn sync_ok(&self) -> bool {
        self.sync_status() == SyncStatus::Synced
    }

    pub fn sync_last_checked_tick(&self) -> Option<u64> {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.sync_diagnostics().last_checked_tick,
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(_) => None,
        }
    }

    pub fn state_hash(&self) -> String {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.sim().state_hash_hex(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.state_hash().unwrap_or_default().to_string(),
        }
    }

    pub fn extended_state_hash(&self) -> Option<String> {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(_) => None,
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.extended_state_hash().map(str::to_string),
        }
    }

    pub fn rollback_count(&self) -> u64 {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(_) => 0,
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.diagnostics().rollback_count,
        }
    }

    pub fn render_alpha(&self) -> f32 {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.alpha(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.render_alpha(),
        }
    }

    pub fn last_step_ms(&self) -> f32 {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.last_tick_ms(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.last_step_ms(),
        }
    }

    /// Drains finalized post-replay tick records as JSON values (Lightyear only; empty on Reference).
    /// Always drains cleanly even when telemetry capture is disabled so the bounded ring never grows.
    pub fn drain_tick_records_json(&mut self, capture: bool) -> Vec<serde_json::Value> {
        let _ = capture;
        match &mut self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(_) => Vec::new(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => {
                let recs = s.drain_lockstep_tick_records();
                if !capture {
                    return Vec::new();
                }
                recs.into_iter()
                    .filter_map(|r| serde_json::to_value(r).ok())
                    .collect()
            }
        }
    }

    /// Drains recorded rollback corrections as JSON values (Lightyear only).
    pub fn drain_rollback_corrections_json(&mut self, capture: bool) -> (bool, Vec<serde_json::Value>) {
        let _ = capture;
        match &mut self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(_) => (false, Vec::new()),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => {
                let corrections = s.drain_rollback_corrections();
                let changed = !corrections.is_empty();
                let records = if capture {
                    corrections.into_iter().filter_map(|c| serde_json::to_value(c).ok()).collect()
                } else {
                    Vec::new()
                };
                (changed, records)
            }
        }
    }

    /// Drains epoch transition records as JSON values (Lightyear only).
    pub fn drain_epoch_transitions_json(&mut self, capture: bool) -> Vec<serde_json::Value> {
        let _ = capture;
        match &mut self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(_) => Vec::new(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => {
                let trs = s.drain_epoch_transitions();
                if !capture {
                    return Vec::new();
                }
                trs.into_iter()
                    .filter_map(|t| serde_json::to_value(t).ok())
                    .collect()
            }
        }
    }
}

impl GameSession for ArenaSessionAdapter {
    fn capabilities(&self) -> Capabilities {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.capabilities(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.capabilities(),
        }
    }

    fn state(&self) -> SessionState {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.state(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.state(),
        }
    }

    fn join(&mut self, room: &str) -> Result<(), SessionError> {
        self.last_error = None;
        let res = match &mut self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.join(room),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.join(room),
        };
        if let Err(ref err) = res {
            self.last_error = Some(format!("{err:?}"));
        }
        res
    }

    fn leave(&mut self) {
        self.last_error = None;
        match &mut self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.leave(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.leave(),
        }
    }

    fn poll(&mut self) -> Result<(), SessionError> {
        let res = match &mut self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.poll(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.poll(),
        };
        if let Err(ref err) = res {
            self.last_error = Some(format!("{err:?}"));
        }
        res
    }

    fn submit(&mut self, command: Command) -> Result<(), SessionError> {
        match &mut self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.submit(command),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.submit(command),
        }
    }

    fn advance(&mut self, elapsed: Duration) -> Result<(), SessionError> {
        let res = match &mut self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.advance(elapsed),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.advance(elapsed),
        };
        if let Err(ref err) = res {
            self.last_error = Some(format!("{err:?}"));
        }
        res
    }

    fn local_player_id(&self) -> Option<PlayerId> {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.local_player_id(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.local_player_id(),
        }
    }

    fn progress(&self) -> Option<Progress> {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.progress(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.progress(),
        }
    }

    fn snapshot(&self) -> Option<&ArenaSnapshot> {
        match &self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.snapshot(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.snapshot(),
        }
    }

    fn drain_events(&mut self) -> Vec<GameEvent> {
        match &mut self.backend {
            #[cfg(feature = "net-reference")]
            BackendSession::Reference(s) => s.drain_events(),
            #[cfg(feature = "net-lightyear")]
            BackendSession::Lightyear(s) => s.drain_events(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_rejects_incompatible_configs_without_silent_fallback() {
        let mut cfg = PlatformConfig::default();
        cfg.net_provider = NetProvider::Reference;
        cfg.net_sync_mode = NetSyncMode::Rollback;
        assert!(ArenaSessionAdapter::from_config(&cfg).is_err());

        let mut cfg2 = PlatformConfig::default();
        cfg2.net_provider = NetProvider::Lightyear;
        cfg2.net_sync_mode = NetSyncMode::StateSync;
        assert!(ArenaSessionAdapter::from_config(&cfg2).is_err());
    }

    #[cfg(feature = "net-lightyear")]
    #[test]
    fn lightyear_adapter_starts_offline_solo_and_advances_through_game_session() {
        let mut cfg = PlatformConfig::default();
        cfg.apply_lightyear_rollback_defaults();
        let mut adapter = ArenaSessionAdapter::from_config(&cfg).expect("build lightyear adapter");
        assert_eq!(adapter.provider(), NetProvider::Lightyear);
        assert_eq!(adapter.sync_mode(), NetSyncMode::Rollback);
        assert!(adapter.is_offline_solo());
        assert_eq!(adapter.net_state(), NetConnectionState::Solo);
        assert_eq!(adapter.state(), SessionState::Ready);

        adapter
            .submit(Command::MoveOrder {
                id: 1,
                target: [8.0, 2.0],
            })
            .expect("submit move order");
        adapter.advance(Duration::from_millis(120)).expect("advance");
        let prog = adapter.progress().expect("progress");
        assert!(prog.calculated >= 3);
        assert_eq!(prog.confirmed, Some(prog.calculated));
        let evs = adapter.drain_events();
        assert_eq!(evs.len(), 1);
    }
}
