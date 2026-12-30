//! Dynamic room membership, late-join catch-up, epoch activation, graceful leave,
//! crash recovery, and host migration methods on [`LightyearAvianSession`] (Task 1.6.3).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use bevy_time::TimeUpdateStrategy;
use bytes::Bytes;
use lightyear_connection::client::{Client, Connected};
use lightyear_connection::p2p::P2P;
use lightyear_core::id::{LocalId, PeerId as LightyearPeerId, RemoteId};
use lightyear_core::prelude::{LocalTimeline, Tick};
use lightyear_core::time::Instant;
use lightyear_link::prelude::{Link, Linked};
use lightyear_p2p::prelude::P2PStart;
use lightyear_prediction::manager::PredictionManager;
use lightyear_transport::channel::builder::Transport;
use sr2_arena_avian::{
    ARENA_HALF_EXTENT, ArenaCollisionStats, ArenaSimStepCounters, ArenaWorldCheckpoint,
    LockstepTickGate, apply_roster_changes_to_checkpoint, canonical_extended_snapshot_hash_hex,
    canonical_snapshot_hash_hex, capture_world_checkpoint, compute_spawn_poses,
    project_arena_snapshot, project_extended_arena_snapshot, restore_world_from_checkpoint,
    set_physics_paused,
};
use sr2_protocol::session::{GameEvent, Progress, SessionError, SessionState};
use sr2_protocol::{PlayerId, TickInput};

use crate::PeerId;

use super::config::{ControlHandshake, ControlMessage, WireTickInputsEntry};

fn to_wire_tail(tail: Vec<(u64, BTreeMap<PlayerId, TickInput>)>) -> Vec<WireTickInputsEntry> {
    tail.into_iter()
        .map(|(t, map)| (t, map.into_iter().collect()))
        .collect()
}

fn from_wire_tail(tail: Vec<WireTickInputsEntry>) -> Vec<(u64, BTreeMap<PlayerId, TickInput>)> {
    tail.into_iter()
        .map(|(t, entries)| (t, entries.into_iter().collect()))
        .collect()
}
use super::dynamic_room::{
    ActiveEpochProposal, ActiveRecoveryTracker, DEFAULT_EPOCH_TRANSITION_CAP,
    DEFERRED_EPOCH_COMMIT_GRACE, DeferredEpochCommit, EpochTransitionRecord, LateJoinClientState,
    MAX_RECOVERY_HASHES, PeerRecoveryReport, PendingEpochActivation, RecoveryQuorumOutcome,
    elect_room_coordinator, evaluate_recovery_quorum, replay_checkpoint_tail,
    unwrap_ch0_epoch_packet, wrap_ch0_epoch_packet,
};
use super::input::LocalCommandInbox;
use super::ledger::{
    AppliedOrderSummary, ContiguousInputLedger, GameEffectKind, GameEffectRecord,
    LOCKSTEP_INPUT_REDUNDANCY, LockstepTickRecord,
};
use super::{
    AgreedRoster, LightyearAvianSession, MatchboxBridgeQueues, P2PReadyMarker, SessionInputJournal,
    SessionOriginTick,
};

impl LightyearAvianSession {
    /// Current room coordinator (host): deterministically the smallest `PlayerId` in the
    /// active epoch roster. Never assigned by a connecting newcomer.
    pub fn host_player_id(&self) -> Option<PlayerId> {
        self.local_roster
            .as_deref()
            .and_then(elect_room_coordinator)
    }

    /// Returns `true` when this local peer is the active room coordinator (host).
    pub fn is_host(&self) -> bool {
        self.local_player_id.is_some() && self.local_player_id == self.host_player_id()
    }

    /// Returns `true` while an active dynamic epoch transition or recovery barrier is running.
    pub fn is_epoch_transition_in_progress(&self) -> bool {
        self.pending_epoch_activation.is_some()
            || self.active_recovery.is_some()
            || self.active_proposal.is_some()
    }

    /// Returns `true` strictly when this peer has local proof that `player_id` departed the
    /// current epoch (either a validated `ControlMessage::Leaving` for `self.epoch` or a local
    /// WebRTC `PeerDisconnected` with the peer no longer connected on transport).
    fn is_locally_confirmed_departed(&self, player_id: PlayerId) -> bool {
        if self.graceful_departures.contains(&player_id) {
            return true;
        }
        if !self.locally_disconnected_players.contains(&player_id) {
            return false;
        }
        !self
            .transport
            .as_ref()
            .is_some_and(|t| t.is_player_connected(player_id))
    }

    /// Bounded live ring of recorded [`EpochTransitionRecord`] events.
    pub fn epoch_transitions(&self) -> &std::collections::VecDeque<EpochTransitionRecord> {
        &self.epoch_transitions
    }

    /// Drains all buffered [`EpochTransitionRecord`] events.
    pub fn drain_epoch_transitions(&mut self) -> Vec<EpochTransitionRecord> {
        self.epoch_transitions.drain(..).collect()
    }

    pub(super) fn push_epoch_transition(&mut self, record: EpochTransitionRecord) {
        self.dynamic_stats.epoch_transitions += 1;
        if record.previous_host.is_some() && record.new_host != record.previous_host {
            self.dynamic_stats.host_migrations += 1;
        }
        if !record.added_players.is_empty() && record.from_epoch > 0 {
            self.dynamic_stats.late_joins_admitted += record.added_players.len() as u64;
        }
        self.dynamic_stats.catchup_replayed_ticks += record.catchup_replayed_ticks;
        if self.epoch_transitions.len() >= DEFAULT_EPOCH_TRANSITION_CAP {
            self.epoch_transitions.pop_front();
        }
        self.epoch_transitions.push_back(record);
    }

    /// Builds the current `ControlHandshake` including active room advertisement when
    /// `dynamic_membership` is enabled and the session is already `Ready`.
    pub(super) fn build_current_handshake(&self) -> Option<ControlHandshake> {
        let local_id = self.local_player_id?;
        let mut hs = self.config.build_handshake(&self.room_id, local_id);
        if self.config.dynamic_membership && self.state == SessionState::Ready {
            hs.in_progress_epoch = Some(self.epoch);
            hs.active_roster = self.local_roster.clone().unwrap_or_default();
            hs.host_id = self.host_player_id();
        }
        Some(hs)
    }

    /// Re-announces our current active room `Hello` to any connected WebRTC peer not in the
    /// active roster (used after an epoch transition completes so queued newcomers discover
    /// the new epoch and coordinator cleanly).
    pub(super) fn announce_active_room_to_outsiders(&mut self) {
        if !self.config.dynamic_membership || self.state != SessionState::Ready {
            return;
        }
        let Some(hs) = self.build_current_handshake() else {
            return;
        };
        let active_set: BTreeSet<PlayerId> = self
            .local_roster
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .copied()
            .collect();
        let Some(transport) = self.transport.as_mut() else {
            return;
        };
        let msg = ControlMessage::Hello(hs);
        let connected = transport.connected_peer_ids();
        for peer_id in connected {
            let bound = transport
                .connected_players()
                .into_iter()
                .find(|&pid| transport.peer_for_player(pid) == Some(peer_id));
            if bound.is_none_or(|pid| !active_set.contains(&pid)) {
                transport.send_control_to_peer(peer_id, &msg);
            }
        }
    }

    /// Sends a raw Lightyear `ch0` packet, wrapping with `[b'S', b'E', epoch]` in dynamic mode.
    pub(super) fn send_framed_ch0_packet(&mut self, to_player: PlayerId, payload: Bytes) {
        let framed = if self.config.dynamic_membership {
            wrap_ch0_epoch_packet(self.epoch, payload)
        } else {
            payload
        };
        if let Some(transport) = self.transport.as_mut() {
            transport.send_link_packet(to_player, framed);
        }
    }

    /// Filters an inbound `ch0` packet by epoch and active roster before delivering into
    /// Lightyear's `MatchboxBridgeQueues`.
    pub(super) fn ingest_transport_ch0_packet(&mut self, from_player: PlayerId, payload: Bytes) {
        if !self.config.dynamic_membership {
            if let Some(app) = self.app.as_mut() {
                let mut queues = app.world_mut().resource_mut::<MatchboxBridgeQueues>();
                let q = queues.inbound.entry(from_player).or_default();
                if q.len() >= super::MAX_INBOUND_LINK_QUEUE_PER_PEER {
                    q.pop_front();
                }
                q.push_back(payload);
            }
            return;
        }

        let Some((pkt_epoch, inner)) = unwrap_ch0_epoch_packet(payload) else {
            self.dynamic_stats.stale_epoch_ch0_dropped += 1;
            return;
        };

        if pkt_epoch < self.epoch {
            self.dynamic_stats.stale_epoch_ch0_dropped += 1;
            return;
        }
        if pkt_epoch == self.epoch + 1 {
            // Peer activated next epoch slightly before us: buffer briefly until we activate.
            self.next_epoch_ch0_buffer
                .push(pkt_epoch, from_player, inner);
            return;
        }
        if pkt_epoch > self.epoch + 1 {
            self.dynamic_stats.stale_epoch_ch0_dropped += 1;
            return;
        }

        // Strict roster authorization: drop ch0 packets from peers not in our current epoch roster.
        let roster_allowed = self
            .local_roster
            .as_ref()
            .is_some_and(|r| r.contains(&from_player));
        if !roster_allowed {
            self.dynamic_stats.unauthorized_ch0_dropped += 1;
            return;
        }

        if let Some(app) = self.app.as_mut() {
            let mut queues = app.world_mut().resource_mut::<MatchboxBridgeQueues>();
            let q = queues.inbound.entry(from_player).or_default();
            if q.len() >= super::MAX_INBOUND_LINK_QUEUE_PER_PEER {
                q.pop_front();
            }
            q.push_back(inner);
        }
    }

    /// Starts a solo dynamic epoch (`roster == [local_id]`) directly without waiting for remote
    /// P2P peers (used by `expected_peers == 1` sequential joins such as NET-02, or when all
    /// remote peers depart leaving 1 survivor).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start_solo_dynamic_epoch(
        &mut self,
        target_epoch: u64,
        base_checkpoint: Option<ArenaWorldCheckpoint>,
        reason: &str,
        previous_roster: Vec<PlayerId>,
        previous_host: Option<PlayerId>,
        removed_players: Vec<PlayerId>,
        wait_started_at: Instant,
    ) {
        let local_id = self.local_player_id.expect("local_player_id set");
        let now = Instant::now();
        let room_seed = self.config.effective_room_seed(&self.room_id);
        let prior_counters = self.sim_step_counters();

        self.epoch = target_epoch;
        self.committed_target_epoch = self.committed_target_epoch.max(target_epoch);
        let roster = vec![local_id];
        self.local_roster = Some(roster.clone());
        self.ch1_handshake_complete = true;
        self.p2p_start_triggered = true;
        self.peer_links.clear();
        self.active_proposal = None;
        self.active_recovery = None;
        self.pending_epoch_activation = None;
        self.deferred_epoch_commit = None;
        self.graceful_departures.clear();
        self.locally_disconnected_players.clear();
        self.next_epoch_ch0_buffer.clear();

        let mut app = self.build_headless_app(&self.room_id);
        let base_tick = if let Some(cp) = &base_checkpoint {
            let spawned = restore_world_from_checkpoint(app.world_mut(), cp);
            for (_, entity) in spawned {
                if let Ok(mut e) = app.world_mut().get_entity_mut(entity) {
                    e.insert((
                        lightyear_prediction::rollback::DeterministicPredicted {
                            skip_despawn: true,
                            enable_rollback_after: 0,
                        },
                        super::input::Sr2ActionState::default(),
                        super::input::Sr2InputBuffer::default(),
                        super::input::LocalInputMarker,
                    ));
                }
            }
            cp.tick
        } else {
            let poses = compute_spawn_poses(room_seed, ARENA_HALF_EXTENT, &roster);
            let mut cmds = app.world_mut().commands();
            sr2_arena_avian::spawn_arena_static_geometry(&mut cmds, ARENA_HALF_EXTENT);
            for pose in &poses {
                cmds.spawn((
                    sr2_arena_avian::player_unit_bundle(pose),
                    lightyear_prediction::rollback::DeterministicPredicted {
                        skip_despawn: true,
                        enable_rollback_after: 0,
                    },
                    super::input::Sr2ActionState::default(),
                    super::input::Sr2InputBuffer::default(),
                    super::input::LocalInputMarker,
                ));
            }
            app.world_mut().flush();
            self.local_poses = Some(poses);
            0
        };

        app.world_mut()
            .insert_resource(ArenaSimStepCounters {
                unit_steps: prior_counters.unit_steps,
                physics_steps: prior_counters.physics_steps,
            });

        // Frame 0 warm-up with gate closed so Bevy TimePlugin initializes cleanly.
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
        app.update();

        let origin_raw = app.world().resource::<LocalTimeline>().tick();
        app.insert_resource(SessionOriginTick {
            raw_origin: origin_raw,
            base_gameplay_tick: base_tick,
        });
        app.world_mut()
            .resource_mut::<PredictionManager>()
            .input_rollback_floor = Some(origin_raw);
        let cp_now = capture_world_checkpoint(app.world_mut(), base_tick);
        let snap = project_arena_snapshot(app.world_mut(), base_tick);
        let ext_snap = project_extended_arena_snapshot(app.world_mut(), base_tick);
        let state_hash = canonical_snapshot_hash_hex(&snap);
        let ext_hash = canonical_extended_snapshot_hash_hex(&ext_snap);

        if !self.is_lockstep() {
            // Run one gated FixedMain step so stock Lightyear PredictionHistory captures tick `base_tick`.
            let fixed_dt = self.fixed_tick_duration();
            {
                let world = app.world_mut();
                world.resource_mut::<LockstepTickGate>().allow_sim_step = false;
                set_physics_paused(world, true);
                let _ = world.resource_mut::<ArenaCollisionStats>();
            }
            app.insert_resource(TimeUpdateStrategy::ManualDuration(fixed_dt));
            app.update();
            let post_origin = app.world().resource::<LocalTimeline>().tick();
            app.insert_resource(SessionOriginTick {
                raw_origin: post_origin,
                base_gameplay_tick: base_tick,
            });
            app.world_mut()
                .resource_mut::<PredictionManager>()
                .input_rollback_floor = Some(post_origin);
            let mut journal = app.world_mut().resource_mut::<SessionInputJournal>();
            journal.reset_for_session(self.epoch, post_origin, base_tick, roster.clone());
        }

        // Transfer any buffered transition commands into the new App's LocalCommandInbox.
        self.restore_buffered_commands_into_app(&mut app, &cp_now);

        self.app = Some(app);
        self.p2p_start_tick = Some(Tick(1));
        self.lockstep_executed_tick = base_tick;
        self.lockstep_accumulator = Duration::ZERO;
        self.lockstep_active_pause = None;
        self.staged_effects_by_tick.clear();
        self.staged_checkpoints_by_tick.clear();
        self.tick_first_calculated_at.clear();
        if self.ready_started_at.is_none() {
            self.ready_started_at = Some(now);
        }
        if self.local_initial_hash.is_none() {
            self.local_initial_hash = Some(state_hash.clone());
        }

        self.lockstep_ledger = Some(ContiguousInputLedger::with_base_tick(
            local_id,
            roster.clone(),
            LOCKSTEP_INPUT_REDUNDANCY,
            self.config.lockstep_history_window,
            base_tick,
        ));
        self.confirmed_history.clear_with_base(cp_now.clone());

        self.cached_snapshot = Some(snap);
        self.cached_state_hash = Some(state_hash.clone());
        self.cached_extended_state_hash = Some(ext_hash.clone());
        self.cached_progress = Some(Progress {
            epoch: self.epoch,
            calculated: base_tick,
            confirmed: (base_tick > 0).then_some(base_tick),
        });
        self.state = SessionState::Ready;

        if self.config.input_delay_ticks > 0 {
            self.produce_local_lockstep_inputs_up_to(
                base_tick + u64::from(self.config.input_delay_ticks),
            );
        }

        let wall_ms = self
            .ready_started_at
            .map_or(0, |o| now.saturating_duration_since(o).as_millis() as u64);
        let wait_ms = now.saturating_duration_since(wait_started_at).as_millis() as u64;
        self.push_epoch_transition(EpochTransitionRecord {
            from_epoch: target_epoch.saturating_sub(1),
            to_epoch: target_epoch,
            reason: reason.to_string(),
            activation_tick: base_tick,
            previous_roster,
            new_roster: roster,
            previous_host,
            new_host: Some(local_id),
            added_players: Vec::new(),
            removed_players,
            base_state_hash: cp_now.state_hash,
            base_extended_state_hash: cp_now.extended_state_hash,
            catchup_snapshot_tick: None,
            catchup_replayed_ticks: 0,
            wait_ms,
            recovery_ms: wait_ms,
            wall_ms,
        });

        self.announce_active_room_to_outsiders();
    }

    pub(super) fn restore_buffered_commands_into_app(
        &mut self,
        app: &mut bevy_app::App,
        checkpoint: &ArenaWorldCheckpoint,
    ) {
        let local_id = self.local_player_id;
        let already_applied_in_cp: BTreeSet<u64> = local_id
            .and_then(|lid| checkpoint.players.iter().find(|p| p.id == lid))
            .map(|p| p.recent_order_ids.iter().copied().collect())
            .unwrap_or_default();

        let mut inbox = app.world_mut().resource_mut::<LocalCommandInbox>();
        if let Some(held) = self.transition_held_input.take() {
            inbox.held_input = held;
        } else if let Some(lid) = local_id
            && let Some(p) = checkpoint.players.iter().find(|p| p.id == lid)
        {
            inbox.held_input = p.input;
        }
        for order in self.transition_pending_orders.drain(..) {
            if !already_applied_in_cp.contains(&order.id)
                && !self.published_orders.contains(&(local_id.unwrap_or(0), order.id))
            {
                inbox.pending_orders.push_back(order);
            }
        }
    }

    /// Captures any unconfirmed local one-shot orders from the current `App` / ledger before
    /// tearing down the old `App` during a dynamic transition so zero user orders are lost.
    pub(super) fn preserve_unconfirmed_local_commands(&mut self, confirmed_cutoff: u64) {
        if let Some(ledger) = self.lockstep_ledger.as_ref() {
            for order in ledger.unconfirmed_local_orders_after(confirmed_cutoff) {
                if !self
                    .transition_pending_orders
                    .iter()
                    .any(|o| o.id == order.id)
                {
                    self.transition_pending_orders.push_back(order);
                }
            }
        }
        if let Some(app) = self.app.as_mut() {
            let mut inbox = app.world_mut().resource_mut::<LocalCommandInbox>();
            if self.transition_held_input.is_none() {
                self.transition_held_input = Some(inbox.held_input);
            }
            while let Some(order) = inbox.pending_orders.pop_front() {
                if !self
                    .transition_pending_orders
                    .iter()
                    .any(|o| o.id == order.id)
                {
                    self.transition_pending_orders.push_back(order);
                }
            }
        }
    }

    /// Handles a `ControlMessage::Hello` in dynamic mode when either we or the remote peer is
    /// already in a running room (late join / rejoin detection).
    pub(super) fn handle_dynamic_hello(
        &mut self,
        from_peer: PeerId,
        remote_hs: ControlHandshake,
    ) -> Result<(), SessionError> {
        let remote_id = remote_hs.player_id;

        // Reject duplicate PlayerId collision against a DIFFERENT currently connected PeerId.
        if self.local_player_id == Some(remote_id) {
            let reason = format!("duplicate player_id {remote_id} colliding with local peer");
            if let Some(t) = self.transport.as_mut() {
                t.send_control_to_peer(from_peer, &ControlMessage::Reject { reason: reason.clone() });
            }
            return Err(self.fail_with(SessionError::Rejected(reason)));
        }
        if let Some(t) = self.transport.as_mut() {
            if let Some(existing_peer) = t.peer_for_player(remote_id)
                && existing_peer != from_peer
            {
                let still_in_active_roster = self
                    .local_roster
                    .as_ref()
                    .is_some_and(|r| r.contains(&remote_id));
                // Reject live duplicate PlayerId collisions, while allowing an immediate rejoin
                // from a new PeerId when the old PeerId already gracefully left the active roster.
                if still_in_active_roster && !self.graceful_departures.contains(&remote_id) {
                    let reason = format!(
                        "duplicate active player_id {remote_id} on two PeerIds ({existing_peer:?} vs {from_peer:?})"
                    );
                    t.send_control_to_peer(
                        from_peer,
                        &ControlMessage::Reject {
                            reason: reason.clone(),
                        },
                    );
                    return Ok(());
                }
            }
            t.bind_peer_player_id(from_peer, remote_id);
        }
        self.locally_disconnected_players.remove(&remote_id);

        // Validate session configuration compatibility.
        if let Some(local_hs) = self.build_current_handshake()
            && let Err(reason) = local_hs.check_compatible(&remote_hs)
        {
            if let Some(t) = self.transport.as_mut() {
                t.send_control_to_peer(from_peer, &ControlMessage::Reject { reason: reason.clone() });
            }
            if self.state == SessionState::Connecting {
                return Err(self.fail_with(SessionError::Rejected(reason)));
            }
            // Active room rejects incompatible newcomer without tearing down existing match!
            return Ok(());
        }

        // Always reply with our current Hello (advertising in_progress_epoch if we are Ready).
        if let Some(local_hs) = self.build_current_handshake()
            && let Some(t) = self.transport.as_mut()
        {
            t.send_control_to_peer(from_peer, &ControlMessage::Hello(local_hs));
            self.hello_sent_to.insert(from_peer);
        }

        self.remote_hellos.insert(remote_id, remote_hs.clone());

        // If WE are Connecting and the remote peer advertises an in-progress room epoch,
        // enter (or update) LateJoinClientState instead of initial fixed-roster handshake!
        if self.state == SessionState::Connecting
            && let Some(active_epoch) = remote_hs.in_progress_epoch
            && !remote_hs.active_roster.is_empty()
            && let Some(host_id) = remote_hs.host_id
        {
            let should_update = match &self.late_join_client {
                None => true,
                Some(lj) => active_epoch > lj.known_epoch,
            };
            if should_update {
                self.late_join_client = Some(LateJoinClientState {
                    known_epoch: active_epoch,
                    host_id,
                    active_roster: remote_hs.active_roster.clone(),
                    join_request_sent: false,
                    started_at: Instant::now(),
                    caught_up_checkpoint: None,
                    catchup_snapshot_tick: None,
                    catchup_replayed_ticks: 0,
                });
            }
            self.try_advance_late_join_client()?;
        }

        Ok(())
    }

    /// Drives the connecting late-joiner once it has discovered an active room epoch.
    pub(super) fn try_advance_late_join_client(&mut self) -> Result<(), SessionError> {
        if self.state != SessionState::Connecting {
            return Ok(());
        }
        let Some(local_id) = self.local_player_id else {
            return Ok(());
        };
        let Some(lj) = self.late_join_client.as_mut() else {
            return Ok(());
        };
        if lj.join_request_sent {
            return Ok(());
        }
        // Require full-mesh WebRTC + Hello with EVERY member of the active roster before
        // requesting catch-up so epoch activation has all DataChannels already open!
        let mesh_ready = lj.active_roster.iter().all(|&member| {
            member == local_id
                || (self.remote_hellos.contains_key(&member)
                    && self
                        .transport
                        .as_ref()
                        .is_some_and(|t| t.is_player_connected(member)))
        });
        if !mesh_ready {
            return Ok(());
        }
        let host_id = lj.host_id;
        let known_epoch = lj.known_epoch;
        if let Some(t) = self.transport.as_mut()
            && t.send_control(
                host_id,
                &ControlMessage::JoinRequest {
                    player_id: local_id,
                    known_epoch,
                },
            )
        {
            lj.join_request_sent = true;
        }
        Ok(())
    }

    /// Processes all dynamic-room `ch1` control messages with strict epoch & authority checks.
    pub(super) fn handle_dynamic_control_message(
        &mut self,
        from_peer: PeerId,
        from_player: PlayerId,
        message: ControlMessage,
    ) -> Result<(), SessionError> {
        let _ = from_peer;
        if !self.config.dynamic_membership {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }

        match message {
            ControlMessage::JoinRequest {
                player_id,
                known_epoch,
            } => self.on_join_request(from_player, player_id, known_epoch),

            ControlMessage::JoinCatchupBundle {
                epoch,
                coordinator,
                active_roster,
                snapshot_tick,
                checkpoint,
                command_tail,
                tail_tick,
                tail_state_hash,
                tail_extended_state_hash,
            } => self.on_join_catchup_bundle(
                from_player,
                epoch,
                coordinator,
                active_roster,
                snapshot_tick,
                checkpoint,
                from_wire_tail(command_tail),
                tail_tick,
                tail_state_hash,
                tail_extended_state_hash,
            ),

            ControlMessage::JoinCatchupReady {
                epoch,
                player_id,
                caught_up_tick,
                state_hash,
                extended_state_hash,
            } => self.on_join_catchup_ready(
                from_player,
                epoch,
                player_id,
                caught_up_tick,
                state_hash,
                extended_state_hash,
            ),

            ControlMessage::EpochProposal {
                from_epoch,
                target_epoch,
                coordinator,
                activation_tick,
                next_roster,
                added_players,
                removed_players,
                reason,
            } => self.on_epoch_proposal(
                from_player,
                from_epoch,
                target_epoch,
                coordinator,
                activation_tick,
                next_roster,
                added_players,
                removed_players,
                reason,
            ),

            ControlMessage::EpochRepropose {
                from_epoch,
                target_epoch,
                player_id,
                min_activation_tick,
            } => self.on_epoch_repropose(
                from_player,
                from_epoch,
                target_epoch,
                player_id,
                min_activation_tick,
            ),

            ControlMessage::EpochReady {
                from_epoch,
                target_epoch,
                player_id,
                activation_tick,
                state_hash,
                extended_state_hash,
            } => self.on_epoch_ready(
                from_player,
                from_epoch,
                target_epoch,
                player_id,
                activation_tick,
                state_hash,
                extended_state_hash,
            ),

            ControlMessage::EpochCommit {
                from_epoch,
                target_epoch,
                coordinator,
                activation_tick,
                next_roster,
                next_host_id,
                added_players,
                removed_players,
                reason,
                pre_change_state_hash,
                pre_change_extended_state_hash,
                base_checkpoint,
                catchup_delta_tail,
            } => self.on_epoch_commit(
                from_player,
                from_epoch,
                target_epoch,
                coordinator,
                activation_tick,
                next_roster,
                next_host_id,
                added_players,
                removed_players,
                reason,
                pre_change_state_hash,
                pre_change_extended_state_hash,
                base_checkpoint,
                from_wire_tail(catchup_delta_tail),
            ),

            ControlMessage::Leaving { epoch, player_id } => {
                self.on_peer_leaving(from_player, epoch, player_id)
            }

            ControlMessage::RecoveryState {
                from_epoch,
                target_epoch,
                player_id,
                departed_players,
                max_confirmed_tick,
                recent_hashes,
                checkpoint_at_max,
                recent_confirmed_inputs,
            } => self.on_recovery_state(
                from_player,
                from_epoch,
                target_epoch,
                player_id,
                departed_players,
                max_confirmed_tick,
                recent_hashes,
                checkpoint_at_max,
                from_wire_tail(recent_confirmed_inputs),
            ),

            ControlMessage::Hello(_)
            | ControlMessage::RosterConfirm { .. }
            | ControlMessage::Reject { .. } => Ok(()),
        }
    }

    fn on_join_request(
        &mut self,
        from_player: PlayerId,
        player_id: PlayerId,
        known_epoch: u64,
    ) -> Result<(), SessionError> {
        if from_player != player_id {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }
        if self.state != SessionState::Ready || !self.is_host() {
            // Non-coordinator ignores JoinRequest (only elected room coordinator admits newcomers).
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }
        if known_epoch < self.epoch {
            self.dynamic_stats.stale_epoch_ch1_dropped += 1;
            // Re-announce current active epoch so the joiner updates its known_epoch.
            self.announce_active_room_to_outsiders();
            return Ok(());
        }
        if known_epoch > self.epoch {
            self.dynamic_stats.stale_epoch_ch1_dropped += 1;
            return Ok(());
        }
        if self
            .local_roster
            .as_ref()
            .is_some_and(|r| r.contains(&player_id))
        {
            return Ok(());
        }
        if self.is_epoch_transition_in_progress() {
            // Queue until the current transition finishes, then onboard cleanly.
            self.pending_join_queue.insert(player_id);
            return Ok(());
        }
        self.send_catchup_bundle_to_joiner(player_id)
    }

    pub(super) fn send_catchup_bundle_to_joiner(
        &mut self,
        joiner_id: PlayerId,
    ) -> Result<(), SessionError> {
        let Some(local_id) = self.local_player_id else {
            return Ok(());
        };
        let active_roster = self.local_roster.clone().unwrap_or_default();
        let Some(bundle) = self.confirmed_history.build_catchup_bundle() else {
            // Wait until at least the base checkpoint exists in confirmed_history.
            self.pending_join_queue.insert(joiner_id);
            return Ok(());
        };

        let msg = ControlMessage::JoinCatchupBundle {
            epoch: self.epoch,
            coordinator: local_id,
            active_roster,
            snapshot_tick: bundle.snapshot_tick,
            checkpoint: bundle.checkpoint,
            command_tail: to_wire_tail(bundle.command_tail),
            tail_tick: bundle.tail_tick,
            tail_state_hash: bundle.tail_state_hash.clone(),
            tail_extended_state_hash: bundle.tail_extended_state_hash.clone(),
        };
        if let Some(t) = self.transport.as_mut()
            && t.send_control(joiner_id, &msg)
        {
            self.outstanding_catchups.insert(
                joiner_id,
                (bundle.tail_tick, bundle.tail_state_hash, bundle.tail_extended_state_hash),
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn on_join_catchup_bundle(
        &mut self,
        from_player: PlayerId,
        epoch: u64,
        coordinator: PlayerId,
        active_roster: Vec<PlayerId>,
        snapshot_tick: u64,
        checkpoint: ArenaWorldCheckpoint,
        command_tail: Vec<(u64, BTreeMap<PlayerId, TickInput>)>,
        tail_tick: u64,
        tail_state_hash: String,
        tail_extended_state_hash: String,
    ) -> Result<(), SessionError> {
        if self.state != SessionState::Connecting {
            self.dynamic_stats.stale_epoch_ch1_dropped += 1;
            return Ok(());
        }
        let Some(local_id) = self.local_player_id else {
            return Ok(());
        };
        let Some(lj) = self.late_join_client.as_mut() else {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        };
        // Strict coordinator authorization: only the elected host of active_roster may send catch-up.
        let expected_host = elect_room_coordinator(&active_roster);
        if from_player != coordinator
            || expected_host != Some(coordinator)
            || coordinator != lj.host_id
        {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }
        if epoch != lj.known_epoch {
            self.dynamic_stats.stale_epoch_ch1_dropped += 1;
            return Ok(());
        }
        if checkpoint.tick != snapshot_tick || checkpoint.roster() != active_roster {
            let reason = format!(
                "invalid catch-up checkpoint metadata: snap_tick={snapshot_tick} cp_tick={} cp_roster={:?} expected={active_roster:?}",
                checkpoint.tick,
                checkpoint.roster()
            );
            return Err(self.fail_with(SessionError::Rejected(reason)));
        }

        // Verify checkpoint integrity & deterministically replay command_tail through Bevy+Avian!
        let (replayed_cp, _applied_orders) = match replay_checkpoint_tail(&checkpoint, &command_tail)
        {
            Ok(res) => res,
            Err(err) => {
                let reason = format!("late-join catch-up verification failed: {err}");
                if let Some(t) = self.transport.as_mut() {
                    t.send_control(coordinator, &ControlMessage::Reject { reason: reason.clone() });
                }
                return Err(self.fail_with(SessionError::Rejected(reason)));
            }
        };

        if replayed_cp.tick != tail_tick
            || replayed_cp.state_hash != tail_state_hash
            || replayed_cp.extended_state_hash != tail_extended_state_hash
        {
            let reason = format!(
                "late-join catch-up hash mismatch at tail_tick={tail_tick}: \
                 local=({},{}) expected=({tail_state_hash},{tail_extended_state_hash})",
                replayed_cp.state_hash, replayed_cp.extended_state_hash
            );
            if let Some(t) = self.transport.as_mut() {
                t.send_control(coordinator, &ControlMessage::Reject { reason: reason.clone() });
            }
            return Err(self.fail_with(SessionError::Rejected(reason)));
        }

        let replayed_count = command_tail.len() as u64;
        lj.caught_up_checkpoint = Some(replayed_cp);
        lj.catchup_snapshot_tick = Some(snapshot_tick);
        lj.catchup_replayed_ticks += replayed_count;

        if let Some(t) = self.transport.as_mut() {
            t.send_control(
                coordinator,
                &ControlMessage::JoinCatchupReady {
                    epoch,
                    player_id: local_id,
                    caught_up_tick: tail_tick,
                    state_hash: tail_state_hash,
                    extended_state_hash: tail_extended_state_hash,
                },
            );
        }
        Ok(())
    }

    fn on_join_catchup_ready(
        &mut self,
        from_player: PlayerId,
        epoch: u64,
        player_id: PlayerId,
        caught_up_tick: u64,
        state_hash: String,
        extended_state_hash: String,
    ) -> Result<(), SessionError> {
        if from_player != player_id {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }
        if self.state != SessionState::Ready || !self.is_host() {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }
        if epoch != self.epoch {
            self.dynamic_stats.stale_epoch_ch1_dropped += 1;
            return Ok(());
        }
        let Some((expected_tick, expected_sh, expected_eh)) =
            self.outstanding_catchups.remove(&player_id)
        else {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        };
        if caught_up_tick != expected_tick
            || state_hash != expected_sh
            || extended_state_hash != expected_eh
        {
            let reason = format!(
                "joiner {player_id} reported mismatched catch-up hash at tick {caught_up_tick} (expected tick {expected_tick})"
            );
            if let Some(t) = self.transport.as_mut() {
                t.send_control(player_id, &ControlMessage::Reject { reason: reason.clone() });
            }
            return Ok(());
        }

        if self.is_epoch_transition_in_progress() {
            self.pending_join_queue.insert(player_id);
            return Ok(());
        }

        // Propose single agreed activation tick for `epoch + 1` with `player_id` added.
        let local_id = self.local_player_id.expect("local_player_id set");
        let active_roster = self.local_roster.clone().unwrap_or_default();
        let mut next_roster = active_roster.clone();
        next_roster.push(player_id);
        next_roster.sort_unstable();
        next_roster.dedup();

        let lead = u64::from(self.config.input_delay_ticks).saturating_add(3).max(4);
        let activation_tick = self
            .lockstep_executed_tick
            .max(caught_up_tick)
            .saturating_add(lead);
        // Never commit an epoch whose required command tail has already aged out.
        // A slow newcomer can retry from a fresh checkpoint while the room keeps playing.
        if activation_tick.saturating_sub(caught_up_tick) > self.config.lockstep_history_window as u64 {
            return self.send_catchup_bundle_to_joiner(player_id);
        }
        let target_epoch = self.epoch + 1;
        let reason = if self.previously_departed_players.contains(&player_id) {
            "rejoin".to_string()
        } else {
            "late_join".to_string()
        };

        let mut joiner_tail_ticks = BTreeMap::new();
        joiner_tail_ticks.insert(player_id, caught_up_tick);

        self.active_proposal = Some(ActiveEpochProposal {
            from_epoch: self.epoch,
            target_epoch,
            coordinator: local_id,
            activation_tick,
            next_roster: next_roster.clone(),
            added_players: vec![player_id],
            removed_players: Vec::new(),
            reason: reason.clone(),
            started_at: Instant::now(),
            repropose_attempts: 0,
            ready_acks: BTreeMap::new(),
            local_ready_sent: false,
            joiner_tail_ticks,
        });

        let msg = ControlMessage::EpochProposal {
            from_epoch: self.epoch,
            target_epoch,
            coordinator: local_id,
            activation_tick,
            next_roster: next_roster.clone(),
            added_players: vec![player_id],
            removed_players: Vec::new(),
            reason,
        };
        if let Some(t) = self.transport.as_mut() {
            for &peer in &next_roster {
                if peer != local_id {
                    t.send_control(peer, &msg);
                }
            }
        }
        self.try_progress_active_proposal()?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn on_epoch_proposal(
        &mut self,
        from_player: PlayerId,
        from_epoch: u64,
        target_epoch: u64,
        coordinator: PlayerId,
        activation_tick: u64,
        next_roster: Vec<PlayerId>,
        added_players: Vec<PlayerId>,
        removed_players: Vec<PlayerId>,
        reason: String,
    ) -> Result<(), SessionError> {
        // Late joiner (Connecting) just verifies coordinator authority and waits for EpochCommit.
        if self.state == SessionState::Connecting {
            if let Some(lj) = &self.late_join_client
                && from_player == coordinator
                && coordinator == lj.host_id
                && from_epoch == lj.known_epoch
                && target_epoch == from_epoch + 1
            {
                return Ok(());
            }
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }

        if self.state != SessionState::Ready {
            return Ok(());
        }
        if from_epoch != self.epoch || target_epoch != self.epoch + 1 {
            self.dynamic_stats.stale_epoch_ch1_dropped += 1;
            return Ok(());
        }
        // Strict anti-usurpation: ONLY the current active room coordinator may propose!
        if from_player != coordinator || self.host_player_id() != Some(coordinator) {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }

        let local_id = self.local_player_id.expect("local_player_id set");

        // If we already executed beyond `activation_tick`, request coordinator to bump it!
        if self.lockstep_executed_tick > activation_tick {
            let min_tick = self
                .lockstep_executed_tick
                .saturating_add(u64::from(self.config.input_delay_ticks).max(2));
            if let Some(t) = self.transport.as_mut() {
                t.send_control(
                    coordinator,
                    &ControlMessage::EpochRepropose {
                        from_epoch,
                        target_epoch,
                        player_id: local_id,
                        min_activation_tick: min_tick,
                    },
                );
            }
            return Ok(());
        }

        self.active_proposal = Some(ActiveEpochProposal {
            from_epoch,
            target_epoch,
            coordinator,
            activation_tick,
            next_roster,
            added_players,
            removed_players,
            reason,
            started_at: Instant::now(),
            repropose_attempts: 0,
            ready_acks: BTreeMap::new(),
            local_ready_sent: false,
            joiner_tail_ticks: BTreeMap::new(),
        });

        self.try_progress_active_proposal()
    }

    fn on_epoch_repropose(
        &mut self,
        from_player: PlayerId,
        from_epoch: u64,
        target_epoch: u64,
        player_id: PlayerId,
        min_activation_tick: u64,
    ) -> Result<(), SessionError> {
        if from_player != player_id
            || !self
                .local_roster
                .as_ref()
                .is_some_and(|r| r.contains(&player_id))
        {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }
        if !self.is_host() || from_epoch != self.epoch {
            self.dynamic_stats.stale_epoch_ch1_dropped += 1;
            return Ok(());
        }
        let local_id = self.local_player_id.expect("local_player_id set");
        let Some(prop) = self.active_proposal.as_mut() else {
            return Ok(());
        };
        if prop.target_epoch != target_epoch {
            return Ok(());
        }
        if prop.repropose_attempts >= 6 {
            let reason = "failed to agree on epoch activation tick after 6 repropose attempts".to_string();
            return Err(self.fail_with(SessionError::Connection(reason)));
        }
        let bumped = min_activation_tick
            .max(self.lockstep_executed_tick)
            .saturating_add(3);
        if bumped <= prop.activation_tick {
            return Ok(());
        }
        prop.activation_tick = bumped;
        prop.repropose_attempts += 1;
        prop.ready_acks.clear();
        prop.local_ready_sent = false;

        let msg = ControlMessage::EpochProposal {
            from_epoch: prop.from_epoch,
            target_epoch: prop.target_epoch,
            coordinator: local_id,
            activation_tick: prop.activation_tick,
            next_roster: prop.next_roster.clone(),
            added_players: prop.added_players.clone(),
            removed_players: prop.removed_players.clone(),
            reason: prop.reason.clone(),
        };
        let targets = prop.next_roster.clone();
        if let Some(t) = self.transport.as_mut() {
            for peer in targets {
                if peer != local_id {
                    t.send_control(peer, &msg);
                }
            }
        }
        self.try_progress_active_proposal()
    }

    #[allow(clippy::too_many_arguments)]
    fn on_epoch_ready(
        &mut self,
        from_player: PlayerId,
        from_epoch: u64,
        target_epoch: u64,
        player_id: PlayerId,
        activation_tick: u64,
        state_hash: String,
        extended_state_hash: String,
    ) -> Result<(), SessionError> {
        if from_player != player_id
            || !self
                .local_roster
                .as_ref()
                .is_some_and(|r| r.contains(&player_id))
        {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }
        if !self.is_host() || from_epoch != self.epoch {
            self.dynamic_stats.stale_epoch_ch1_dropped += 1;
            return Ok(());
        }
        if let Some(prop) = self.active_proposal.as_mut()
            && prop.target_epoch == target_epoch
            && prop.activation_tick == activation_tick
        {
            prop.ready_acks
                .insert(player_id, (state_hash, extended_state_hash));
        }
        self.try_progress_active_proposal()
    }

    /// Checks whether this peer has reached & confirmed `active_proposal.activation_tick`, sends
    /// `EpochReady`, and (on the coordinator) verifies every active peer's hashes before
    /// broadcasting `EpochCommit`.
    pub(super) fn try_progress_active_proposal(&mut self) -> Result<(), SessionError> {
        if self.state != SessionState::Ready || self.pending_epoch_activation.is_some() {
            return Ok(());
        }
        let Some(local_id) = self.local_player_id else {
            return Ok(());
        };
        let Some(prop_snapshot) = self.active_proposal.clone() else {
            return Ok(());
        };

        let confirmed = self.cached_progress.and_then(|p| p.confirmed).unwrap_or(0);
        if self.lockstep_executed_tick < prop_snapshot.activation_tick
            || confirmed < prop_snapshot.activation_tick
        {
            return Ok(());
        }

        let Some(cp_at_act) = self
            .confirmed_history
            .checkpoint_at(prop_snapshot.activation_tick)
            .cloned()
        else {
            return Err(self.fail_with(SessionError::Connection(format!(
                "missing confirmed checkpoint at activation_tick={}",
                prop_snapshot.activation_tick
            ))));
        };

        if !prop_snapshot.local_ready_sent {
            if let Some(prop) = self.active_proposal.as_mut() {
                prop.local_ready_sent = true;
                prop.ready_acks.insert(
                    local_id,
                    (
                        cp_at_act.state_hash.clone(),
                        cp_at_act.extended_state_hash.clone(),
                    ),
                );
            }
            if !self.is_host()
                && let Some(t) = self.transport.as_mut()
            {
                t.send_control(
                    prop_snapshot.coordinator,
                    &ControlMessage::EpochReady {
                        from_epoch: prop_snapshot.from_epoch,
                        target_epoch: prop_snapshot.target_epoch,
                        player_id: local_id,
                        activation_tick: prop_snapshot.activation_tick,
                        state_hash: cp_at_act.state_hash.clone(),
                        extended_state_hash: cp_at_act.extended_state_hash.clone(),
                    },
                );
            }
        }

        if !self.is_host() {
            return Ok(());
        }

        let active_roster = self.local_roster.clone().unwrap_or_default();
        let prop = self.active_proposal.clone().expect("active_proposal set");
        if self.committed_target_epoch >= prop.target_epoch {
            return Ok(());
        }
        if !active_roster.iter().all(|id| prop.ready_acks.contains_key(id)) {
            return Ok(());
        }

        // Cross-check EVERY active peer's state_hash and extended_state_hash at activation_tick!
        for (&peer_id, (sh, eh)) in &prop.ready_acks {
            if sh != &cp_at_act.state_hash || eh != &cp_at_act.extended_state_hash {
                let reason = format!(
                    "epoch {} -> {} activation hash mismatch at tick {} from peer {peer_id}: \
                     coord=({},{}) peer=({sh},{eh})",
                    prop.from_epoch,
                    prop.target_epoch,
                    prop.activation_tick,
                    cp_at_act.state_hash,
                    cp_at_act.extended_state_hash
                );
                if let Some(t) = self.transport.as_mut() {
                    for &p in &prop.next_roster {
                        if p != local_id {
                            t.send_control(p, &ControlMessage::Reject { reason: reason.clone() });
                        }
                    }
                }
                return Err(self.fail_with(SessionError::Rejected(reason)));
            }
        }

        // Extract exact delta tail for any newly joining peer from its verified tail_tick up to activation_tick.
        let earliest_joiner_tail = prop
            .joiner_tail_ticks
            .values()
            .copied()
            .min()
            .unwrap_or(prop.activation_tick);
        let Some(delta_tail) = self
            .confirmed_history
            .command_tail(earliest_joiner_tail, prop.activation_tick)
        else {
            return Err(self.fail_with(SessionError::Connection(format!(
                "missing confirmed command tail ({earliest_joiner_tail}..={}) for late-join activation",
                prop.activation_tick
            ))));
        };

        let base_checkpoint = apply_roster_changes_to_checkpoint(
            &cp_at_act,
            prop.target_epoch,
            &prop.added_players,
            &prop.removed_players,
        );
        let next_host_id = elect_room_coordinator(&prop.next_roster).expect("non-empty next_roster");

        let commit_msg = ControlMessage::EpochCommit {
            from_epoch: prop.from_epoch,
            target_epoch: prop.target_epoch,
            coordinator: local_id,
            activation_tick: prop.activation_tick,
            next_roster: prop.next_roster.clone(),
            next_host_id,
            added_players: prop.added_players.clone(),
            removed_players: prop.removed_players.clone(),
            reason: prop.reason.clone(),
            pre_change_state_hash: cp_at_act.state_hash.clone(),
            pre_change_extended_state_hash: cp_at_act.extended_state_hash.clone(),
            base_checkpoint: base_checkpoint.clone(),
            catchup_delta_tail: to_wire_tail(delta_tail.clone()),
        };

        self.committed_target_epoch = prop.target_epoch;
        if let Some(t) = self.transport.as_mut() {
            for &peer in &prop.next_roster {
                if peer != local_id {
                    t.send_control(peer, &commit_msg);
                }
            }
        }

        self.begin_epoch_activation(
            prop.from_epoch,
            prop.target_epoch,
            prop.activation_tick,
            prop.next_roster,
            next_host_id,
            prop.added_players,
            prop.removed_players,
            prop.reason,
            base_checkpoint,
            None,
            0,
            prop.started_at,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn on_epoch_commit(
        &mut self,
        from_player: PlayerId,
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
        catchup_delta_tail: Vec<(u64, BTreeMap<PlayerId, TickInput>)>,
    ) -> Result<(), SessionError> {
        let Some(local_id) = self.local_player_id else {
            return Ok(());
        };
        if !next_roster.contains(&local_id) {
            return Ok(());
        }
        if from_player != coordinator {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }
        if !added_players.is_empty() && !removed_players.is_empty() {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }
        let mut sorted_roster = next_roster.clone();
        sorted_roster.sort_unstable();
        sorted_roster.dedup();
        if sorted_roster != next_roster || next_roster.is_empty() {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }
        if let Err(err) = base_checkpoint.verify_integrity() {
            let msg = format!("received corrupted base_checkpoint in EpochCommit: {err}");
            return Err(self.fail_with(SessionError::Rejected(msg)));
        }
        if base_checkpoint.tick != activation_tick || base_checkpoint.roster() != next_roster {
            let msg = format!(
                "EpochCommit checkpoint mismatch: cp_tick={} act_tick={activation_tick} cp_roster={:?} next_roster={next_roster:?}",
                base_checkpoint.tick,
                base_checkpoint.roster()
            );
            return Err(self.fail_with(SessionError::Rejected(msg)));
        }
        if elect_room_coordinator(&next_roster) != Some(next_host_id) {
            let msg = format!("EpochCommit invalid next_host_id {next_host_id} for {next_roster:?}");
            return Err(self.fail_with(SessionError::Rejected(msg)));
        }

        // Case A: Late-joining newcomer (currently Connecting) verifies delta catch-up up to activation_tick!
        if self.state == SessionState::Connecting {
            let Some(lj) = self.late_join_client.clone() else {
                self.dynamic_stats.unauthorized_ch1_dropped += 1;
                return Ok(());
            };
            if coordinator != lj.host_id
                || from_epoch != lj.known_epoch
                || target_epoch != from_epoch + 1
                || !removed_players.is_empty()
                || !added_players.contains(&local_id)
            {
                self.dynamic_stats.unauthorized_ch1_dropped += 1;
                return Ok(());
            }
            let mut expected_join_roster = lj.active_roster.clone();
            expected_join_roster.extend(added_players.iter().copied());
            expected_join_roster.sort_unstable();
            expected_join_roster.dedup();
            if next_roster != expected_join_roster {
                self.dynamic_stats.unauthorized_ch1_dropped += 1;
                return Ok(());
            }
            let Some(caught_up_cp) = lj.caught_up_checkpoint else {
                let msg = "received EpochCommit before completing initial catch-up bundle".to_string();
                return Err(self.fail_with(SessionError::Rejected(msg)));
            };

            let relevant_delta: Vec<(u64, BTreeMap<PlayerId, TickInput>)> = catchup_delta_tail
                .into_iter()
                .filter(|(t, _)| *t > caught_up_cp.tick && *t <= activation_tick)
                .collect();
            let delta_len = relevant_delta.len() as u64;
            let (pre_join_cp, _applied) =
                match replay_checkpoint_tail(&caught_up_cp, &relevant_delta) {
                    Ok(r) => r,
                    Err(err) => {
                        return Err(self.fail_with(SessionError::Rejected(format!(
                            "late-join delta catch-up failed: {err}"
                        ))));
                    }
                };

            if pre_join_cp.tick != activation_tick
                || pre_join_cp.state_hash != pre_change_state_hash
                || pre_join_cp.extended_state_hash != pre_change_extended_state_hash
            {
                return Err(self.fail_with(SessionError::Rejected(format!(
                    "late-join delta catch-up hash mismatch at activation_tick={activation_tick}: \
                     local=({},{}) expected=({pre_change_state_hash},{pre_change_extended_state_hash})",
                    pre_join_cp.state_hash, pre_join_cp.extended_state_hash
                ))));
            }

            // Independently verify deterministic roster mutation matches coordinator's base_checkpoint!
            let expected_base = apply_roster_changes_to_checkpoint(
                &pre_join_cp,
                target_epoch,
                &added_players,
                &removed_players,
            );
            if expected_base.state_hash != base_checkpoint.state_hash
                || expected_base.extended_state_hash != base_checkpoint.extended_state_hash
            {
                return Err(self.fail_with(SessionError::Rejected(
                    "EpochCommit base_checkpoint hash mismatch against local deterministic join mutation"
                        .to_string(),
                )));
            }

            self.committed_target_epoch = target_epoch;
            return self.begin_epoch_activation(
                from_epoch,
                target_epoch,
                activation_tick,
                next_roster,
                next_host_id,
                added_players,
                removed_players,
                reason,
                base_checkpoint,
                lj.catchup_snapshot_tick,
                lj.catchup_replayed_ticks + delta_len,
                lj.started_at,
            );
        }

        // Case B: Already active Ready member (late-join member OR crash/leave/host-migration survivor).
        if self.state != SessionState::Ready {
            return Ok(());
        }
        if from_epoch != self.epoch || target_epoch != self.epoch + 1 {
            self.dynamic_stats.stale_epoch_ch1_dropped += 1;
            return Ok(());
        }
        if self.committed_target_epoch >= target_epoch {
            self.dynamic_stats.stale_epoch_ch1_dropped += 1;
            return Ok(());
        }

        let current_roster = self.local_roster.clone().unwrap_or_default();
        let is_removal_transition = !removed_players.is_empty();
        if is_removal_transition {
            let removed_set: BTreeSet<PlayerId> = removed_players.iter().copied().collect();
            if removed_set.len() != removed_players.len()
                || removed_set.contains(&local_id)
                || !removed_set.iter().all(|id| current_roster.contains(id))
            {
                self.dynamic_stats.unauthorized_ch1_dropped += 1;
                return Ok(());
            }
            let expected_survivors: Vec<PlayerId> = current_roster
                .iter()
                .copied()
                .filter(|id| !removed_set.contains(id))
                .collect();
            if elect_room_coordinator(&expected_survivors) != Some(coordinator)
                || next_roster != expected_survivors
                || next_host_id != coordinator
            {
                self.dynamic_stats.unauthorized_ch1_dropped += 1;
                return Ok(());
            }

            // Require local proof of departure for EVERY removed player (never accept arbitrary
            // eviction of a live host or peer on another peer's say-so). If the commit raced
            // slightly ahead of our local WebRTC PeerDisconnected event, defer briefly without
            // mutating state or publishing events.
            let all_locally_departed = removed_set
                .iter()
                .all(|&id| self.is_locally_confirmed_departed(id));
            if !all_locally_departed {
                let replace = self.deferred_epoch_commit.as_ref().is_none_or(|d| {
                    d.from_epoch == from_epoch
                        && d.target_epoch == target_epoch
                        && d.coordinator == coordinator
                });
                if replace {
                    self.deferred_epoch_commit = Some(DeferredEpochCommit {
                        received_at: Instant::now(),
                        from_player,
                        from_epoch,
                        target_epoch,
                        coordinator,
                        activation_tick,
                        next_roster,
                        next_host_id,
                        added_players,
                        removed_players,
                        reason,
                        pre_change_state_hash,
                        pre_change_extended_state_hash,
                        base_checkpoint,
                        catchup_delta_tail,
                    });
                } else {
                    self.dynamic_stats.unauthorized_ch1_dropped += 1;
                }
                return Ok(());
            }

            // Enforce local split-brain quorum protection before accepting any removal commit.
            if let RecoveryQuorumOutcome::InsufficientQuorum {
                surviving_count,
                effective_base_count,
                ungraceful_departed,
            } = evaluate_recovery_quorum(&current_roster, &removed_set, &self.graceful_departures)
            {
                return Err(self.fail_with(SessionError::Connection(format!(
                    "refusing removal EpochCommit {from_epoch} -> {target_epoch} without strict majority \
                     (surviving={surviving_count} of effective_base={effective_base_count}, ungraceful={ungraceful_departed:?})"
                ))));
            }
        } else {
            if self.host_player_id() != Some(coordinator) || added_players.is_empty() {
                self.dynamic_stats.unauthorized_ch1_dropped += 1;
                return Ok(());
            }
            let added_set: BTreeSet<PlayerId> = added_players.iter().copied().collect();
            if added_set.len() != added_players.len()
                || added_set.iter().any(|id| current_roster.contains(id))
            {
                self.dynamic_stats.unauthorized_ch1_dropped += 1;
                return Ok(());
            }
            let mut expected_next = current_roster.clone();
            expected_next.extend(added_players.iter().copied());
            expected_next.sort_unstable();
            expected_next.dedup();
            if next_roster != expected_next {
                self.dynamic_stats.unauthorized_ch1_dropped += 1;
                return Ok(());
            }
            // Active members must only accept a late-join commit matching the agreed proposal.
            let proposal_ok = self.active_proposal.as_ref().is_some_and(|p| {
                p.from_epoch == from_epoch
                    && p.target_epoch == target_epoch
                    && p.coordinator == coordinator
                    && p.activation_tick == activation_tick
                    && p.next_roster == next_roster
                    && p.added_players == added_players
            });
            if !proposal_ok {
                self.dynamic_stats.unauthorized_ch1_dropped += 1;
                return Ok(());
            }
        }

        self.apply_validated_ready_epoch_commit(
            from_epoch,
            target_epoch,
            activation_tick,
            next_roster,
            next_host_id,
            added_players,
            removed_players,
            reason,
            pre_change_state_hash,
            pre_change_extended_state_hash,
            base_checkpoint,
            catchup_delta_tail,
        )
    }

    /// Re-evaluates a briefly deferred removal `EpochCommit` once local departure notifications
    /// arrive, or drops it as unauthorized if any removed peer stays live past the grace window.
    pub(super) fn try_apply_deferred_epoch_commit(&mut self) -> Result<(), SessionError> {
        let Some(deferred) = self.deferred_epoch_commit.clone() else {
            return Ok(());
        };
        if self.state != SessionState::Ready
            || deferred.from_epoch != self.epoch
            || deferred.target_epoch != self.epoch + 1
            || self.committed_target_epoch >= deferred.target_epoch
        {
            self.deferred_epoch_commit = None;
            return Ok(());
        }
        let all_locally_departed = deferred
            .removed_players
            .iter()
            .all(|&id| self.is_locally_confirmed_departed(id));
        if all_locally_departed {
            self.deferred_epoch_commit = None;
            return self.on_epoch_commit(
                deferred.from_player,
                deferred.from_epoch,
                deferred.target_epoch,
                deferred.coordinator,
                deferred.activation_tick,
                deferred.next_roster,
                deferred.next_host_id,
                deferred.added_players,
                deferred.removed_players,
                deferred.reason,
                deferred.pre_change_state_hash,
                deferred.pre_change_extended_state_hash,
                deferred.base_checkpoint,
                deferred.catchup_delta_tail,
            );
        }
        let grace = self
            .config
            .epoch_transition_timeout
            .min(DEFERRED_EPOCH_COMMIT_GRACE);
        if Instant::now().saturating_duration_since(deferred.received_at) >= grace {
            // Removed peer(s) remained locally live past grace -> reject unauthorized eviction!
            self.deferred_epoch_commit = None;
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
        }
        Ok(())
    }

    /// Validates pre-change checkpoint, contiguous recovery tail, and deterministic `base_checkpoint`
    /// completely BEFORE publishing any recovery tail events/ticks or mutating epoch state.
    #[allow(clippy::too_many_arguments)]
    fn apply_validated_ready_epoch_commit(
        &mut self,
        from_epoch: u64,
        target_epoch: u64,
        activation_tick: u64,
        next_roster: Vec<PlayerId>,
        next_host_id: PlayerId,
        added_players: Vec<PlayerId>,
        removed_players: Vec<PlayerId>,
        reason: String,
        pre_change_state_hash: String,
        pre_change_extended_state_hash: String,
        base_checkpoint: ArenaWorldCheckpoint,
        catchup_delta_tail: Vec<(u64, BTreeMap<PlayerId, TickInput>)>,
    ) -> Result<(), SessionError> {
        // NEVER roll back an already-confirmed tick!
        let local_confirmed = self.cached_progress.and_then(|p| p.confirmed).unwrap_or(0);
        if activation_tick < local_confirmed {
            return Err(self.fail_with(SessionError::Rejected(format!(
                "EpochCommit activation_tick={activation_tick} would roll back local confirmed tick {local_confirmed}"
            ))));
        }

        type PendingTailPublish = (
            ArenaWorldCheckpoint,
            Vec<(u64, BTreeMap<PlayerId, TickInput>)>,
            Vec<sr2_arena_avian::AppliedOrderRecord>,
        );
        let mut pending_tail_publish: Option<PendingTailPublish> = None;

        let pre_change_cp = if let Some(cp) = self.confirmed_history.checkpoint_at(activation_tick) {
            cp.clone()
        } else if local_confirmed < activation_tick {
            let Some(local_base) = self.confirmed_history.checkpoint_at(local_confirmed).cloned()
            else {
                return Err(self.fail_with(SessionError::Connection(format!(
                    "missing local confirmed checkpoint at tick {local_confirmed} during recovery to {activation_tick}"
                ))));
            };
            let tail: Vec<(u64, BTreeMap<PlayerId, TickInput>)> = catchup_delta_tail
                .iter()
                .filter(|(t, _)| *t > local_confirmed && *t <= activation_tick)
                .cloned()
                .collect();
            let expected_tail_len = (activation_tick - local_confirmed) as usize;
            if tail.len() != expected_tail_len {
                return Err(self.fail_with(SessionError::Rejected(format!(
                    "incomplete recovery tail in EpochCommit: expected {expected_tail_len} ticks ({}..={activation_tick}), got {}",
                    local_confirmed + 1,
                    tail.len()
                ))));
            }
            let (replayed_cp, applied_orders) =
                replay_checkpoint_tail(&local_base, &tail).map_err(|err| {
                    self.fail_with(SessionError::Rejected(format!(
                        "recovery tail replay failed ({local_confirmed}..={activation_tick}): {err}"
                    )))
                })?;
            if replayed_cp.tick != activation_tick {
                return Err(self.fail_with(SessionError::Rejected(format!(
                    "recovery tail replay ended at tick {} != activation_tick={activation_tick}",
                    replayed_cp.tick
                ))));
            }
            pending_tail_publish = Some((local_base, tail, applied_orders));
            replayed_cp
        } else {
            return Err(self.fail_with(SessionError::Connection(format!(
                "missing local confirmed checkpoint at activation_tick={activation_tick} (local_confirmed={local_confirmed})"
            ))));
        };

        if pre_change_cp.state_hash != pre_change_state_hash
            || pre_change_cp.extended_state_hash != pre_change_extended_state_hash
        {
            return Err(self.fail_with(SessionError::Rejected(format!(
                "EpochCommit pre-change hash mismatch at tick {activation_tick}: \
                 local=({},{}) commit=({pre_change_state_hash},{pre_change_extended_state_hash})",
                pre_change_cp.state_hash, pre_change_cp.extended_state_hash
            ))));
        }

        let expected_base = apply_roster_changes_to_checkpoint(
            &pre_change_cp,
            target_epoch,
            &added_players,
            &removed_players,
        );
        if expected_base.state_hash != base_checkpoint.state_hash
            || expected_base.extended_state_hash != base_checkpoint.extended_state_hash
        {
            return Err(self.fail_with(SessionError::Rejected(
                "EpochCommit base_checkpoint hash mismatch against local deterministic roster change"
                    .to_string(),
            )));
        }

        // Validation succeeded completely: NOW publish any recovered tail orders/ticks exact-once!
        if let Some((local_base, tail, applied_orders)) = pending_tail_publish {
            self.publish_recovery_tail_orders_and_ticks(&local_base, &tail, applied_orders)?;
        }

        let wait_started = self
            .active_recovery
            .as_ref()
            .map(|r| r.started_at)
            .or_else(|| self.active_proposal.as_ref().map(|p| p.started_at))
            .unwrap_or_else(Instant::now);

        self.committed_target_epoch = target_epoch;
        self.begin_epoch_activation(
            from_epoch,
            target_epoch,
            activation_tick,
            next_roster,
            next_host_id,
            added_players,
            removed_players,
            reason,
            base_checkpoint,
            None,
            0,
            wait_started,
        )
    }

    /// Emits exact-once `GameEvent::OrderApplied` and confirmed `LockstepTickRecord`s for any
    /// confirmed recovery tail ticks `(local_confirmed+1 ..= activation_tick)` replayed by a
    /// slightly trailing survivor during crash/host-migration recovery.
    fn publish_recovery_tail_orders_and_ticks(
        &mut self,
        local_base: &ArenaWorldCheckpoint,
        tail: &[(u64, BTreeMap<PlayerId, TickInput>)],
        applied_orders: Vec<sr2_arena_avian::AppliedOrderRecord>,
    ) -> Result<(), SessionError> {
        if tail.is_empty() {
            return Ok(());
        }
        let wall_ms = self
            .ready_started_at
            .map_or(0, |o| Instant::now().saturating_duration_since(o).as_millis() as u64);

        // Step one tick at a time so each recovered tick gets its exact final tick record.
        let mut running = local_base.clone();
        for (tick, inputs) in tail {
            let (next_cp, tick_applied) =
                replay_checkpoint_tail(&running, &[(*tick, inputs.clone())]).map_err(|err| {
                    self.fail_with(SessionError::Rejected(format!(
                        "recovery per-tick replay failed at {tick}: {err}"
                    )))
                })?;
            let mut applied_summaries = Vec::new();
            let mut effect_seq = 0u32;
            for rec in tick_applied {
                applied_summaries.push(AppliedOrderSummary {
                    tick: rec.tick,
                    player: rec.player,
                    order_id: rec.order_id,
                    kind: rec.kind.clone(),
                });
                if self.published_orders.insert((rec.player, rec.order_id)) {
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
            let snap = next_cp.to_arena_snapshot();
            self.push_tick_record(LockstepTickRecord {
                epoch: self.epoch,
                gameplay_tick: *tick,
                network_tick: 0,
                substep_count: 1,
                sim_unit_steps: self.sim_step_counters().unit_steps,
                sim_physics_steps: self.sim_step_counters().physics_steps,
                confirmed_tick: Some(*tick),
                wall_ms,
                state_hash: next_cp.state_hash.clone(),
                extended_state_hash: next_cp.extended_state_hash.clone(),
                is_replay: true,
                is_provisional: false,
                unit_contact_ticks: next_cp.collision_stats.unit_contact_ticks,
                applied_orders: applied_summaries,
                inputs_by_player: inputs.clone(),
                snapshot: snap,
            });
            self.confirmed_history
                .record_confirmed(*tick, next_cp.clone(), inputs.clone());
            running = next_cp;
        }
        let _ = applied_orders;
        Ok(())
    }

    /// Synchronously recreates the headless Bevy ECS + Avian + Lightyear `App` from
    /// `base_checkpoint` on the preserved Matchbox WebRTC DataChannels and starts `P2PStart`
    /// for `target_epoch` (or activates immediately if `next_roster.len() == 1`).
    #[allow(clippy::too_many_arguments)]
    fn begin_epoch_activation(
        &mut self,
        from_epoch: u64,
        target_epoch: u64,
        activation_tick: u64,
        next_roster: Vec<PlayerId>,
        next_host_id: PlayerId,
        added_players: Vec<PlayerId>,
        removed_players: Vec<PlayerId>,
        reason: String,
        base_checkpoint: ArenaWorldCheckpoint,
        catchup_snapshot_tick: Option<u64>,
        catchup_replayed_ticks: u64,
        wait_started_at: Instant,
    ) -> Result<(), SessionError> {
        let local_id = self.local_player_id.expect("local_player_id set");
        let previous_roster = self.local_roster.clone().unwrap_or_default();
        let previous_host = self.host_player_id();

        // Preserve any locally submitted unconfirmed orders/held inputs before dropping old App.
        self.preserve_unconfirmed_local_commands(activation_tick);
        for &rem in &removed_players {
            self.previously_departed_players.insert(rem);
        }

        if next_roster.len() == 1 && next_roster[0] == local_id {
            self.start_solo_dynamic_epoch(
                target_epoch,
                Some(base_checkpoint),
                &reason,
                previous_roster,
                previous_host,
                removed_players,
                wait_started_at,
            );
            return Ok(());
        }

        let prior_counters = self.sim_step_counters();
        self.epoch = target_epoch;
        self.committed_target_epoch = self.committed_target_epoch.max(target_epoch);
        self.local_roster = Some(next_roster.clone());
        self.active_proposal = None;
        self.active_recovery = None;
        self.late_join_client = None;
        self.deferred_epoch_commit = None;
        self.graceful_departures.clear();
        self.locally_disconnected_players.clear();
        self.outstanding_catchups.clear();
        self.ch1_handshake_complete = true;
        self.p2p_start_triggered = true;
        self.p2p_start_tick = None;
        self.lockstep_active_pause = None;
        self.lockstep_accumulator = Duration::ZERO;
        self.staged_effects_by_tick.clear();
        self.staged_checkpoints_by_tick.clear();
        self.tick_first_calculated_at.clear();

        // Build a brand-new Lightyear + Avian App (fresh P2PSession generation=1!) keeping
        // the live MatchboxP2PTransport & WebRTC DataChannels completely open!
        let mut app = self.build_headless_app(&self.room_id);
        app.world_mut().insert_resource(ArenaSimStepCounters {
            unit_steps: prior_counters.unit_steps,
            physics_steps: prior_counters.physics_steps,
        });

        let mut peer_links = BTreeMap::new();
        for &peer_player in &next_roster {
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

        // Inject any `ch0` packets for `target_epoch` that arrived slightly early.
        let buffered = self.next_epoch_ch0_buffer.take_for_epoch(target_epoch);
        if !buffered.is_empty() {
            let mut queues = app.world_mut().resource_mut::<MatchboxBridgeQueues>();
            for (pid, pkts) in buffered {
                if next_roster.contains(&pid) {
                    queues.inbound.entry(pid).or_default().extend(pkts);
                }
            }
        }

        app.insert_resource(AgreedRoster {
            local_id,
            poses: Vec::new(),
            extra_poses: Vec::new(),
            checkpoint: Some(base_checkpoint.clone()),
            peer_links: peer_links.clone(),
        });
        app.world_mut().flush();
        app.world_mut().trigger(P2PStart);
        app.world_mut().flush();

        self.peer_links = peer_links;
        self.app = Some(app);
        self.last_poll_at = Some(Instant::now());
        self.pending_epoch_activation = Some(PendingEpochActivation {
            from_epoch,
            target_epoch,
            reason,
            activation_tick,
            previous_roster,
            new_roster: next_roster,
            previous_host,
            new_host: next_host_id,
            added_players,
            removed_players,
            base_checkpoint,
            catchup_snapshot_tick,
            catchup_replayed_ticks,
            wait_started_at,
            activation_started_at: Instant::now(),
        });

        // Immediately pump P2PStart outbound messages onto ch0.
        self.flush_outbound_link_packets();
        Ok(())
    }

    /// Pumps the recreated `App`'s `P2PStart` barrier until `P2PReadyMarker` fires, then
    /// finishes initializing the new epoch's ledger, journal, projections, and telemetry.
    pub(super) fn poll_pending_epoch_activation(&mut self) -> Result<(), SessionError> {
        let Some(pending) = self.pending_epoch_activation.clone() else {
            return Ok(());
        };
        let now = Instant::now();
        if now.saturating_duration_since(pending.activation_started_at)
            >= self.config.epoch_transition_timeout
        {
            return Err(self.fail_with(SessionError::Connection(format!(
                "timed out after {:?} waiting for P2PStart in epoch {} (roster={:?})",
                self.config.epoch_transition_timeout, pending.target_epoch, pending.new_roster
            ))));
        }

        let wall_dt = self
            .last_poll_at
            .map(|prev| now.saturating_duration_since(prev))
            .unwrap_or(Duration::from_millis(10));
        self.last_poll_at = Some(now);
        // Networking may be polled several times per frame, or only every few fixed ticks.
        // Keep both peers' negotiation clocks at real time even with a slow renderer.
        // Stop at the barrier so gameplay cannot advance outside the input ledger.
        let step = self.fixed_tick_duration().min(Duration::from_millis(33));
        let mut remaining = wall_dt.min(Duration::from_millis(250));
        for _ in 0..16 {
            let Some(app) = self.app.as_mut() else { break };
            let elapsed = remaining.min(step);
            app.insert_resource(TimeUpdateStrategy::ManualDuration(elapsed));
            app.update();
            let ready = app.world().contains_resource::<P2PReadyMarker>();
            self.flush_outbound_link_packets();
            remaining -= elapsed;
            if ready || remaining.is_zero() {
                break;
            }
        }

        let Some(marker) = self
            .app
            .as_ref()
            .and_then(|app| app.world().get_resource::<P2PReadyMarker>())
            .copied()
        else {
            return Ok(());
        };

        // P2PStart succeeded for the new epoch! Complete activation cleanly.
        let pending = self
            .pending_epoch_activation
            .take()
            .expect("pending_epoch_activation set");
        self.p2p_start_tick = Some(marker.start_tick);
        self.lockstep_executed_tick = pending.activation_tick;
        self.lockstep_accumulator = Duration::ZERO;
        if self.ready_started_at.is_none() {
            self.ready_started_at = Some(now);
        }

        let local_id = self.local_player_id.expect("local_player_id set");
        self.lockstep_ledger = Some(ContiguousInputLedger::with_base_tick(
            local_id,
            pending.new_roster.clone(),
            LOCKSTEP_INPUT_REDUNDANCY,
            self.config.lockstep_history_window,
            pending.activation_tick,
        ));

        if !self.is_lockstep() {
            let fixed_dt = self.fixed_tick_duration();
            if let Some(app) = self.app.as_mut() {
                {
                    let world = app.world_mut();
                    world.resource_mut::<LockstepTickGate>().allow_sim_step = false;
                    set_physics_paused(world, true);
                    if let Some(mut vtime) = world.get_resource_mut::<bevy_time::Time<bevy_time::Virtual>>() {
                        vtime.set_relative_speed(1.0);
                        vtime.unpause();
                    }
                    let _ = world.resource_mut::<ArenaCollisionStats>();
                }
                app.insert_resource(TimeUpdateStrategy::ManualDuration(fixed_dt));
                app.update();

                let origin_raw = app.world().resource::<LocalTimeline>().tick();
                app.insert_resource(SessionOriginTick {
                    raw_origin: origin_raw,
                    base_gameplay_tick: pending.activation_tick,
                });
                app.world_mut()
                    .resource_mut::<PredictionManager>()
                    .input_rollback_floor = Some(origin_raw);
                let mut journal = app.world_mut().resource_mut::<SessionInputJournal>();
                journal.reset_for_session(
                    self.epoch,
                    origin_raw,
                    pending.activation_tick,
                    pending.new_roster.clone(),
                );
            }
            self.flush_outbound_link_packets();
        } else if let Some(app) = self.app.as_mut() {
            let origin_raw = app.world().resource::<SessionOriginTick>().raw_origin;
            app.insert_resource(SessionOriginTick {
                raw_origin: origin_raw,
                base_gameplay_tick: pending.activation_tick,
            });
        }

        // Restore any buffered user commands into the freshly activated epoch's LocalCommandInbox.
        let mut app = self.app.take().expect("app initialized");
        self.restore_buffered_commands_into_app(&mut app, &pending.base_checkpoint);
        let snap = project_arena_snapshot(app.world_mut(), pending.activation_tick);
        let ext_snap = project_extended_arena_snapshot(app.world_mut(), pending.activation_tick);
        let state_hash = canonical_snapshot_hash_hex(&snap);
        let ext_hash = canonical_extended_snapshot_hash_hex(&ext_snap);
        self.app = Some(app);

        self.confirmed_history
            .clear_with_base(pending.base_checkpoint.clone());
        if self.local_initial_hash.is_none() {
            self.local_initial_hash = Some(state_hash.clone());
        }
        self.cached_snapshot = Some(snap);
        self.cached_state_hash = Some(state_hash);
        self.cached_extended_state_hash = Some(ext_hash);
        self.cached_progress = Some(Progress {
            epoch: self.epoch,
            calculated: pending.activation_tick,
            confirmed: (pending.activation_tick > 0).then_some(pending.activation_tick),
        });
        self.state = SessionState::Ready;

        // Pre-produce explicit empty lead-in inputs for `activation_tick + 1 ..= activation_tick + input_delay`.
        if self.config.input_delay_ticks > 0 {
            self.produce_local_lockstep_inputs_up_to(
                pending.activation_tick + u64::from(self.config.input_delay_ticks),
            );
        }

        let wall_ms = self
            .ready_started_at
            .map_or(0, |o| now.saturating_duration_since(o).as_millis() as u64);
        let wait_ms = now
            .saturating_duration_since(pending.wait_started_at)
            .as_millis() as u64;
        let recovery_ms = now
            .saturating_duration_since(pending.activation_started_at)
            .as_millis() as u64;

        self.push_epoch_transition(EpochTransitionRecord {
            from_epoch: pending.from_epoch,
            to_epoch: pending.target_epoch,
            reason: pending.reason,
            activation_tick: pending.activation_tick,
            previous_roster: pending.previous_roster,
            new_roster: pending.new_roster,
            previous_host: pending.previous_host,
            new_host: Some(pending.new_host),
            added_players: pending.added_players,
            removed_players: pending.removed_players,
            base_state_hash: pending.base_checkpoint.state_hash,
            base_extended_state_hash: pending.base_checkpoint.extended_state_hash,
            catchup_snapshot_tick: pending.catchup_snapshot_tick,
            catchup_replayed_ticks: pending.catchup_replayed_ticks,
            wait_ms,
            recovery_ms,
            wall_ms,
        });

        self.announce_active_room_to_outsiders();

        // Drain next queued newcomer if we are the coordinator.
        if self.is_host()
            && let Some(next_joiner) = self.pending_join_queue.pop_first()
            && self
                .transport
                .as_ref()
                .is_some_and(|t| t.is_player_connected(next_joiner))
        {
            self.send_catchup_bundle_to_joiner(next_joiner)?;
        }

        Ok(())
    }

    /// Triggered on graceful `ControlMessage::Leaving` from an active peer.
    fn on_peer_leaving(
        &mut self,
        from_player: PlayerId,
        epoch: u64,
        player_id: PlayerId,
    ) -> Result<(), SessionError> {
        if from_player != player_id
            || !self
                .local_roster
                .as_ref()
                .is_some_and(|r| r.contains(&player_id))
        {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }
        // Reject BOTH past AND future epoch Leaving messages (never apply future Leaving to current epoch).
        if epoch != self.epoch {
            self.dynamic_stats.stale_epoch_ch1_dropped += 1;
            return Ok(());
        }
        self.handle_active_peer_departure(player_id, true)
    }

    /// Triggered whenever an active peer either sends `Leaving` or drops WebRTC (`PeerDisconnected`).
    pub(super) fn handle_active_peer_departure(
        &mut self,
        departed_id: PlayerId,
        graceful: bool,
    ) -> Result<(), SessionError> {
        if !self.config.dynamic_membership {
            return Ok(());
        }
        let Some(local_id) = self.local_player_id else {
            return Ok(());
        };

        // If a connecting late-joiner loses the host before finishing join, update/fail cleanly.
        if self.state == SessionState::Connecting {
            if let Some(lj) = self.late_join_client.as_mut()
                && lj.active_roster.contains(&departed_id)
            {
                lj.active_roster.retain(|&id| id != departed_id);
                if let Some(new_host) = elect_room_coordinator(&lj.active_roster) {
                    lj.host_id = new_host;
                    lj.join_request_sent = false;
                }
            }
            return Ok(());
        }

        if self.state != SessionState::Ready {
            return Ok(());
        }

        // Remove any departed non-member from join queues cleanly.
        self.pending_join_queue.remove(&departed_id);
        self.outstanding_catchups.remove(&departed_id);

        let active_roster = self.local_roster.clone().unwrap_or_default();
        if !active_roster.contains(&departed_id) {
            // If we were proposing to add this peer and it died before commit, cancel proposal cleanly!
            if let Some(prop) = &self.active_proposal
                && prop.added_players.contains(&departed_id)
            {
                self.active_proposal = None;
            }
            return Ok(());
        }

        // If a peer in the active roster departed while a late-join proposal or P2PStart activation
        // was in flight, abort the in-flight transition and recover the surviving roster!
        self.active_proposal = None;
        if let Some(pending) = self.pending_epoch_activation.take() {
            // Re-seed confirmed_history from pending.base_checkpoint (guaranteed confirmed at activation_tick)
            // so consecutive host kills mid-activation (NET-11) recover cleanly!
            self.confirmed_history
                .clear_with_base(pending.base_checkpoint.clone());
            self.cached_progress = Some(Progress {
                epoch: self.epoch,
                calculated: pending.activation_tick,
                confirmed: (pending.activation_tick > 0).then_some(pending.activation_tick),
            });
            self.lockstep_executed_tick = pending.activation_tick;
        }

        let target_epoch = self.epoch + 1;
        let tracker = self.active_recovery.get_or_insert_with(|| ActiveRecoveryTracker {
            from_epoch: self.epoch,
            target_epoch,
            started_at: Instant::now(),
            departed_players: BTreeSet::new(),
            reports: BTreeMap::new(),
            sent_signature: None,
        });
        tracker.departed_players.insert(departed_id);
        if graceful {
            self.graceful_departures.insert(departed_id);
        } else {
            self.locally_disconnected_players.insert(departed_id);
        }

        let departed_set = tracker.departed_players.clone();
        let departed_vec: Vec<PlayerId> = departed_set.iter().copied().collect();
        let started_at = tracker.started_at;
        let surviving: Vec<PlayerId> = active_roster
            .iter()
            .copied()
            .filter(|id| !departed_set.contains(id))
            .collect();

        // Enforce split-brain safety: ungraceful departures require a strict majority of the
        // non-gracefully-departed roster (preventing 1+1, 2+2, or minority forks). Proven graceful
        // exits (ControlMessage::Leaving) allow solo continuation (e.g. 2 -> 1).
        let quorum =
            evaluate_recovery_quorum(&active_roster, &departed_set, &self.graceful_departures);
        if let RecoveryQuorumOutcome::InsufficientQuorum {
            surviving_count,
            effective_base_count,
            ungraceful_departed,
        } = quorum
        {
            return Err(self.fail_with(SessionError::Connection(format!(
                "cannot safely recover epoch {} -> {} without split-brain risk: \
                 surviving={surviving_count} of effective_base={effective_base_count} \
                 (ungraceful_departed={ungraceful_departed:?}, graceful={:?})",
                self.epoch, target_epoch, self.graceful_departures
            ))));
        }

        // If only WE survive AND all departures are locally proven graceful, transition to solo mode!
        if surviving.len() == 1 && surviving[0] == local_id {
            let max_conf = self.cached_progress.and_then(|p| p.confirmed).unwrap_or(0);
            let Some(cp) = self.confirmed_history.checkpoint_at(max_conf).cloned() else {
                return Err(self.fail_with(SessionError::Connection(format!(
                    "missing confirmed checkpoint at tick {max_conf} for solo recovery"
                ))));
            };
            let base_cp = apply_roster_changes_to_checkpoint(&cp, target_epoch, &[], &departed_vec);
            let prev_host = self.host_player_id();
            let reason = self.classify_departure_reason(prev_host, &departed_vec);
            self.preserve_unconfirmed_local_commands(max_conf);
            self.start_solo_dynamic_epoch(
                target_epoch,
                Some(base_cp),
                &reason,
                active_roster,
                prev_host,
                departed_vec,
                started_at,
            );
            return Ok(());
        }

        // If a valid removal EpochCommit arrived slightly ahead of this local disconnect, apply it now!
        if self.deferred_epoch_commit.is_some() {
            self.try_apply_deferred_epoch_commit()?;
            if self.pending_epoch_activation.is_some() || self.state != SessionState::Ready {
                return Ok(());
            }
        }

        self.broadcast_local_recovery_state()?;
        self.try_complete_recovery()
    }

    fn classify_departure_reason(
        &self,
        prev_host: Option<PlayerId>,
        departed: &[PlayerId],
    ) -> String {
        if prev_host.is_some_and(|h| departed.contains(&h)) {
            "host_migration".to_string()
        } else if departed
            .iter()
            .all(|id| self.graceful_departures.contains(id))
        {
            "graceful_leave".to_string()
        } else {
            "peer_crash".to_string()
        }
    }

    fn broadcast_local_recovery_state(&mut self) -> Result<(), SessionError> {
        let Some(local_id) = self.local_player_id else {
            return Ok(());
        };
        let active_roster = self.local_roster.clone().unwrap_or_default();
        let Some(tracker) = self.active_recovery.as_mut() else {
            return Ok(());
        };
        let departed_vec: Vec<PlayerId> = tracker.departed_players.iter().copied().collect();
        let max_conf = self.cached_progress.and_then(|p| p.confirmed).unwrap_or(0);
        let sig = (departed_vec.clone(), max_conf);
        if tracker.sent_signature.as_ref() == Some(&sig) {
            return Ok(());
        }
        tracker.sent_signature = Some(sig);

        let recent_hashes = self.confirmed_history.recent_hashes(MAX_RECOVERY_HASHES);
        let checkpoint_at_max = self.confirmed_history.checkpoint_at(max_conf).cloned();
        let recent_confirmed_inputs = self
            .confirmed_history
            .recent_confirmed_inputs(MAX_RECOVERY_HASHES);

        let hashes_map: BTreeMap<u64, (String, String)> = recent_hashes
            .iter()
            .map(|(t, sh, eh)| (*t, (sh.clone(), eh.clone())))
            .collect();
        let inputs_map: BTreeMap<u64, BTreeMap<PlayerId, TickInput>> =
            recent_confirmed_inputs.iter().cloned().collect();

        tracker.reports.insert(
            local_id,
            PeerRecoveryReport {
                player_id: local_id,
                departed_players: tracker.departed_players.clone(),
                max_confirmed_tick: max_conf,
                hashes_by_tick: hashes_map,
                checkpoint_at_max: checkpoint_at_max.clone(),
                recent_confirmed_inputs: inputs_map,
            },
        );

        let msg = ControlMessage::RecoveryState {
            from_epoch: tracker.from_epoch,
            target_epoch: tracker.target_epoch,
            player_id: local_id,
            departed_players: departed_vec,
            max_confirmed_tick: max_conf,
            recent_hashes,
            checkpoint_at_max,
            recent_confirmed_inputs: to_wire_tail(recent_confirmed_inputs),
        };

        let departed_set = tracker.departed_players.clone();
        if let Some(t) = self.transport.as_mut() {
            for &peer in &active_roster {
                if peer != local_id && !departed_set.contains(&peer) {
                    t.send_control(peer, &msg);
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn on_recovery_state(
        &mut self,
        from_player: PlayerId,
        from_epoch: u64,
        target_epoch: u64,
        player_id: PlayerId,
        departed_players: Vec<PlayerId>,
        max_confirmed_tick: u64,
        recent_hashes: Vec<(u64, String, String)>,
        checkpoint_at_max: Option<ArenaWorldCheckpoint>,
        recent_confirmed_inputs: Vec<(u64, BTreeMap<PlayerId, TickInput>)>,
    ) -> Result<(), SessionError> {
        if from_player != player_id
            || !self
                .local_roster
                .as_ref()
                .is_some_and(|r| r.contains(&player_id))
        {
            self.dynamic_stats.unauthorized_ch1_dropped += 1;
            return Ok(());
        }
        if self.state != SessionState::Ready {
            return Ok(());
        }
        if from_epoch < self.epoch {
            self.dynamic_stats.stale_epoch_ch1_dropped += 1;
            return Ok(());
        }
        if from_epoch != self.epoch || target_epoch != self.epoch + 1 {
            self.dynamic_stats.stale_epoch_ch1_dropped += 1;
            return Ok(());
        }

        let report = PeerRecoveryReport {
            player_id,
            departed_players: departed_players.iter().copied().collect(),
            max_confirmed_tick,
            hashes_by_tick: recent_hashes
                .into_iter()
                .map(|(t, sh, eh)| (t, (sh, eh)))
                .collect(),
            checkpoint_at_max,
            recent_confirmed_inputs: recent_confirmed_inputs.into_iter().collect(),
        };

        if let Some(tracker) = self.active_recovery.as_mut() {
            tracker.reports.insert(player_id, report);
            // NEVER substitute remote hearsay for local disconnect truth: only incorporate
            // departed peers that WE have also locally confirmed departed!
            let locally_confirmed: Vec<PlayerId> = departed_players
                .into_iter()
                .filter(|&pid| self.is_locally_confirmed_departed(pid))
                .collect();
            let mut grew = false;
            if let Some(tracker) = self.active_recovery.as_mut() {
                for pid in locally_confirmed {
                    if tracker.departed_players.insert(pid) {
                        grew = true;
                    }
                }
            }
            if grew {
                self.broadcast_local_recovery_state()?;
            }
            self.try_complete_recovery()?;
        } else {
            // Buffer remote survivor's recovery report until WE also observe the departure locally.
            self.buffered_recovery_reports
                .entry(self.epoch)
                .or_default()
                .insert(player_id, report);
            // Only initiate recovery for peers we ALREADY locally confirmed departed.
            let confirmed_gone: Vec<PlayerId> = departed_players
                .into_iter()
                .filter(|&pid| {
                    self.local_roster.as_ref().is_some_and(|r| r.contains(&pid))
                        && self.is_locally_confirmed_departed(pid)
                })
                .collect();
            for pid in confirmed_gone {
                let graceful = self.graceful_departures.contains(&pid);
                self.handle_active_peer_departure(pid, graceful)?;
            }
        }
        Ok(())
    }

    fn try_complete_recovery(&mut self) -> Result<(), SessionError> {
        let Some(local_id) = self.local_player_id else {
            return Ok(());
        };
        let active_roster = self.local_roster.clone().unwrap_or_default();

        // Merge any buffered recovery reports from this epoch into active_recovery.
        if let Some(tracker) = self.active_recovery.as_mut()
            && let Some(buffered) = self.buffered_recovery_reports.remove(&tracker.from_epoch)
        {
            for (pid, rep) in buffered {
                tracker.reports.entry(pid).or_insert(rep);
            }
        }

        let Some(tracker) = self.active_recovery.clone() else {
            return Ok(());
        };
        if self.committed_target_epoch >= tracker.target_epoch {
            return Ok(());
        }

        // Re-check strict quorum before electing/committing (never allow 1+1, 2+2, or minority).
        if let RecoveryQuorumOutcome::InsufficientQuorum {
            surviving_count,
            effective_base_count,
            ungraceful_departed,
        } = evaluate_recovery_quorum(
            &active_roster,
            &tracker.departed_players,
            &self.graceful_departures,
        ) {
            return Err(self.fail_with(SessionError::Connection(format!(
                "cannot complete recovery epoch {} -> {} without strict majority: \
                 surviving={surviving_count} of effective_base={effective_base_count} \
                 (ungraceful_departed={ungraceful_departed:?})",
                tracker.from_epoch, tracker.target_epoch
            ))));
        }

        let surviving: Vec<PlayerId> = active_roster
            .iter()
            .copied()
            .filter(|id| !tracker.departed_players.contains(id))
            .collect();
        let Some(successor_host) = elect_room_coordinator(&surviving) else {
            return Ok(());
        };

        // Only the single deterministically elected successor host commits the recovery epoch!
        if successor_host != local_id {
            return Ok(());
        }

        // Wait until EVERY surviving peer has reported its recovery state with EXACT agreement on
        // `departed_players` (never commit on partial/disagreeing departure views!).
        for &peer in &surviving {
            let Some(rep) = tracker.reports.get(&peer) else {
                return Ok(());
            };
            if rep.departed_players != tracker.departed_players {
                return Ok(());
            }
        }

        // 1. Validate common confirmed prefix across ALL survivors at T_common = min(max_confirmed_tick).
        //    EVERY survivor MUST present BOTH state_hash AND extended_state_hash at T_common, and
        //    ALL of them MUST match bit-for-bit! Missing hashes fail closed!
        let t_common = surviving
            .iter()
            .filter_map(|id| tracker.reports.get(id).map(|r| r.max_confirmed_tick))
            .min()
            .unwrap_or(0);
        let t_recover = surviving
            .iter()
            .filter_map(|id| tracker.reports.get(id).map(|r| r.max_confirmed_tick))
            .max()
            .unwrap_or(0);

        let local_confirmed = self.cached_progress.and_then(|p| p.confirmed).unwrap_or(0);
        if t_recover < local_confirmed {
            return Err(self.fail_with(SessionError::Rejected(format!(
                "recovery T_recover={t_recover} would roll back local confirmed tick {local_confirmed}"
            ))));
        }

        let mut expected_common_hashes: Option<(String, String)> = None;
        for &peer in &surviving {
            let rep = &tracker.reports[&peer];
            let Some(hashes) = rep.hashes_by_tick.get(&t_common) else {
                let reason = format!(
                    "recovery report from peer {peer} is missing hashes at T_common={t_common}"
                );
                if let Some(t) = self.transport.as_mut() {
                    for &p in &surviving {
                        if p != local_id {
                            t.send_control(p, &ControlMessage::Reject { reason: reason.clone() });
                        }
                    }
                }
                return Err(self.fail_with(SessionError::Rejected(reason)));
            };
            if hashes.0.is_empty() || hashes.1.is_empty() {
                let reason = format!(
                    "recovery report from peer {peer} has empty hash at T_common={t_common}: {hashes:?}"
                );
                return Err(self.fail_with(SessionError::Rejected(reason)));
            }
            if let Some(exp) = &expected_common_hashes {
                if exp != hashes {
                    let reason = format!(
                        "recovery common-prefix hash mismatch at T_common={t_common} from peer {peer}: expected={exp:?} got={hashes:?}"
                    );
                    if let Some(t) = self.transport.as_mut() {
                        for &p in &surviving {
                            if p != local_id {
                                t.send_control(
                                    p,
                                    &ControlMessage::Reject {
                                        reason: reason.clone(),
                                    },
                                );
                            }
                        }
                    }
                    return Err(self.fail_with(SessionError::Rejected(reason)));
                }
            } else {
                expected_common_hashes = Some(hashes.clone());
            }
        }
        let expected_common_hashes = expected_common_hashes.expect("surviving is non-empty");

        // 2. Obtain & strictly validate the donor's confirmed checkpoint at T_recover and
        //    contiguous verified delta tail `(T_common+1)..=T_recover`!
        let donor = surviving
            .iter()
            .filter_map(|id| tracker.reports.get(id))
            .find(|r| r.max_confirmed_tick == t_recover && r.checkpoint_at_max.is_some());
        let Some(donor) = donor else {
            return Err(self.fail_with(SessionError::Connection(format!(
                "no survivor holds confirmed checkpoint at T_recover={t_recover}"
            ))));
        };
        let donor_cp = donor.checkpoint_at_max.clone().expect("donor checkpoint");
        if let Err(err) = donor_cp.verify_integrity() {
            return Err(self.fail_with(SessionError::Rejected(format!(
                "donor checkpoint at T_recover={t_recover} failed integrity check: {err}"
            ))));
        }
        if donor_cp.tick != t_recover || donor_cp.roster() != active_roster {
            return Err(self.fail_with(SessionError::Rejected(format!(
                "donor checkpoint metadata mismatch: tick={} (expected {t_recover}) roster={:?} (expected {active_roster:?})",
                donor_cp.tick,
                donor_cp.roster()
            ))));
        }
        if let Some((d_sh, d_eh)) = donor.hashes_by_tick.get(&t_recover) {
            if d_sh != &donor_cp.state_hash || d_eh != &donor_cp.extended_state_hash {
                return Err(self.fail_with(SessionError::Rejected(format!(
                    "donor checkpoint hashes at T_recover={t_recover} disagree with donor report hashes"
                ))));
            }
        } else {
            return Err(self.fail_with(SessionError::Rejected(format!(
                "donor report missing hashes at T_recover={t_recover}"
            ))));
        }
        if t_recover == t_common
            && (donor_cp.state_hash != expected_common_hashes.0
                || donor_cp.extended_state_hash != expected_common_hashes.1)
        {
            return Err(self.fail_with(SessionError::Rejected(format!(
                "donor checkpoint at T_common=T_recover={t_common} disagrees with agreed common hashes"
            ))));
        }

        let mut delta_tail = Vec::new();
        for t in (t_common + 1)..=t_recover {
            let Some(inputs) = donor.recent_confirmed_inputs.get(&t) else {
                return Err(self.fail_with(SessionError::Connection(format!(
                    "missing confirmed recovery input tail at tick {t} (T_common={t_common}, T_recover={t_recover})"
                ))));
            };
            delta_tail.push((t, inputs.clone()));
        }

        // Verify deterministic continuity from T_common -> T_recover BEFORE publishing any events!
        if t_recover > t_common {
            let Some(common_base) = self.confirmed_history.checkpoint_at(t_common).cloned() else {
                return Err(self.fail_with(SessionError::Connection(format!(
                    "successor missing local confirmed checkpoint at T_common={t_common} to verify recovery tail up to {t_recover}"
                ))));
            };
            let (verified_cp, _verified_orders) =
                replay_checkpoint_tail(&common_base, &delta_tail).map_err(|err| {
                    self.fail_with(SessionError::Rejected(format!(
                        "recovery tail verification from T_common={t_common} to T_recover={t_recover} failed: {err}"
                    )))
                })?;
            if verified_cp.tick != t_recover
                || verified_cp.state_hash != donor_cp.state_hash
                || verified_cp.extended_state_hash != donor_cp.extended_state_hash
            {
                return Err(self.fail_with(SessionError::Rejected(format!(
                    "recovery tail continuity diverged from donor checkpoint at T_recover={t_recover}"
                ))));
            }
        }

        // If the successor itself trailed `t_recover`, validate & publish our missing tail ticks/orders!
        if local_confirmed < t_recover {
            let Some(local_base) = self.confirmed_history.checkpoint_at(local_confirmed).cloned()
            else {
                return Err(self.fail_with(SessionError::Connection(format!(
                    "successor missing local confirmed checkpoint at {local_confirmed}"
                ))));
            };
            let local_delta: Vec<(u64, BTreeMap<PlayerId, TickInput>)> = delta_tail
                .iter()
                .filter(|(t, _)| *t > local_confirmed && *t <= t_recover)
                .cloned()
                .collect();
            let (replayed, applied) =
                replay_checkpoint_tail(&local_base, &local_delta).map_err(|err| {
                    self.fail_with(SessionError::Rejected(format!(
                        "successor recovery replay failed: {err}"
                    )))
                })?;
            if replayed.tick != t_recover
                || replayed.state_hash != donor_cp.state_hash
                || replayed.extended_state_hash != donor_cp.extended_state_hash
            {
                return Err(self.fail_with(SessionError::Rejected(format!(
                    "successor recovery replay diverged from donor at T_recover={t_recover}"
                ))));
            }
            self.publish_recovery_tail_orders_and_ticks(&local_base, &local_delta, applied)?;
        }

        let departed_vec: Vec<PlayerId> = tracker.departed_players.iter().copied().collect();
        let prev_host = self.host_player_id();
        let reason = self.classify_departure_reason(prev_host, &departed_vec);
        let base_checkpoint = apply_roster_changes_to_checkpoint(
            &donor_cp,
            tracker.target_epoch,
            &[],
            &departed_vec,
        );

        let commit_msg = ControlMessage::EpochCommit {
            from_epoch: tracker.from_epoch,
            target_epoch: tracker.target_epoch,
            coordinator: local_id,
            activation_tick: t_recover,
            next_roster: surviving.clone(),
            next_host_id: successor_host,
            added_players: Vec::new(),
            removed_players: departed_vec.clone(),
            reason: reason.clone(),
            pre_change_state_hash: donor_cp.state_hash.clone(),
            pre_change_extended_state_hash: donor_cp.extended_state_hash.clone(),
            base_checkpoint: base_checkpoint.clone(),
            catchup_delta_tail: to_wire_tail(delta_tail),
        };

        self.committed_target_epoch = tracker.target_epoch;
        if let Some(t) = self.transport.as_mut() {
            for &peer in &surviving {
                if peer != local_id {
                    t.send_control(peer, &commit_msg);
                }
            }
        }

        self.begin_epoch_activation(
            tracker.from_epoch,
            tracker.target_epoch,
            t_recover,
            surviving,
            successor_host,
            Vec::new(),
            departed_vec,
            reason,
            base_checkpoint,
            None,
            0,
            tracker.started_at,
        )
    }

    /// Checks timeouts on active dynamic proposals / recovery trackers so an unresolvable
    /// disagreement or partition stops with an explicit diagnostic error rather than hanging.
    pub(super) fn check_dynamic_transition_timeouts(&mut self) -> Result<(), SessionError> {
        let now = Instant::now();
        if let Some(prop) = &self.active_proposal
            && now.saturating_duration_since(prop.started_at)
                >= self.config.epoch_transition_timeout
        {
            return Err(self.fail_with(SessionError::Connection(format!(
                "timed out after {:?} waiting for EpochProposal {} -> {} at activation_tick={} (acks={}/{})",
                self.config.epoch_transition_timeout,
                prop.from_epoch,
                prop.target_epoch,
                prop.activation_tick,
                prop.ready_acks.len(),
                self.local_roster.as_ref().map_or(0, Vec::len)
            ))));
        }
        if let Some(rec) = &self.active_recovery
            && now.saturating_duration_since(rec.started_at)
                >= self.config.epoch_transition_timeout
        {
            let rep_summary: Vec<(PlayerId, Vec<PlayerId>, u64)> = rec
                .reports
                .iter()
                .map(|(&pid, r)| {
                    (
                        pid,
                        r.departed_players.iter().copied().collect(),
                        r.max_confirmed_tick,
                    )
                })
                .collect();
            return Err(self.fail_with(SessionError::Connection(format!(
                "timed out after {:?} waiting for RecoveryState {} -> {} (local={:?}, roster={:?}, departed={:?}, reports={rep_summary:?}, committed={}, deferred={}, unauth_ch1={}, stale_ch1={})",
                self.config.epoch_transition_timeout,
                rec.from_epoch,
                rec.target_epoch,
                self.local_player_id,
                self.local_roster,
                rec.departed_players,
                self.committed_target_epoch,
                self.deferred_epoch_commit.is_some(),
                self.dynamic_stats.unauthorized_ch1_dropped,
                self.dynamic_stats.stale_epoch_ch1_dropped,
            ))));
        }
        Ok(())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant as StdInstant};

    use sr2_protocol::SignalingStatus;
    use sr2_protocol::session::{Command, GameEvent, GameSession, SessionState, SyncMode};

    use super::*;
    use crate::lightyear_session::config::LightyearSessionConfig;
    use crate::signaling::{spawn_signaling_server, spawn_signaling_server_handle};

    fn make_dynamic_cfg(
        sig_url: &str,
        sync_mode: SyncMode,
        expected_peers: usize,
        player_id: PlayerId,
        seed: u64,
    ) -> LightyearSessionConfig {
        LightyearSessionConfig {
            signaling_url: sig_url.to_string(),
            sync_mode,
            tick_rate_hz: 30,
            expected_peers,
            input_delay_ticks: 1,
            prediction_window_ticks: if sync_mode == SyncMode::Lockstep { 0 } else { 4 },
            room_seed_override: Some(seed),
            player_id_override: Some(player_id),
            p2p_start_delay_ticks: 10,
            handshake_timeout: Duration::from_secs(12),
            dynamic_membership: true,
            epoch_transition_timeout: Duration::from_secs(12),
            ..Default::default()
        }
    }

    fn run_late_join_and_host_migration_flow(sync_mode: SyncMode) {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");
        let room = format!("dyn-flow-{sync_mode:?}");
        let seed = 0x1630_AA01;

        let mut a = LightyearAvianSession::new(make_dynamic_cfg(&sig_url, sync_mode, 2, 1001, seed));
        let mut b = LightyearAvianSession::new(make_dynamic_cfg(&sig_url, sync_mode, 2, 1002, seed));
        assert!(a.capabilities().late_join && a.capabilities().host_migration);

        a.join(&room).expect("join a");
        b.join(&room).expect("join b");

        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);
        let ready_deadline = StdInstant::now() + Duration::from_secs(12);
        while StdInstant::now() < ready_deadline
            && (a.state() != SessionState::Ready || b.state() != SessionState::Ready)
        {
            a.poll().expect("poll a init");
            b.poll().expect("poll b init");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(a.state(), SessionState::Ready);
        assert_eq!(b.state(), SessionState::Ready);
        assert_eq!(a.host_player_id(), Some(1001));
        assert_eq!(b.host_player_id(), Some(1001));

        let mut events_a: Vec<GameEvent> = Vec::new();
        let mut events_b: Vec<GameEvent> = Vec::new();
        let mut events_c: Vec<GameEvent> = Vec::new();
        let mut ticks_b: BTreeMap<u64, LockstepTickRecord> = BTreeMap::new();
        let mut ticks_c: BTreeMap<u64, LockstepTickRecord> = BTreeMap::new();

        // Phase 1: A & B play to confirmed tick >= 12 with an active long-range RTS MoveOrder
        // targeting the far opposite corner (> 35m away, > 110 ticks at 30Hz) so A is still
        // actively navigating to its RTS target when C finishes late-join catch-up!
        let a_init_pos = a
            .snapshot()
            .unwrap()
            .players
            .iter()
            .find(|p| p.id == 1001)
            .unwrap()
            .position;
        let far_target_a = [
            if a_init_pos[0] >= 0.0 { -21.0 } else { 21.0 },
            if a_init_pos[2] >= 0.0 { -21.0 } else { 21.0 },
        ];
        a.submit(Command::MoveOrder {
            id: 501,
            target: far_target_a,
        })
        .expect("submit 501");
        b.submit(Command::MoveOrder {
            id: 502,
            target: [-far_target_a[0], -far_target_a[1]],
        })
        .expect("submit 502");

        let p1_deadline = StdInstant::now() + Duration::from_secs(10);
        while StdInstant::now() < p1_deadline
            && (a.progress().unwrap().confirmed.unwrap_or(0) < 12
                || b.progress().unwrap().confirmed.unwrap_or(0) < 12)
        {
            a.poll().expect("poll a p1");
            b.poll().expect("poll b p1");
            a.advance(fixed_dt).expect("adv a p1");
            b.advance(fixed_dt).expect("adv b p1");
            events_a.extend(a.drain_events());
            events_b.extend(b.drain_events());
            for r in b.drain_lockstep_tick_records() {
                ticks_b.insert(r.gameplay_tick, r);
            }
            let _ = a.drain_lockstep_tick_records();
            std::thread::sleep(Duration::from_millis(10));
        }
        let a_tick_at_c_join = a.progress().unwrap().calculated;
        assert!(a_tick_at_c_join >= 12);

        // Phase 2: Late-join C (1003) while A and B continue advancing!
        let mut c = LightyearAvianSession::new(make_dynamic_cfg(&sig_url, sync_mode, 2, 1003, seed));
        c.join(&room).expect("join c");

        let p2_deadline = StdInstant::now() + Duration::from_secs(15);
        while StdInstant::now() < p2_deadline
            && (c.state() != SessionState::Ready
                || a.diagnostics().epoch < 2
                || b.diagnostics().epoch < 2)
        {
            a.poll().expect("poll a p2");
            b.poll().expect("poll b p2");
            c.poll().expect("poll c p2");
            a.advance(fixed_dt).expect("adv a p2");
            b.advance(fixed_dt).expect("adv b p2");
            if c.state() == SessionState::Ready {
                c.advance(fixed_dt).expect("adv c p2");
            }
            events_a.extend(a.drain_events());
            events_b.extend(b.drain_events());
            events_c.extend(c.drain_events());
            for r in b.drain_lockstep_tick_records() {
                ticks_b.insert(r.gameplay_tick, r);
            }
            for r in c.drain_lockstep_tick_records() {
                ticks_c.insert(r.gameplay_tick, r);
            }
            let _ = a.drain_lockstep_tick_records();
            std::thread::sleep(Duration::from_millis(10));
        }

        assert_eq!(c.state(), SessionState::Ready, "C failed to late-join: {:?}", c.diagnostics());
        assert_eq!(a.diagnostics().epoch, 2);
        assert_eq!(b.diagnostics().epoch, 2);
        assert_eq!(c.diagnostics().epoch, 2);
        assert_eq!(a.diagnostics().roster, vec![1001, 1002, 1003]);
        assert_eq!(b.diagnostics().roster, vec![1001, 1002, 1003]);
        assert_eq!(c.diagnostics().roster, vec![1001, 1002, 1003]);
        assert!(
            c.diagnostics().dynamic_stats.catchup_replayed_ticks > 0,
            "expected real catch-up replay on C, got {:?}",
            c.diagnostics().dynamic_stats
        );
        // Existing peers kept advancing while C caught up (activation tick > tick when C started joining).
        let join_rec_c = c.epoch_transitions().back().cloned().expect("C transition");
        assert!(
            join_rec_c.activation_tick > a_tick_at_c_join,
            "expected existing peers to keep advancing during catch-up (act={} vs join_start={a_tick_at_c_join})",
            join_rec_c.activation_tick
        );

        // Verify C sees A's active MoveOrder target (world was NOT zeroed) and all 3 colors are distinct.
        let snap_c = c.snapshot().expect("c snap");
        let a_in_c = snap_c.players.iter().find(|p| p.id == 1001).expect("A in C snap");
        assert!(a_in_c.move_target.is_some(), "C must see A's active RTS move_target");
        let colors: BTreeSet<u8> = snap_c.players.iter().map(|p| p.color_index).collect();
        assert_eq!(colors.len(), 3, "all 3 players must have distinct colors");

        // Advance epoch 2 for >= 10 confirmed ticks across all 3 peers.
        let target_e2 = join_rec_c.activation_tick + 10;
        let p3_deadline = StdInstant::now() + Duration::from_secs(10);
        while StdInstant::now() < p3_deadline
            && (a.progress().unwrap().confirmed.unwrap_or(0) < target_e2
                || b.progress().unwrap().confirmed.unwrap_or(0) < target_e2
                || c.progress().unwrap().confirmed.unwrap_or(0) < target_e2)
        {
            a.poll().expect("poll a e2");
            b.poll().expect("poll b e2");
            c.poll().expect("poll c e2");
            a.advance(fixed_dt).expect("adv a e2");
            b.advance(fixed_dt).expect("adv b e2");
            c.advance(fixed_dt).expect("adv c e2");
            events_a.extend(a.drain_events());
            events_b.extend(b.drain_events());
            events_c.extend(c.drain_events());
            for r in b.drain_lockstep_tick_records() {
                ticks_b.insert(r.gameplay_tick, r);
            }
            for r in c.drain_lockstep_tick_records() {
                ticks_c.insert(r.gameplay_tick, r);
            }
            let _ = a.drain_lockstep_tick_records();
            std::thread::sleep(Duration::from_millis(10));
        }

        // Phase 3: Abruptly drop host A (1001) without calling leave() -> B (1002) becomes sole host!
        drop(a);

        let p4_deadline = StdInstant::now() + Duration::from_secs(18);
        while StdInstant::now() < p4_deadline
            && (b.diagnostics().epoch < 3 || c.diagnostics().epoch < 3)
        {
            b.poll().expect("poll b mig");
            c.poll().expect("poll c mig");
            b.advance(fixed_dt).expect("adv b mig");
            c.advance(fixed_dt).expect("adv c mig");
            events_b.extend(b.drain_events());
            events_c.extend(c.drain_events());
            for r in b.drain_lockstep_tick_records() {
                ticks_b.insert(r.gameplay_tick, r);
            }
            for r in c.drain_lockstep_tick_records() {
                ticks_c.insert(r.gameplay_tick, r);
            }
            std::thread::sleep(Duration::from_millis(12));
        }

        assert_eq!(b.diagnostics().epoch, 3, "B failed host migration: {:?}", b.diagnostics());
        assert_eq!(c.diagnostics().epoch, 3, "C failed host migration: {:?}", c.diagnostics());
        assert_eq!(b.host_player_id(), Some(1002));
        assert_eq!(c.host_player_id(), Some(1002));
        assert_eq!(b.diagnostics().roster, vec![1002, 1003]);
        assert_eq!(c.diagnostics().roster, vec![1002, 1003]);

        // Phase 4: Submit new MoveOrder(601) on C after host migration and verify bit-exact parity!
        c.submit(Command::MoveOrder {
            id: 601,
            target: [6.0, 6.0],
        })
        .expect("submit 601 on C");
        let mig_tick = b.epoch_transitions().back().unwrap().activation_tick;
        let target_e3 = mig_tick + 12;
        let p5_deadline = StdInstant::now() + Duration::from_secs(10);
        while StdInstant::now() < p5_deadline
            && (b.progress().unwrap().confirmed.unwrap_or(0) < target_e3
                || c.progress().unwrap().confirmed.unwrap_or(0) < target_e3)
        {
            b.poll().expect("poll b e3");
            c.poll().expect("poll c e3");
            b.advance(fixed_dt).expect("adv b e3");
            c.advance(fixed_dt).expect("adv c e3");
            events_b.extend(b.drain_events());
            events_c.extend(c.drain_events());
            for r in b.drain_lockstep_tick_records() {
                ticks_b.insert(r.gameplay_tick, r);
            }
            for r in c.drain_lockstep_tick_records() {
                ticks_c.insert(r.gameplay_tick, r);
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // Exact-once OrderApplied(601) on both B and C, and NO duplicate 501/502!
        assert_eq!(
            events_b
                .iter()
                .filter(|e| matches!(e, GameEvent::OrderApplied { id: 501, .. }))
                .count(),
            1
        );
        assert_eq!(
            events_b
                .iter()
                .filter(|e| matches!(e, GameEvent::OrderApplied { id: 601, .. }))
                .count(),
            1
        );
        assert_eq!(
            events_c
                .iter()
                .filter(|e| matches!(e, GameEvent::OrderApplied { id: 601, .. }))
                .count(),
            1
        );

        // Bit-exact state_hash AND extended_state_hash across EVERY confirmed tick in epoch 2 & 3!
        for t in (join_rec_c.activation_tick + 1)..=target_e3 {
            let rb = ticks_b.get(&t).unwrap_or_else(|| panic!("B missing tick {t}"));
            let rc = ticks_c.get(&t).unwrap_or_else(|| panic!("C missing tick {t}"));
            assert_eq!(rb.state_hash, rc.state_hash, "state_hash diff at tick {t} ({sync_mode:?})");
            assert_eq!(
                rb.extended_state_hash, rc.extended_state_hash,
                "extended_state_hash diff at tick {t} ({sync_mode:?})"
            );
        }
    }

    #[test]
    fn dynamic_room_late_join_and_host_migration_rollback() {
        run_late_join_and_host_migration_flow(SyncMode::Rollback);
    }

    #[test]
    fn dynamic_room_late_join_and_host_migration_lockstep() {
        run_late_join_and_host_migration_flow(SyncMode::Lockstep);
    }

    #[test]
    fn dynamic_room_solo_start_graceful_leave_and_rejoin() {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");
        let room = "dyn-solo-leave-rejoin";
        let seed = 0x1630_BB02;
        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);

        let mut a = LightyearAvianSession::new(make_dynamic_cfg(
            &sig_url,
            SyncMode::Rollback,
            1,
            1001,
            seed,
        ));
        a.join(room).expect("join a solo");
        let d0 = StdInstant::now() + Duration::from_secs(8);
        while StdInstant::now() < d0 && a.state() != SessionState::Ready {
            a.poll().expect("poll a");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(a.state(), SessionState::Ready);
        assert_eq!(a.diagnostics().roster, vec![1001]);
        for _ in 0..8 {
            a.poll().expect("poll a");
            a.advance(fixed_dt).expect("adv a");
        }
        assert!(a.progress().unwrap().calculated >= 6);

        // B joins -> epoch 2
        let mut b = LightyearAvianSession::new(make_dynamic_cfg(
            &sig_url,
            SyncMode::Rollback,
            2,
            1002,
            seed,
        ));
        b.join(room).expect("join b");
        let d1 = StdInstant::now() + Duration::from_secs(12);
        while StdInstant::now() < d1 && (b.state() != SessionState::Ready || a.diagnostics().epoch < 2)
        {
            a.poll().expect("poll a");
            b.poll().expect("poll b");
            a.advance(fixed_dt).expect("adv a");
            if b.state() == SessionState::Ready {
                b.advance(fixed_dt).expect("adv b");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(b.diagnostics().epoch, 2);
        assert_eq!(a.diagnostics().roster, vec![1001, 1002]);

        // B leaves gracefully -> A cleanly returns to solo epoch 3
        b.leave();
        let d2 = StdInstant::now() + Duration::from_secs(8);
        while StdInstant::now() < d2 && a.diagnostics().epoch < 3 {
            a.poll().expect("poll a leave");
            a.advance(fixed_dt).expect("adv a leave");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(a.diagnostics().epoch, 3);
        assert_eq!(a.diagnostics().roster, vec![1001]);

        // B rejoins -> epoch 4 with clean state, zero ghost entity
        b.join(room).expect("rejoin b");
        let d3 = StdInstant::now() + Duration::from_secs(12);
        while StdInstant::now() < d3 && (b.state() != SessionState::Ready || a.diagnostics().epoch < 4)
        {
            a.poll().expect("poll a rejoin");
            b.poll().expect("poll b rejoin");
            a.advance(fixed_dt).expect("adv a rejoin");
            if b.state() == SessionState::Ready {
                b.advance(fixed_dt).expect("adv b rejoin");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(a.diagnostics().epoch, 4);
        assert_eq!(b.diagnostics().epoch, 4);
        assert_eq!(a.diagnostics().roster, vec![1001, 1002]);
        assert_eq!(b.diagnostics().roster, vec![1001, 1002]);
    }

    #[test]
    fn dynamic_room_rejects_usurper_stale_packets_and_tampered_checkpoint() {
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");
        let room = "dyn-security";
        let seed = 0x1630_CC03;

        let mut a = LightyearAvianSession::new(make_dynamic_cfg(
            &sig_url,
            SyncMode::Rollback,
            1,
            1001,
            seed,
        ));
        a.join(room).expect("join a");
        let d0 = StdInstant::now() + Duration::from_secs(8);
        while StdInstant::now() < d0 && a.state() != SessionState::Ready {
            a.poll().expect("poll a");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(a.state(), SessionState::Ready);

        // 1. Stale ch0 packet from epoch 0 and unauthorized ch0 from non-roster peer 9999 are dropped.
        a.ingest_transport_ch0_packet(1001, wrap_ch0_epoch_packet(0, Bytes::from_static(b"old")));
        a.ingest_transport_ch0_packet(9999, wrap_ch0_epoch_packet(1, Bytes::from_static(b"spoof")));
        assert_eq!(a.diagnostics().dynamic_stats.stale_epoch_ch0_dropped, 1);
        assert_eq!(a.diagnostics().dynamic_stats.unauthorized_ch0_dropped, 1);

        // 2. Unauthorized newcomer 500 (< 1001!) attempting to send EpochProposal is ignored & counted.
        let fake_peer = PeerId(uuid::Uuid::new_v4());
        a.handle_dynamic_control_message(
            fake_peer,
            500,
            ControlMessage::EpochProposal {
                from_epoch: 1,
                target_epoch: 2,
                coordinator: 500,
                activation_tick: 5,
                next_roster: vec![500, 1001],
                added_players: vec![500],
                removed_players: Vec::new(),
                reason: "usurp".to_string(),
            },
        )
        .expect("usurper must not crash room");
        assert_eq!(a.diagnostics().dynamic_stats.unauthorized_ch1_dropped, 1);
        assert_eq!(a.diagnostics().epoch, 1);
        assert_eq!(a.host_player_id(), Some(1001));

        // 3. Connecting peer receiving tampered JoinCatchupBundle fails explicitly (no silent fork).
        let mut c = LightyearAvianSession::new(make_dynamic_cfg(
            &sig_url,
            SyncMode::Rollback,
            1,
            1003,
            seed,
        ));
        c.state = SessionState::Connecting;
        c.local_player_id = Some(1003);
        c.late_join_client = Some(LateJoinClientState {
            known_epoch: 1,
            host_id: 1001,
            active_roster: vec![1001],
            join_request_sent: true,
            started_at: Instant::now(),
            caught_up_checkpoint: None,
            catchup_snapshot_tick: None,
            catchup_replayed_ticks: 0,
        });
        let mut bad_cp = a.confirmed_history.latest_checkpoint().unwrap().clone();
        bad_cp.players[0].position[0] += 99.0; // tamper without updating hash!
        let err = c.handle_dynamic_control_message(
            fake_peer,
            1001,
            ControlMessage::JoinCatchupBundle {
                epoch: 1,
                coordinator: 1001,
                active_roster: vec![1001],
                snapshot_tick: bad_cp.tick,
                checkpoint: bad_cp.clone(),
                command_tail: Vec::new(),
                tail_tick: bad_cp.tick,
                tail_state_hash: bad_cp.state_hash.clone(),
                tail_extended_state_hash: bad_cp.extended_state_hash.clone(),
            },
        );
        assert!(err.is_err(), "tampered checkpoint MUST fail explicitly");
        assert_eq!(c.state(), SessionState::Failed);
    }

    #[test]
    fn net12_signaling_loss_preserves_active_lightyear_webrtc_channels_and_blocks_newcomer() {
        let mut server =
            spawn_signaling_server_handle("127.0.0.1:0").expect("spawn shutdownable signaling");
        let sig_url = format!("ws://{}", server.addr());
        let room = "net12-lightyear-unit";
        let seed = 0x1630_1212;
        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);

        let mut a = LightyearAvianSession::new(make_dynamic_cfg(
            &sig_url,
            SyncMode::Rollback,
            2,
            1001,
            seed,
        ));
        let mut b = LightyearAvianSession::new(make_dynamic_cfg(
            &sig_url,
            SyncMode::Rollback,
            2,
            1002,
            seed,
        ));
        a.join(room).expect("join a");
        b.join(room).expect("join b");

        let d0 = StdInstant::now() + Duration::from_secs(10);
        while StdInstant::now() < d0
            && (a.state() != SessionState::Ready || b.state() != SessionState::Ready)
        {
            a.poll().expect("poll a");
            b.poll().expect("poll b");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(a.diagnostics().signaling_status, SignalingStatus::Connected);
        assert_eq!(b.diagnostics().signaling_status, SignalingStatus::Connected);

        // Shut down signaling server abruptly!
        server.shutdown();

        let loss_deadline = StdInstant::now() + Duration::from_secs(6);
        while StdInstant::now() < loss_deadline
            && (a.diagnostics().signaling_status != SignalingStatus::Lost
                || b.diagnostics().signaling_status != SignalingStatus::Lost)
        {
            a.poll().expect("poll a after sig loss");
            b.poll().expect("poll b after sig loss");
            a.advance(fixed_dt).expect("adv a after sig loss");
            b.advance(fixed_dt).expect("adv b after sig loss");
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(a.diagnostics().signaling_status, SignalingStatus::Lost);
        assert_eq!(b.diagnostics().signaling_status, SignalingStatus::Lost);
        assert!(a.diagnostics().signaling_error.is_some());
        assert!(b.diagnostics().signaling_error.is_some());

        // Active room continues exchanging inputs and advancing confirmed ticks!
        let conf_before = a.progress().unwrap().confirmed.unwrap_or(0);
        a.submit(Command::MoveOrder {
            id: 1201,
            target: [5.0, -5.0],
        })
        .expect("submit after sig loss");

        let mut ev_a = Vec::new();
        let mut ev_b = Vec::new();
        let post_deadline = StdInstant::now() + Duration::from_secs(5);
        while StdInstant::now() < post_deadline
            && (a.progress().unwrap().confirmed.unwrap_or(0) < conf_before + 10
                || b.progress().unwrap().confirmed.unwrap_or(0) < conf_before + 10)
        {
            a.poll().expect("poll a post sig");
            b.poll().expect("poll b post sig");
            a.advance(fixed_dt).expect("adv a post sig");
            b.advance(fixed_dt).expect("adv b post sig");
            ev_a.extend(a.drain_events());
            ev_b.extend(b.drain_events());
            std::thread::sleep(Duration::from_millis(12));
        }
        assert_eq!(a.state(), SessionState::Ready);
        assert_eq!(b.state(), SessionState::Ready);
        assert_eq!(a.diagnostics().peer_count, 1);
        assert_eq!(b.diagnostics().peer_count, 1);
        assert!(a.progress().unwrap().confirmed.unwrap_or(0) >= conf_before + 10);
        assert!(b.progress().unwrap().confirmed.unwrap_or(0) >= conf_before + 10);
        assert!(ev_a.iter().any(|e| matches!(e, GameEvent::OrderApplied { id: 1201, .. })));
        assert!(ev_b.iter().any(|e| matches!(e, GameEvent::OrderApplied { id: 1201, .. })));

        // Newcomer C cannot join while signaling is down and fails cleanly with SignalingStatus::Lost.
        let mut c = LightyearAvianSession::new(make_dynamic_cfg(
            &sig_url,
            SyncMode::Rollback,
            1,
            1003,
            seed,
        ));
        c.join(room).expect("join c while sig down");
        let c_deadline = StdInstant::now() + Duration::from_secs(8);
        while StdInstant::now() < c_deadline && c.state() != SessionState::Failed {
            let _ = c.poll();
            a.poll().expect("poll a during c fail");
            b.poll().expect("poll b during c fail");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(c.state(), SessionState::Failed);
        assert_eq!(c.diagnostics().signaling_status, SignalingStatus::Lost);
        assert_eq!(c.diagnostics().peer_count, 0);
        assert_eq!(a.state(), SessionState::Ready);
        assert_eq!(b.state(), SessionState::Ready);
    }

    fn make_synthetic_ready_session(
        local_id: PlayerId,
        roster: Vec<PlayerId>,
        confirmed_tick: u64,
    ) -> (LightyearAvianSession, ArenaWorldCheckpoint, ArenaWorldCheckpoint) {
        let seed = 0x5150_1630;
        let mut s = LightyearAvianSession::new(make_dynamic_cfg(
            "ws://127.0.0.1:1",
            SyncMode::Rollback,
            roster.len(),
            local_id,
            seed,
        ));
        let mut app = s.build_headless_app("synth-room");
        let poses = compute_spawn_poses(seed, ARENA_HALF_EXTENT, &roster);
        {
            let mut cmds = app.world_mut().commands();
            sr2_arena_avian::spawn_arena_static_geometry(&mut cmds, ARENA_HALF_EXTENT);
            for p in &poses {
                cmds.spawn(sr2_arena_avian::player_unit_bundle(p));
            }
        }
        app.world_mut().flush();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
        app.update();

        let cp0 = capture_world_checkpoint(app.world_mut(), 0);
        let mut last_cp = cp0.clone();
        s.confirmed_history.clear_with_base(cp0.clone());

        for t in 1..=confirmed_tick {
            let mut inputs = BTreeMap::new();
            for &pid in &roster {
                inputs.insert(pid, TickInput::empty());
            }
            let (next_cp, _) = replay_checkpoint_tail(&last_cp, &[(t, inputs.clone())])
                .expect("synthetic step");
            s.confirmed_history
                .record_confirmed(t, next_cp.clone(), inputs);
            last_cp = next_cp;
        }

        s.state = SessionState::Ready;
        s.epoch = 1;
        s.local_player_id = Some(local_id);
        s.local_roster = Some(roster);
        s.lockstep_executed_tick = confirmed_tick;
        s.cached_progress = Some(Progress {
            epoch: 1,
            calculated: confirmed_tick,
            confirmed: (confirmed_tick > 0).then_some(confirmed_tick),
        });
        s.app = Some(app);
        (s, cp0, last_cp)
    }

    #[test]
    fn quorum_blocks_1_plus_1_2_plus_2_and_minority_while_allowing_2_of_3_and_graceful_2_to_1() {
        let bset = |ids: &[PlayerId]| -> BTreeSet<PlayerId> { ids.iter().copied().collect() };

        // Pure quorum rule checks
        assert!(matches!(
            evaluate_recovery_quorum(&[1001, 1002], &bset(&[1002]), &bset(&[])),
            RecoveryQuorumOutcome::InsufficientQuorum { surviving_count: 1, effective_base_count: 2, .. }
        ));
        assert!(matches!(
            evaluate_recovery_quorum(&[1001, 1002, 1003, 1004], &bset(&[1003, 1004]), &bset(&[])),
            RecoveryQuorumOutcome::InsufficientQuorum { surviving_count: 2, effective_base_count: 4, .. }
        ));
        assert!(matches!(
            evaluate_recovery_quorum(&[1001, 1002, 1003], &bset(&[1002, 1003]), &bset(&[])),
            RecoveryQuorumOutcome::InsufficientQuorum { surviving_count: 1, effective_base_count: 3, .. }
        ));
        assert!(matches!(
            evaluate_recovery_quorum(&[1001, 1002, 1003, 1004, 1005], &bset(&[1003, 1004, 1005]), &bset(&[])),
            RecoveryQuorumOutcome::InsufficientQuorum { surviving_count: 2, effective_base_count: 5, .. }
        ));
        assert_eq!(
            evaluate_recovery_quorum(&[1001, 1002, 1003], &bset(&[1001]), &bset(&[])),
            RecoveryQuorumOutcome::StrictMajority { surviving_count: 2, effective_base_count: 3 }
        );
        assert_eq!(
            evaluate_recovery_quorum(&[1001, 1002], &bset(&[1002]), &bset(&[1002])),
            RecoveryQuorumOutcome::GracefulOnly
        );
        // 3 peers: 1 graceful + 1 ungraceful -> remaining 1 vs 2 (1+1 ambiguity) MUST fail closed!
        assert!(matches!(
            evaluate_recovery_quorum(&[1001, 1002, 1003], &bset(&[1002, 1003]), &bset(&[1002])),
            RecoveryQuorumOutcome::InsufficientQuorum { surviving_count: 1, effective_base_count: 2, .. }
        ));
        // 4 peers: 1 graceful + 1 ungraceful -> 2 of effective 3 (strict majority) succeeds!
        assert_eq!(
            evaluate_recovery_quorum(&[1001, 1002, 1003, 1004], &bset(&[1003, 1004]), &bset(&[1003])),
            RecoveryQuorumOutcome::StrictMajority { surviving_count: 2, effective_base_count: 3 }
        );

        // 1. 1+1 unclear disconnect: BOTH peers fail closed without creating independent epoch 2!
        let (mut s_a, _, _) = make_synthetic_ready_session(1001, vec![1001, 1002], 5);
        let (mut s_b, _, _) = make_synthetic_ready_session(1002, vec![1001, 1002], 5);
        assert!(s_a.handle_active_peer_departure(1002, false).is_err());
        assert!(s_b.handle_active_peer_departure(1001, false).is_err());
        assert_eq!(s_a.state(), SessionState::Failed);
        assert_eq!(s_b.state(), SessionState::Failed);
        assert_eq!(s_a.diagnostics().epoch, 1);
        assert_eq!(s_b.diagnostics().epoch, 1);

        // 2. 2+2 network partition: BOTH halves fail closed without creating competing epoch 2s!
        let roster4 = vec![1001, 1002, 1003, 1004];
        let (mut p1, _, _) = make_synthetic_ready_session(1001, roster4.clone(), 5);
        let (mut p3, _, _) = make_synthetic_ready_session(1003, roster4.clone(), 5);
        // Half A loses 1003 (3 of 4 ok so far), then loses 1004 (2 of 4 -> 2+2 split -> fail closed!)
        assert!(p1.handle_active_peer_departure(1003, false).is_ok());
        assert_eq!(p1.state(), SessionState::Ready);
        assert!(p1.handle_active_peer_departure(1004, false).is_err());
        assert_eq!(p1.state(), SessionState::Failed);
        assert_eq!(p1.diagnostics().epoch, 1);
        // Half B loses 1001, then loses 1002 -> fail closed!
        assert!(p3.handle_active_peer_departure(1001, false).is_ok());
        assert!(p3.handle_active_peer_departure(1002, false).is_err());
        assert_eq!(p3.state(), SessionState::Failed);
        assert_eq!(p3.diagnostics().epoch, 1);

        // 3. Minority (1 of 3) fails closed!
        let (mut m1, _, _) = make_synthetic_ready_session(1001, vec![1001, 1002, 1003], 5);
        assert!(m1.handle_active_peer_departure(1002, false).is_ok());
        assert!(m1.handle_active_peer_departure(1003, false).is_err());
        assert_eq!(m1.state(), SessionState::Failed);
        assert_eq!(m1.diagnostics().epoch, 1);

        // 4. Proven graceful 2 -> 1 solo continuation succeeds cleanly!
        let (mut g1, _, _) = make_synthetic_ready_session(1001, vec![1001, 1002], 5);
        let fake_peer = PeerId(uuid::Uuid::new_v4());
        g1.handle_dynamic_control_message(
            fake_peer,
            1002,
            ControlMessage::Leaving {
                epoch: 1,
                player_id: 1002,
            },
        )
        .expect("graceful 2->1 must succeed");
        assert_eq!(g1.state(), SessionState::Ready);
        assert_eq!(g1.diagnostics().epoch, 2);
        assert_eq!(g1.diagnostics().roster, vec![1001]);

        // 5. Live WebRTC 2-of-3 ungraceful crash migration succeeds!
        let addr = spawn_signaling_server("127.0.0.1:0").expect("spawn signaling");
        let sig_url = format!("ws://{addr}");
        let room = "dyn-2-of-3-crash";
        let seed = 0x20F3_1630;
        let mut a = LightyearAvianSession::new(make_dynamic_cfg(&sig_url, SyncMode::Rollback, 3, 1001, seed));
        let mut b = LightyearAvianSession::new(make_dynamic_cfg(&sig_url, SyncMode::Rollback, 3, 1002, seed));
        let mut c = LightyearAvianSession::new(make_dynamic_cfg(&sig_url, SyncMode::Rollback, 3, 1003, seed));
        a.join(room).unwrap();
        b.join(room).unwrap();
        c.join(room).unwrap();
        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);
        let deadline = StdInstant::now() + Duration::from_secs(12);
        while StdInstant::now() < deadline
            && !(a.state() == SessionState::Ready
                && b.state() == SessionState::Ready
                && c.state() == SessionState::Ready)
        {
            a.poll().unwrap();
            b.poll().unwrap();
            c.poll().unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(a.state(), SessionState::Ready);
        assert_eq!(b.state(), SessionState::Ready);
        assert_eq!(c.state(), SessionState::Ready);
        for _ in 0..8 {
            a.poll().unwrap();
            b.poll().unwrap();
            c.poll().unwrap();
            a.advance(fixed_dt).unwrap();
            b.advance(fixed_dt).unwrap();
            c.advance(fixed_dt).unwrap();
            std::thread::sleep(Duration::from_millis(12));
        }
        // Abrupt crash of host A (drop without leave() / no ControlMessage::Leaving!)
        drop(a);
        let mig_deadline = StdInstant::now() + Duration::from_secs(12);
        while StdInstant::now() < mig_deadline
            && !(b.diagnostics().epoch == 2 && c.diagnostics().epoch == 2)
        {
            b.poll().unwrap();
            c.poll().unwrap();
            if b.state() == SessionState::Ready {
                let _ = b.advance(fixed_dt);
            }
            if c.state() == SessionState::Ready {
                let _ = c.advance(fixed_dt);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(b.state(), SessionState::Ready);
        assert_eq!(c.state(), SessionState::Ready);
        assert_eq!(b.diagnostics().epoch, 2);
        assert_eq!(c.diagnostics().epoch, 2);
        assert_eq!(b.host_player_id(), Some(1002));
        assert_eq!(c.host_player_id(), Some(1002));
        assert_eq!(b.diagnostics().roster, vec![1002, 1003]);
        assert_eq!(c.diagnostics().roster, vec![1002, 1003]);
    }

    #[test]
    fn recovery_and_commit_validation_rejects_missing_hashes_disagreement_forged_removal_future_leaving_rollback_and_handles_early_commit_race() {
        let fake_peer = PeerId(uuid::Uuid::new_v4());
        let roster3 = vec![1001, 1002, 1003];

        // 1. Future-epoch Leaving MUST be dropped and NOT applied to epoch 1!
        let (mut s_fut, _, _) = make_synthetic_ready_session(1001, roster3.clone(), 5);
        s_fut
            .handle_dynamic_control_message(
                fake_peer,
                1002,
                ControlMessage::Leaving {
                    epoch: 2,
                    player_id: 1002,
                },
            )
            .expect("future Leaving must be ignored, not crash");
        assert_eq!(s_fut.diagnostics().epoch, 1);
        assert_eq!(s_fut.diagnostics().roster, roster3);
        assert_eq!(s_fut.diagnostics().dynamic_stats.stale_epoch_ch1_dropped, 1);
        assert!(s_fut.active_recovery.is_none());

        // 2. Missing hashes at T_common in RecoveryState MUST fail closed (never commit)!
        let (mut s_miss, _, cp5) = make_synthetic_ready_session(1002, roster3.clone(), 5);
        s_miss.handle_active_peer_departure(1001, false).unwrap();
        let err = s_miss.handle_dynamic_control_message(
            fake_peer,
            1003,
            ControlMessage::RecoveryState {
                from_epoch: 1,
                target_epoch: 2,
                player_id: 1003,
                departed_players: vec![1001],
                max_confirmed_tick: 5,
                recent_hashes: Vec::new(), // Missing T_common=5 hashes!
                checkpoint_at_max: Some(cp5.clone()),
                recent_confirmed_inputs: Vec::new(),
            },
        );
        assert!(err.is_err(), "missing T_common hash must fail closed");
        assert_eq!(s_miss.state(), SessionState::Failed);
        assert_eq!(s_miss.diagnostics().epoch, 1);

        // 3. Disagreed departed_players ({1001} vs {1001, 1004}) MUST NOT commit even though subset!
        let roster4 = vec![1001, 1002, 1003, 1004];
        let (mut s_dis, _, cp5_4) = make_synthetic_ready_session(1002, roster4.clone(), 5);
        s_dis.handle_active_peer_departure(1001, false).unwrap();
        // Peer 1003 reports departed=[1001, 1004], peer 1004 reports departed=[1001] -> disagreement!
        s_dis
            .handle_dynamic_control_message(
                fake_peer,
                1003,
                ControlMessage::RecoveryState {
                    from_epoch: 1,
                    target_epoch: 2,
                    player_id: 1003,
                    departed_players: vec![1001, 1004],
                    max_confirmed_tick: 5,
                    recent_hashes: vec![(
                        5,
                        cp5_4.state_hash.clone(),
                        cp5_4.extended_state_hash.clone(),
                    )],
                    checkpoint_at_max: Some(cp5_4.clone()),
                    recent_confirmed_inputs: Vec::new(),
                },
            )
            .unwrap();
        s_dis
            .handle_dynamic_control_message(
                fake_peer,
                1004,
                ControlMessage::RecoveryState {
                    from_epoch: 1,
                    target_epoch: 2,
                    player_id: 1004,
                    departed_players: vec![1001],
                    max_confirmed_tick: 5,
                    recent_hashes: vec![(
                        5,
                        cp5_4.state_hash.clone(),
                        cp5_4.extended_state_hash.clone(),
                    )],
                    checkpoint_at_max: Some(cp5_4.clone()),
                    recent_confirmed_inputs: Vec::new(),
                },
            )
            .unwrap();
        // Must NOT have committed epoch 2 and must NOT have added 1004 on hearsay!
        assert_eq!(s_dis.diagnostics().epoch, 1);
        assert!(s_dis.pending_epoch_activation.is_none());
        assert_eq!(
            s_dis.active_recovery.as_ref().unwrap().departed_players,
            [1001].into_iter().collect()
        );

        // 4. Forged EpochCommit attempting to evict live host 1001 is deferred (NOT applied, 0 events)
        //    and dropped after grace without changing epoch or host!
        let (mut s_live, _, cp5_live) = make_synthetic_ready_session(1003, roster3.clone(), 5);
        let forged_base = apply_roster_changes_to_checkpoint(&cp5_live, 2, &[], &[1001]);
        s_live
            .handle_dynamic_control_message(
                fake_peer,
                1002,
                ControlMessage::EpochCommit {
                    from_epoch: 1,
                    target_epoch: 2,
                    coordinator: 1002,
                    activation_tick: 5,
                    next_roster: vec![1002, 1003],
                    next_host_id: 1002,
                    added_players: Vec::new(),
                    removed_players: vec![1001],
                    reason: "host_migration".to_string(),
                    pre_change_state_hash: cp5_live.state_hash.clone(),
                    pre_change_extended_state_hash: cp5_live.extended_state_hash.clone(),
                    base_checkpoint: forged_base.clone(),
                    catchup_delta_tail: Vec::new(),
                },
            )
            .expect("unconfirmed eviction must be deferred, not applied");
        assert_eq!(s_live.diagnostics().epoch, 1);
        assert_eq!(s_live.host_player_id(), Some(1001));
        assert!(s_live.pending_epoch_activation.is_none());
        assert!(s_live.deferred_epoch_commit.is_some());
        assert!(s_live.drain_events().is_empty());
        // Simulate grace expiry while host 1001 stays alive -> commit dropped as unauthorized!
        s_live.deferred_epoch_commit.as_mut().unwrap().received_at =
            Instant::now() - Duration::from_secs(5);
        s_live.try_apply_deferred_epoch_commit().unwrap();
        assert!(s_live.deferred_epoch_commit.is_none());
        assert_eq!(s_live.diagnostics().epoch, 1);
        assert_eq!(s_live.host_player_id(), Some(1001));
        assert_eq!(s_live.diagnostics().dynamic_stats.unauthorized_ch1_dropped, 1);

        // 5. Early-commit race: EpochCommit removing 1001 arrives slightly BEFORE local
        //    PeerDisconnected(1001). Once local disconnect fires, commit validates & activates!
        let (mut s_race, _, cp5_race) = make_synthetic_ready_session(1003, roster3.clone(), 5);
        let race_base = apply_roster_changes_to_checkpoint(&cp5_race, 2, &[], &[1001]);
        s_race
            .handle_dynamic_control_message(
                fake_peer,
                1002,
                ControlMessage::EpochCommit {
                    from_epoch: 1,
                    target_epoch: 2,
                    coordinator: 1002,
                    activation_tick: 5,
                    next_roster: vec![1002, 1003],
                    next_host_id: 1002,
                    added_players: Vec::new(),
                    removed_players: vec![1001],
                    reason: "host_migration".to_string(),
                    pre_change_state_hash: cp5_race.state_hash.clone(),
                    pre_change_extended_state_hash: cp5_race.extended_state_hash.clone(),
                    base_checkpoint: race_base,
                    catchup_delta_tail: Vec::new(),
                },
            )
            .unwrap();
        assert_eq!(s_race.diagnostics().epoch, 1);
        assert!(s_race.deferred_epoch_commit.is_some());
        // Local disconnect arrives -> deferred commit now passes local proof & begins epoch 2!
        s_race.handle_active_peer_departure(1001, false).unwrap();
        assert_eq!(s_race.diagnostics().epoch, 2);
        assert!(s_race.pending_epoch_activation.is_some());
        assert!(s_race.deferred_epoch_commit.is_none());

        // 6. EpochCommit attempting to roll back already-confirmed tick (act=3 < confirmed=5) fails closed!
        let (mut s_rb, _, _) = make_synthetic_ready_session(1003, roster3.clone(), 5);
        s_rb.locally_disconnected_players.insert(1001);
        let cp3 = s_rb.confirmed_history.checkpoint_at(3).unwrap().clone();
        let rb_base = apply_roster_changes_to_checkpoint(&cp3, 2, &[], &[1001]);
        let rb_err = s_rb.handle_dynamic_control_message(
            fake_peer,
            1002,
            ControlMessage::EpochCommit {
                from_epoch: 1,
                target_epoch: 2,
                coordinator: 1002,
                activation_tick: 3,
                next_roster: vec![1002, 1003],
                next_host_id: 1002,
                added_players: Vec::new(),
                removed_players: vec![1001],
                reason: "host_migration".to_string(),
                pre_change_state_hash: cp3.state_hash.clone(),
                pre_change_extended_state_hash: cp3.extended_state_hash.clone(),
                base_checkpoint: rb_base,
                catchup_delta_tail: Vec::new(),
            },
        );
        assert!(rb_err.is_err(), "commit rolling back confirmed tick must fail closed");
        assert_eq!(s_rb.state(), SessionState::Failed);

        // 7. Invalid EpochCommit with recovery tail containing MoveOrder MUST fail closed AND
        //    publish ZERO GameEvents before validation finishes!
        let (mut s_noev, _, cp5_noev) = make_synthetic_ready_session(1003, roster3.clone(), 5);
        s_noev.locally_disconnected_players.insert(1001);
        let mut t6_inputs = BTreeMap::new();
        let mut in2 = TickInput::empty();
        in2.orders
            .push(sr2_protocol::TickOrder::move_primary(999, [3.0, 3.0]));
        t6_inputs.insert(1001, TickInput::empty());
        t6_inputs.insert(1002, in2);
        t6_inputs.insert(1003, TickInput::empty());
        let (cp6, _) = replay_checkpoint_tail(&cp5_noev, &[(6, t6_inputs.clone())]).unwrap();
        let valid_base6 = apply_roster_changes_to_checkpoint(&cp6, 2, &[], &[1001]);
        let bad_ev_err = s_noev.handle_dynamic_control_message(
            fake_peer,
            1002,
            ControlMessage::EpochCommit {
                from_epoch: 1,
                target_epoch: 2,
                coordinator: 1002,
                activation_tick: 6,
                next_roster: vec![1002, 1003],
                next_host_id: 1002,
                added_players: Vec::new(),
                removed_players: vec![1001],
                reason: "host_migration".to_string(),
                pre_change_state_hash: "wrong-pre-change-hash".to_string(),
                pre_change_extended_state_hash: cp6.extended_state_hash.clone(),
                base_checkpoint: valid_base6,
                catchup_delta_tail: to_wire_tail(vec![(6, t6_inputs)]),
            },
        );
        assert!(bad_ev_err.is_err(), "mismatched pre-change hash must fail closed");
        assert_eq!(s_noev.state(), SessionState::Failed);
        assert!(
            s_noev.drain_events().is_empty(),
            "NO GameEvent may be published before EpochCommit validation succeeds!"
        );
    }
}
