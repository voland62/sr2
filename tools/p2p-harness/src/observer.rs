use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sr2_protocol::{
    ArenaSnapshot, NetConnectionState, PlayerId, SignalingStatus, SyncDiagnostics, SyncStatus,
};

use crate::assertions::{
    FirstDivergenceRecord, MissingTickGap, ToleranceConfig, ToleranceViolation, WindowAnalysis,
};
use crate::peer::{PeerEvent, PeerHashResolution};
use crate::state_diff::{DistributionStats, FieldDiff, compare_snapshots};

/// Single observed post-tick state captured for a peer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservedPeerTick {
    pub wall_ms: u64,
    pub room_id: String,
    pub local_peer_id: Option<String>,
    pub local_player_id: Option<PlayerId>,
    pub host_player_id: Option<PlayerId>,
    pub is_host: bool,
    pub net_state: NetConnectionState,
    #[serde(default)]
    pub signaling_status: SignalingStatus,
    pub peer_count: usize,
    pub connected_player_ids: Vec<PlayerId>,
    pub sync_ok: bool,
    pub sync_status: SyncStatus,
    pub synced_from_host: bool,
    pub state_hash: String,
    pub snapshot: ArenaSnapshot,
}

/// Phase marker recorded on the run timeline for window slicing and replay correlation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhaseMarker {
    pub label: String,
    pub wall_ms: u64,
    pub peer_ticks: BTreeMap<String, u64>,
}

/// Per-peer summary of built-in `StateHashCheck` protocol activity observed during the run.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PeerHashCheckReport {
    pub sent: u64,
    pub expected_checks: u64,
    pub non_host_connected_ticks: u64,
    pub received: u64,
    pub matched_tick: u64,
    pub equal: u64,
    pub mismatched: u64,
    pub queued_early: u64,
    pub duplicated: u64,
    pub expired: u64,
    pub ignored_wrong_host: u64,
    pub ignored_stale_epoch: u64,
    pub skipped_tick_mismatch: u64,
    pub tick_deltas_remote_minus_local: Vec<i64>,
    pub one_sec_samples_total: u64,
    pub one_sec_samples_ok: u64,
    pub one_sec_samples_desync: u64,
    pub one_sec_samples_unknown: u64,
    pub one_sec_samples_synced: u64,
    pub one_sec_samples_diverged: u64,
    pub one_sec_samples_stale: u64,
    pub one_sec_samples_recovering: u64,
    pub match_rate: Option<f64>,
    pub coverage: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub final_sync_diagnostics: Option<SyncDiagnostics>,
}

impl PeerHashCheckReport {
    pub fn finalize(&mut self, expected_checks: u64) {
        self.expected_checks = expected_checks;
        self.match_rate = if self.matched_tick > 0 {
            Some(self.equal as f64 / self.matched_tick as f64)
        } else {
            None
        };
        self.coverage = if self.expected_checks > 0 {
            Some(self.matched_tick as f64 / self.expected_checks as f64)
        } else {
            None
        };
    }
}

#[derive(Debug, Clone)]
struct HostHashBroadcast {
    host_peer: String,
    host_player_id: Option<PlayerId>,
    room_id: Option<String>,
    check_tick: u64,
    wall_ms: u64,
}

/// Entry streamed to `timeline.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineRecord {
    pub seq: u64,
    pub wall_ms: u64,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tick: Option<u64>,
    pub detail: serde_json::Value,
}

/// Entry streamed to `peer-<name>.jsonl`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerArtifactRecord {
    pub peer: String,
    pub host_wall_ms: u64,
    pub event: PeerEvent,
}

/// Independent observer collecting all per-tick snapshots & events and streaming artifacts.
pub struct Observer {
    run_dir: Option<PathBuf>,
    timeline_writer: Option<BufWriter<File>>,
    peer_writers: BTreeMap<String, BufWriter<File>>,
    seq: u64,
    /// Per logical peer name: tick -> latest observed state for that tick.
    /// Note: if a peer resets its tick (e.g. RoomStateSync), we also track epoch increments.
    snapshots_by_peer: BTreeMap<String, Vec<ObservedPeerTick>>,
    hash_reports: BTreeMap<String, PeerHashCheckReport>,
    host_broadcasts: Vec<HostHashBroadcast>,
    last_one_sec_bucket: BTreeMap<String, u64>,
    phase_markers: Vec<PhaseMarker>,
}

impl Observer {
    pub fn new(run_dir: Option<PathBuf>) -> Result<Self, String> {
        let timeline_writer = if let Some(ref dir) = run_dir {
            fs::create_dir_all(dir)
                .map_err(|e| format!("failed to create artifact dir {}: {e}", dir.display()))?;
            let file = File::create(dir.join("timeline.jsonl"))
                .map_err(|e| format!("failed to create timeline.jsonl: {e}"))?;
            Some(BufWriter::new(file))
        } else {
            None
        };

        Ok(Self {
            run_dir,
            timeline_writer,
            peer_writers: BTreeMap::new(),
            seq: 0,
            snapshots_by_peer: BTreeMap::new(),
            hash_reports: BTreeMap::new(),
            host_broadcasts: Vec::new(),
            last_one_sec_bucket: BTreeMap::new(),
            phase_markers: Vec::new(),
        })
    }

    pub fn run_dir(&self) -> Option<&Path> {
        self.run_dir.as_deref()
    }

    pub fn record_timeline(
        &mut self,
        wall_ms: u64,
        kind: &str,
        peer: Option<&str>,
        tick: Option<u64>,
        detail: serde_json::Value,
    ) {
        self.seq += 1;
        let rec = TimelineRecord {
            seq: self.seq,
            wall_ms,
            kind: kind.to_string(),
            peer: peer.map(str::to_string),
            tick,
            detail,
        };
        if let Some(writer) = self.timeline_writer.as_mut() {
            let _ = serde_json::to_writer(&mut *writer, &rec);
            let _ = writer.write_all(b"\n");
        }
    }

    pub fn mark_phase(&mut self, label: impl Into<String>, wall_ms: u64, peer_ticks: BTreeMap<String, u64>) {
        let label = label.into();
        self.record_timeline(
            wall_ms,
            "phase_marker",
            None,
            None,
            serde_json::json!({
                "label": label,
                "peer_ticks": peer_ticks,
            }),
        );
        self.phase_markers.push(PhaseMarker {
            label,
            wall_ms,
            peer_ticks,
        });
    }

    pub fn phase_markers(&self) -> &[PhaseMarker] {
        &self.phase_markers
    }

    pub fn record_peer_event(&mut self, peer_name: &str, host_wall_ms: u64, event: &PeerEvent) {
        if let Some(ref dir) = self.run_dir {
            if !self.peer_writers.contains_key(peer_name) {
                let sanitized: String = peer_name
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' })
                    .collect();
                let path = dir.join(format!("peer-{sanitized}.jsonl"));
                if let Ok(file) = File::create(path) {
                    self.peer_writers
                        .insert(peer_name.to_string(), BufWriter::new(file));
                }
            }
            if let Some(writer) = self.peer_writers.get_mut(peer_name) {
                let rec = PeerArtifactRecord {
                    peer: peer_name.to_string(),
                    host_wall_ms,
                    event: event.clone(),
                };
                let _ = serde_json::to_writer(&mut *writer, &rec);
                let _ = writer.write_all(b"\n");
            }
        }

        match event {
            PeerEvent::TickSnapshot {
                room_id,
                local_peer_id,
                local_player_id,
                host_player_id,
                is_host,
                net_state,
                signaling_status,
                peer_count,
                connected_player_ids,
                sync_ok,
                sync_status,
                sync_diagnostics,
                synced_from_host,
                state_hash,
                snapshot,
                ..
            } => {
                let obs = ObservedPeerTick {
                    wall_ms: host_wall_ms,
                    room_id: room_id.clone(),
                    local_peer_id: local_peer_id.clone(),
                    local_player_id: *local_player_id,
                    host_player_id: *host_player_id,
                    is_host: *is_host,
                    net_state: *net_state,
                    signaling_status: *signaling_status,
                    peer_count: *peer_count,
                    connected_player_ids: connected_player_ids.clone(),
                    sync_ok: *sync_ok,
                    sync_status: *sync_status,
                    synced_from_host: *synced_from_host,
                    state_hash: state_hash.clone(),
                    snapshot: snapshot.clone(),
                };
                self.snapshots_by_peer
                    .entry(peer_name.to_string())
                    .or_default()
                    .push(obs);

                let rep = self.hash_reports.entry(peer_name.to_string()).or_default();
                if *net_state == NetConnectionState::Connected && !*is_host && *peer_count > 0 {
                    rep.non_host_connected_ticks += 1;
                }
                rep.final_sync_diagnostics = Some(sync_diagnostics.clone());

                // Sample 1-second buckets to track all 5 SyncStatus states over wall time.
                let bucket = host_wall_ms / 1000;
                let prev = self.last_one_sec_bucket.get(peer_name).copied();
                if prev != Some(bucket) {
                    self.last_one_sec_bucket
                        .insert(peer_name.to_string(), bucket);
                    rep.one_sec_samples_total += 1;
                    if *sync_ok {
                        rep.one_sec_samples_ok += 1;
                    } else if *sync_status == SyncStatus::Diverged {
                        rep.one_sec_samples_desync += 1;
                    }
                    match sync_status {
                        SyncStatus::Unknown => rep.one_sec_samples_unknown += 1,
                        SyncStatus::Synced => rep.one_sec_samples_synced += 1,
                        SyncStatus::Diverged => rep.one_sec_samples_diverged += 1,
                        SyncStatus::Stale => rep.one_sec_samples_stale += 1,
                        SyncStatus::Recovering => rep.one_sec_samples_recovering += 1,
                    }
                }
            }
            PeerEvent::StateHashCheckSent {
                check_tick,
                state_hash,
                tick,
                ..
            } => {
                let rep = self.hash_reports.entry(peer_name.to_string()).or_default();
                rep.sent += 1;
                let latest_host_obs = self
                    .snapshots_by_peer
                    .get(peer_name)
                    .and_then(|v| v.last());
                self.host_broadcasts.push(HostHashBroadcast {
                    host_peer: peer_name.to_string(),
                    host_player_id: latest_host_obs.and_then(|o| o.local_player_id),
                    room_id: latest_host_obs.map(|o| o.room_id.clone()),
                    check_tick: *check_tick,
                    wall_ms: host_wall_ms,
                });
                self.record_timeline(
                    host_wall_ms,
                    "hash_check_sent",
                    Some(peer_name),
                    Some(*tick),
                    serde_json::json!({ "check_tick": check_tick, "state_hash": state_hash }),
                );
            }
            PeerEvent::StateHashCheckReceived {
                from_player,
                remote_tick,
                local_tick,
                resolution,
                status_after,
                ..
            } => {
                let rep = self.hash_reports.entry(peer_name.to_string()).or_default();
                rep.received += 1;
                rep.tick_deltas_remote_minus_local
                    .push(*remote_tick as i64 - *local_tick as i64);
                match resolution {
                    PeerHashResolution::MatchedEqual => {
                        rep.matched_tick += 1;
                        rep.equal += 1;
                    }
                    PeerHashResolution::MatchedDiverged => {
                        rep.matched_tick += 1;
                        rep.mismatched += 1;
                    }
                    PeerHashResolution::QueuedEarly => {
                        rep.queued_early += 1;
                    }
                    PeerHashResolution::Duplicate => {
                        rep.duplicated += 1;
                    }
                    PeerHashResolution::ExpiredOutOfWindow => {
                        rep.expired += 1;
                        rep.skipped_tick_mismatch += 1;
                    }
                    PeerHashResolution::IgnoredWrongHost => {
                        rep.ignored_wrong_host += 1;
                    }
                    PeerHashResolution::IgnoredStaleEpoch => {
                        rep.ignored_stale_epoch += 1;
                    }
                    PeerHashResolution::IgnoredSelf => {}
                }
                self.record_timeline(
                    host_wall_ms,
                    "hash_check_received",
                    Some(peer_name),
                    Some(*local_tick),
                    serde_json::json!({
                        "from_player": from_player,
                        "remote_tick": remote_tick,
                        "local_tick": local_tick,
                        "resolution": resolution,
                        "status_after": status_after,
                    }),
                );
            }
            PeerEvent::StateHashCheckResolved {
                from_player,
                remote_tick,
                local_tick,
                resolution,
                status_after,
                ..
            } => {
                let rep = self.hash_reports.entry(peer_name.to_string()).or_default();
                match resolution {
                    PeerHashResolution::MatchedEqual => {
                        rep.matched_tick += 1;
                        rep.equal += 1;
                    }
                    PeerHashResolution::MatchedDiverged => {
                        rep.matched_tick += 1;
                        rep.mismatched += 1;
                    }
                    PeerHashResolution::Duplicate => {
                        rep.duplicated += 1;
                    }
                    PeerHashResolution::ExpiredOutOfWindow => {
                        rep.expired += 1;
                        rep.skipped_tick_mismatch += 1;
                    }
                    PeerHashResolution::IgnoredWrongHost => {
                        rep.ignored_wrong_host += 1;
                    }
                    PeerHashResolution::IgnoredStaleEpoch => {
                        rep.ignored_stale_epoch += 1;
                    }
                    PeerHashResolution::QueuedEarly | PeerHashResolution::IgnoredSelf => {}
                }
                self.record_timeline(
                    host_wall_ms,
                    "hash_check_resolved",
                    Some(peer_name),
                    Some(*local_tick),
                    serde_json::json!({
                        "from_player": from_player,
                        "remote_tick": remote_tick,
                        "local_tick": local_tick,
                        "resolution": resolution,
                        "status_after": status_after,
                    }),
                );
            }
            PeerEvent::LocalAssigned {
                tick,
                peer_id,
                player_id,
                ..
            } => {
                self.record_timeline(
                    host_wall_ms,
                    "local_assigned",
                    Some(peer_name),
                    Some(*tick),
                    serde_json::json!({ "peer_id": peer_id, "player_id": player_id }),
                );
            }
            PeerEvent::SignalingStatusChanged {
                tick,
                status,
                error,
                ..
            } => {
                self.record_timeline(
                    host_wall_ms,
                    "signaling_status_changed",
                    Some(peer_name),
                    Some(*tick),
                    serde_json::json!({ "status": status, "error": error }),
                );
            }
            PeerEvent::PeerConnected {
                tick,
                peer_id,
                player_id,
                ..
            } => {
                self.record_timeline(
                    host_wall_ms,
                    "peer_connected",
                    Some(peer_name),
                    Some(*tick),
                    serde_json::json!({ "peer_id": peer_id, "player_id": player_id }),
                );
            }
            PeerEvent::PeerDisconnected {
                tick,
                peer_id,
                player_id,
                ..
            } => {
                self.record_timeline(
                    host_wall_ms,
                    "peer_disconnected",
                    Some(peer_name),
                    Some(*tick),
                    serde_json::json!({ "peer_id": peer_id, "player_id": player_id }),
                );
            }
            PeerEvent::RoomStateSyncApplied {
                tick,
                from_player,
                snapshot_tick,
                prev_local_tick,
                player_count,
                ..
            } => {
                self.record_timeline(
                    host_wall_ms,
                    "room_state_sync_applied",
                    Some(peer_name),
                    Some(*tick),
                    serde_json::json!({
                        "from_player": from_player,
                        "snapshot_tick": snapshot_tick,
                        "prev_local_tick": prev_local_tick,
                        "player_count": player_count,
                    }),
                );
            }
            PeerEvent::HostChanged {
                tick,
                previous,
                current,
                ..
            } => {
                self.record_timeline(
                    host_wall_ms,
                    "host_changed",
                    Some(peer_name),
                    Some(*tick),
                    serde_json::json!({ "previous": previous, "current": current }),
                );
            }
            PeerEvent::NetError { tick, error, .. } => {
                self.record_timeline(
                    host_wall_ms,
                    "net_error",
                    Some(peer_name),
                    Some(*tick),
                    serde_json::json!({ "error": error }),
                );
            }
            _ => {}
        }
    }

    /// Computes expected checks for `receiver_peer` directly from the observed host broadcast
    /// schedule (`StateHashCheckSent`) intersected with `receiver_peer`'s active non-host
    /// participation intervals in the same room.
    fn expected_checks_for_peer(&self, receiver_peer: &str) -> u64 {
        let Some(snaps) = self.snapshots_by_peer.get(receiver_peer) else {
            return 0;
        };
        if snaps.is_empty() {
            return 0;
        }

        let mut expected = 0u64;
        for b in &self.host_broadcasts {
            if b.host_peer == receiver_peer {
                continue;
            }
            // Find the receiver snapshot closest in wall-time to the host's broadcast.
            let closest = snaps
                .iter()
                .min_by_key(|s| s.wall_ms.abs_diff(b.wall_ms));
            let Some(obs) = closest else {
                continue;
            };
            // Must be actively connected as a non-host in the same room around that broadcast
            // (within 1000ms wall-time so post-disconnect/pre-join broadcasts are excluded).
            if obs.wall_ms.abs_diff(b.wall_ms) > 1000 {
                continue;
            }
            if obs.net_state != NetConnectionState::Connected || obs.is_host || obs.peer_count == 0
            {
                continue;
            }
            if let Some(ref host_room) = b.room_id
                && &obs.room_id != host_room
            {
                continue;
            }
            if let Some(host_pid) = b.host_player_id
                && obs.host_player_id != Some(host_pid)
            {
                continue;
            }
            // Receiver must also reach or have observed ticks near `check_tick` (not killed before
            // the broadcast tick could be processed).
            let max_obs_tick = snaps.last().map_or(0, |s| s.snapshot.tick);
            if max_obs_tick < b.check_tick {
                continue;
            }
            expected += 1;
        }
        expected
    }

    pub fn hash_reports(&self) -> BTreeMap<String, PeerHashCheckReport> {
        let mut out = self.hash_reports.clone();
        for (peer_name, rep) in out.iter_mut() {
            let expected = self.expected_checks_for_peer(peer_name);
            rep.finalize(expected);
        }
        out
    }

    pub fn snapshots_for(&self, peer_name: &str) -> &[ObservedPeerTick] {
        self.snapshots_by_peer
            .get(peer_name)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Analyzes all pairwise observer comparisons for `active_peers` inside a host wall-time window.
    ///
    /// Coverage is measured over the full union tick span observed across all active peers
    /// (and cross-checked against wall-clock duration at `tick_rate_hz`), so leading, interior,
    /// and trailing boundary gaps are never hidden by intersecting ticks.
    pub fn analyze_window(
        &self,
        window_name: &str,
        active_peers: &[String],
        min_wall_ms: u64,
        max_wall_ms: u64,
        is_motion_window: bool,
        tolerances: &ToleranceConfig,
    ) -> WindowAnalysis {
        let mut per_peer_by_tick: BTreeMap<String, BTreeMap<u64, &ObservedPeerTick>> =
            BTreeMap::new();
        let mut all_ticks: BTreeSet<u64> = BTreeSet::new();
        let mut observed_tick_rate_hz: Option<u32> = None;

        for peer in active_peers {
            let map = per_peer_by_tick.entry(peer.clone()).or_default();
            if let Some(list) = self.snapshots_by_peer.get(peer) {
                for obs in list {
                    if obs.wall_ms >= min_wall_ms && obs.wall_ms <= max_wall_ms {
                        if observed_tick_rate_hz.is_none() {
                            observed_tick_rate_hz = Some(obs.snapshot.tick_rate_hz);
                        }
                        // Keep latest observation for a tick if RoomStateSync rolled tick backwards.
                        map.insert(obs.snapshot.tick, obs);
                        all_ticks.insert(obs.snapshot.tick);
                    }
                }
            }
        }

        let tick_rate_hz = observed_tick_rate_hz.unwrap_or(15);
        let window_duration_ms = max_wall_ms.saturating_sub(min_wall_ms);
        let expected_ticks_from_wall =
            ((window_duration_ms as u128 * tick_rate_hz as u128) / 1000) as usize;
        // Allow 1-tick phase slack when aligning wall-clock window edges to fixed ticks.
        let min_wall_expected = expected_ticks_from_wall.saturating_sub(1);

        // Compute tick lag samples across wall-time synchronized observations (~100ms buckets)
        let mut tick_lag_samples: Vec<f64> = Vec::new();
        if active_peers.len() >= 2 {
            let mut bucket_ticks: BTreeMap<u64, BTreeMap<&str, u64>> = BTreeMap::new();
            for peer in active_peers {
                if let Some(list) = self.snapshots_by_peer.get(peer) {
                    for obs in list {
                        if obs.wall_ms >= min_wall_ms && obs.wall_ms <= max_wall_ms {
                            let bucket = obs.wall_ms / 100;
                            bucket_ticks
                                .entry(bucket)
                                .or_default()
                                .insert(peer.as_str(), obs.snapshot.tick);
                        }
                    }
                }
            }
            for ticks in bucket_ticks.values() {
                if ticks.len() == active_peers.len() {
                    let min_t = *ticks.values().min().unwrap();
                    let max_t = *ticks.values().max().unwrap();
                    tick_lag_samples.push((max_t - min_t) as f64);
                }
            }
        }

        // Full union tick span across all active peers in the wall-time window
        // (captures missing ticks at BOTH window boundaries, not just interior gaps).
        let mut window_tick_span = match (all_ticks.first(), all_ticks.last()) {
            (Some(&lo), Some(&hi)) => Some((lo, hi)),
            _ => None,
        };

        // Reconcile single-tick clock-phase offsets strictly at the two outer window boundaries
        // (`lo` and `hi`), bounded to <= 1 tick period + poll jitter. Interior gaps, dropped ticks,
        // and multi-tick stalls are NEVER masked by this step.
        let phase_slack_ms = (1000u64 / (tick_rate_hz.max(1) as u64)).max(1) + 20;
        if let Some((lo, hi)) = window_tick_span {
            let lead_min_wall = min_wall_ms.saturating_sub(phase_slack_ms);
            let trail_max_wall = max_wall_ms.saturating_add(phase_slack_ms);

            for peer in active_peers {
                let Some(list) = self.snapshots_by_peer.get(peer) else {
                    continue;
                };
                let map = per_peer_by_tick.entry(peer.clone()).or_default();
                if !map.contains_key(&lo)
                    && let Some(obs) = list.iter().rev().find(|o| {
                        o.snapshot.tick == lo
                            && o.wall_ms >= lead_min_wall
                            && o.wall_ms < min_wall_ms
                    })
                {
                    map.insert(lo, obs);
                }
                if !map.contains_key(&hi)
                    && let Some(obs) = list.iter().find(|o| {
                        o.snapshot.tick == hi
                            && o.wall_ms > max_wall_ms
                            && o.wall_ms <= trail_max_wall
                    })
                {
                    map.insert(hi, obs);
                }
            }

            // If `hi` is only missing on peers whose clock was actively ticking (`hi - 1` emitted
            // within <= 1 tick period of `max_wall_ms`) AND observation ended before they could emit
            // any tick > `hi - 1`, trim that single incomplete right-edge phase tick.
            if hi > lo {
                let missing_hi: Vec<&String> = active_peers
                    .iter()
                    .filter(|p| !per_peer_by_tick.get(*p).is_some_and(|m| m.contains_key(&hi)))
                    .collect();
                if !missing_hi.is_empty()
                    && missing_hi.iter().all(|p| {
                        let has_recent_prev = per_peer_by_tick
                            .get(*p)
                            .and_then(|m| m.get(&(hi - 1)))
                            .is_some_and(|o| {
                                max_wall_ms.saturating_sub(o.wall_ms) <= phase_slack_ms
                            });
                        let never_emitted_past_prev = self
                            .snapshots_by_peer
                            .get(*p)
                            .is_some_and(|list| list.iter().all(|o| o.snapshot.tick <= hi - 1));
                        has_recent_prev && never_emitted_past_prev
                    })
                {
                    all_ticks.remove(&hi);
                    for map in per_peer_by_tick.values_mut() {
                        map.remove(&hi);
                    }
                    window_tick_span = Some((lo, hi - 1));
                }
            }
        }

        let per_peer_observed_ticks: BTreeMap<String, usize> = active_peers
            .iter()
            .map(|p| (p.clone(), per_peer_by_tick.get(p).map_or(0, BTreeMap::len)))
            .collect();

        // Identify shared ticks where all active_peers have a snapshot
        let shared_ticks: Vec<u64> = all_ticks
            .iter()
            .copied()
            .filter(|t| {
                active_peers
                    .iter()
                    .all(|p| per_peer_by_tick.get(p).is_some_and(|m| m.contains_key(t)))
            })
            .collect();

        let tick_range_compared = match (shared_ticks.first(), shared_ticks.last()) {
            (Some(&lo), Some(&hi)) => Some((lo, hi)),
            _ => None,
        };

        let expected_ticks_in_range = match window_tick_span {
            Some((lo, hi)) => ((hi - lo + 1) as usize).max(min_wall_expected),
            None => expected_ticks_from_wall,
        };

        // Detect missing tick gaps per peer over the FULL union window_tick_span [lo, hi],
        // including leading and trailing boundary gaps.
        let mut missing_tick_gaps = Vec::new();
        if let Some((lo, hi)) = window_tick_span {
            for peer in active_peers {
                let map = &per_peer_by_tick[peer];
                let mut gap_start: Option<u64> = None;
                for t in lo..=hi {
                    if !map.contains_key(&t) {
                        if gap_start.is_none() {
                            gap_start = Some(t);
                        }
                    } else if let Some(gs) = gap_start.take() {
                        missing_tick_gaps.push(MissingTickGap {
                            peer: peer.clone(),
                            from_tick: gs,
                            to_tick: t - 1,
                            missing_count: t - gs,
                        });
                    }
                }
                if let Some(gs) = gap_start {
                    missing_tick_gaps.push(MissingTickGap {
                        peer: peer.clone(),
                        from_tick: gs,
                        to_tick: hi,
                        missing_count: hi - gs + 1,
                    });
                }
            }
        }

        let pos_limit = if is_motion_window {
            tolerances.motion_pos_err_m
        } else {
            tolerances.rest_pos_err_m
        };
        let yaw_limit = if is_motion_window {
            tolerances.motion_yaw_err_rad
        } else {
            tolerances.rest_yaw_err_rad
        };
        let rest_vel_limit = tolerances.rest_vel_err_mps;

        let mut pairwise_comparisons = 0usize;
        let mut exact_diff_ticks = 0usize;
        let mut exact_diff_fields_total = 0usize;
        let mut tolerance_violation_count = 0usize;
        let mut roster_mismatch_ticks = 0usize;
        let mut color_mismatch_ticks = 0usize;
        let mut input_mismatch_events = 0usize;
        let mut move_target_mismatch_events = 0usize;
        let mut pos_samples: Vec<f64> = Vec::new();
        let mut vel_samples: Vec<f64> = Vec::new();
        let mut yaw_samples: Vec<f64> = Vec::new();
        let mut first_exact_diff: Option<FieldDiff> = None;
        let mut first_tolerance_violation: Option<ToleranceViolation> = None;

        for &tick in &shared_ticks {
            let mut tick_had_exact_diff = false;
            let mut tick_had_roster_mismatch = false;
            let mut tick_had_color_mismatch = false;

            for i in 0..active_peers.len() {
                for j in (i + 1)..active_peers.len() {
                    let pa = &active_peers[i];
                    let pb = &active_peers[j];
                    let obs_a = per_peer_by_tick[pa][&tick];
                    let obs_b = per_peer_by_tick[pb][&tick];
                    let diff = compare_snapshots(tick, pa, &obs_a.snapshot, pb, &obs_b.snapshot);
                    pairwise_comparisons += 1;

                    pos_samples.push(diff.max_pos_err_xz_m);
                    vel_samples.push(diff.max_vel_err_xz_mps);
                    yaw_samples.push(diff.max_yaw_err_rad);
                    input_mismatch_events += diff.input_mismatches;
                    move_target_mismatch_events += diff.move_target_mismatches;

                    if diff.roster_mismatch {
                        tick_had_roster_mismatch = true;
                    }
                    if diff.color_mismatch {
                        tick_had_color_mismatch = true;
                    }
                    if !diff.exact_diffs.is_empty() {
                        tick_had_exact_diff = true;
                        exact_diff_fields_total += diff.exact_diffs.len();
                        if first_exact_diff.is_none() {
                            first_exact_diff = diff.exact_diffs.first().cloned();
                        }
                    }

                    // Attribute each tolerance violation to the exact player whose error exceeded the limit.
                    if diff.max_pos_err_xz_m > pos_limit {
                        tolerance_violation_count += 1;
                        if first_tolerance_violation.is_none() {
                            let culprit_pid = diff.worst_pos_player;
                            let pos_diff = culprit_pid
                                .and_then(|pid| diff.field_diff_for(pid, ".position"))
                                .cloned();
                            first_tolerance_violation = Some(ToleranceViolation {
                                tick,
                                window: window_name.to_string(),
                                peer_a: pa.clone(),
                                peer_b: pb.clone(),
                                player_id: culprit_pid,
                                metric: "position_xz_error".to_string(),
                                observed: diff.max_pos_err_xz_m,
                                limit: pos_limit,
                                unit: "m".to_string(),
                                field_diff: pos_diff,
                            });
                        }
                    }
                    if diff.max_yaw_err_rad > yaw_limit {
                        tolerance_violation_count += 1;
                        if first_tolerance_violation.is_none() {
                            let culprit_pid = diff.worst_yaw_player;
                            let yaw_diff = culprit_pid
                                .and_then(|pid| diff.field_diff_for(pid, ".yaw"))
                                .cloned();
                            first_tolerance_violation = Some(ToleranceViolation {
                                tick,
                                window: window_name.to_string(),
                                peer_a: pa.clone(),
                                peer_b: pb.clone(),
                                player_id: culprit_pid,
                                metric: "yaw_error".to_string(),
                                observed: diff.max_yaw_err_rad,
                                limit: yaw_limit,
                                unit: "rad".to_string(),
                                field_diff: yaw_diff,
                            });
                        }
                    }
                    if !is_motion_window && diff.max_vel_err_xz_mps > rest_vel_limit {
                        tolerance_violation_count += 1;
                        if first_tolerance_violation.is_none() {
                            let culprit_pid = diff.worst_vel_player;
                            let vel_diff = culprit_pid
                                .and_then(|pid| diff.field_diff_for(pid, ".velocity"))
                                .cloned();
                            first_tolerance_violation = Some(ToleranceViolation {
                                tick,
                                window: window_name.to_string(),
                                peer_a: pa.clone(),
                                peer_b: pb.clone(),
                                player_id: culprit_pid,
                                metric: "velocity_xz_error".to_string(),
                                observed: diff.max_vel_err_xz_mps,
                                limit: rest_vel_limit,
                                unit: "m/s".to_string(),
                                field_diff: vel_diff,
                            });
                        }
                    }
                }
            }

            if tick_had_exact_diff {
                exact_diff_ticks += 1;
            }
            if tick_had_roster_mismatch {
                roster_mismatch_ticks += 1;
            }
            if tick_had_color_mismatch {
                color_mismatch_ticks += 1;
            }
        }

        let snapshot_coverage = if expected_ticks_in_range > 0 {
            Some((shared_ticks.len() as f64 / expected_ticks_in_range as f64).min(1.0))
        } else {
            None
        };

        WindowAnalysis {
            window_name: window_name.to_string(),
            active_peers: active_peers.to_vec(),
            is_motion_window,
            window_duration_ms,
            tick_rate_hz,
            window_tick_span,
            tick_range_compared,
            shared_ticks_compared: shared_ticks.len(),
            expected_ticks_from_wall,
            expected_ticks_in_range,
            per_peer_observed_ticks,
            snapshot_coverage,
            missing_tick_gaps,
            pairwise_comparisons,
            exact_diff_ticks,
            exact_diff_fields_total,
            tolerance_violation_count,
            roster_mismatch_ticks,
            color_mismatch_ticks,
            input_mismatch_events,
            move_target_mismatch_events,
            pos_err_xz_m: DistributionStats::from_samples(&pos_samples, "m"),
            vel_err_xz_mps: DistributionStats::from_samples(&vel_samples, "m/s"),
            yaw_err_rad: DistributionStats::from_samples(&yaw_samples, "rad"),
            tick_lag_ticks: DistributionStats::from_samples(&tick_lag_samples, "ticks"),
            first_exact_diff,
            first_tolerance_violation,
        }
    }

    pub fn flush(&mut self) {
        if let Some(w) = self.timeline_writer.as_mut() {
            let _ = w.flush();
        }
        for w in self.peer_writers.values_mut() {
            let _ = w.flush();
        }
    }

    pub fn write_json_artifact<T: Serialize>(&self, filename: &str, value: &T) -> Result<(), String> {
        let Some(ref dir) = self.run_dir else {
            return Ok(());
        };
        let path = dir.join(filename);
        let bytes = serde_json::to_vec_pretty(value)
            .map_err(|e| format!("failed to serialize {filename}: {e}"))?;
        fs::write(&path, bytes)
            .map_err(|e| format!("failed to write {}: {e}", path.display()))
    }

    pub fn write_first_divergence_if_any(
        &self,
        scenario: &str,
        windows: &[WindowAnalysis],
    ) -> Result<Option<FirstDivergenceRecord>, String> {
        let mut first_exact: Option<FieldDiff> = None;
        let mut first_viol: Option<ToleranceViolation> = None;
        let mut all_gaps = Vec::new();

        for w in windows {
            all_gaps.extend(w.missing_tick_gaps.clone());
            if let Some(ref d) = w.first_exact_diff {
                if first_exact.as_ref().is_none_or(|cur| d.tick < cur.tick) {
                    first_exact = Some(d.clone());
                }
            }
            if let Some(ref v) = w.first_tolerance_violation {
                if first_viol.as_ref().is_none_or(|cur| v.tick < cur.tick) {
                    first_viol = Some(v.clone());
                }
            }
        }

        if first_exact.is_none() && first_viol.is_none() {
            return Ok(None);
        }

        let history_complete = all_gaps.is_empty();
        let record = FirstDivergenceRecord {
            scenario: scenario.to_string(),
            history_complete,
            observation_note: if history_complete {
                "Continuous tick snapshots observed across all active peers in compared windows."
                    .to_string()
            } else {
                "First OBSERVED divergence; tick history contains gaps (see missing_tick_gaps)."
                    .to_string()
            },
            attribution_note: "Two peer replicas differed at the same tick; no single peer is blamed without external ground truth.".to_string(),
            missing_tick_gaps: all_gaps,
            first_exact_diff: first_exact,
            first_tolerance_violation: first_viol,
        };

        self.write_json_artifact("first-divergence.json", &record)?;
        Ok(Some(record))
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sr2_protocol::{MoveInput, PlayerCubeState};

    fn make_tick_event(tick: u64, wall_ms: u64, players: Vec<PlayerCubeState>) -> PeerEvent {
        PeerEvent::TickSnapshot {
            wall_ms,
            room_id: "test-room".to_string(),
            local_peer_id: None,
            local_player_id: players.first().map(|p| p.id),
            host_player_id: players.first().map(|p| p.id),
            is_host: true,
            net_state: NetConnectionState::Connected,
            signaling_status: SignalingStatus::Connected,
            signaling_error: None,
            peer_count: players.len().saturating_sub(1),
            connected_player_ids: players.iter().skip(1).map(|p| p.id).collect(),
            sync_ok: true,
            sync_status: SyncStatus::Synced,
            sync_diagnostics: SyncDiagnostics::default(),
            synced_from_host: true,
            state_hash: format!("hash-{tick}"),
            snapshot: ArenaSnapshot {
                tick,
                tick_rate_hz: 15,
                room_seed: 42,
                arena_half_extent: 24.0,
                players,
            },
        }
    }

    fn base_players() -> Vec<PlayerCubeState> {
        vec![
            PlayerCubeState {
                id: 1,
                color_index: 0,
                position: [1.0, 0.6, 2.0],
                velocity: [0.0, 0.0, 0.0],
                yaw: 0.0,
                input: MoveInput::default(),
                move_target: None,
            },
            PlayerCubeState {
                id: 2,
                color_index: 1,
                position: [-3.0, 0.6, 4.0],
                velocity: [0.0, 0.0, 0.0],
                yaw: 0.5,
                input: MoveInput::default(),
                move_target: None,
            },
        ]
    }

    #[test]
    fn observer_window_positive_and_negative_control_with_gap_detection() {
        let mut obs = Observer::new(None).unwrap();
        let peers = vec!["A".to_string(), "B".to_string(), "C".to_string()];
        let tol = ToleranceConfig::default();

        for tick in 10..=20u64 {
            let wall_ms = tick * 67;
            let players_a = base_players();
            let mut players_b = base_players();
            let players_c = base_players();

            if tick == 15 {
                // Sub-tolerance exact diff (0.02m < 0.25m)
                players_b[0].position[2] += 0.02;
            }
            if tick == 18 {
                // Exceeds rest tolerance (0.40m > 0.25m)
                players_b[0].position[0] += 0.40;
            }

            obs.record_peer_event("A", wall_ms, &make_tick_event(tick, wall_ms, players_a));
            obs.record_peer_event("B", wall_ms, &make_tick_event(tick, wall_ms, players_b));
            if tick != 12 {
                // Intentional missing tick gap on peer C
                obs.record_peer_event("C", wall_ms, &make_tick_event(tick, wall_ms, players_c));
            }
        }

        let analysis = obs.analyze_window("ctrl", &peers, 670, 1340, false, &tol);
        assert_eq!(analysis.window_tick_span, Some((10, 20)));
        assert_eq!(analysis.tick_range_compared, Some((10, 20)));
        assert_eq!(analysis.shared_ticks_compared, 10); // 11 ticks minus tick 12
        assert_eq!(analysis.expected_ticks_in_range, 11);
        assert_eq!(analysis.missing_tick_gaps.len(), 1);
        assert_eq!(analysis.missing_tick_gaps[0].peer, "C");
        assert_eq!(analysis.missing_tick_gaps[0].from_tick, 12);
        assert_eq!(analysis.missing_tick_gaps[0].to_tick, 12);

        let exact = analysis.first_exact_diff.as_ref().expect("expected exact diff");
        assert_eq!(exact.tick, 15);
        assert_eq!(exact.player_id, Some(1));
        assert!(exact.field_path.ends_with(".position"));

        let viol = analysis
            .first_tolerance_violation
            .as_ref()
            .expect("expected tolerance violation");
        assert_eq!(viol.tick, 18);
        assert_eq!(viol.player_id, Some(1));
        assert_eq!(viol.metric, "position_xz_error");
        assert!(viol.observed > 0.39 && viol.observed < 0.41);
    }

    #[test]
    fn observer_detects_boundary_gaps_stall_and_attributes_exact_violating_player() {
        use crate::assertions::{evaluate_realtime_replication, evaluate_room_structure};

        let mut obs = Observer::new(None).unwrap();
        let peers = vec!["A".to_string(), "B".to_string()];
        let tol = ToleranceConfig::default();

        // A observes ticks 10..=29 (20 ticks), B misses leading ticks 10..=11 AND trailing 28..=29!
        // On tick 16, player 1 has a tiny 0.02m diff, while player 2 has a 0.42m diff (> 0.25m).
        for tick in 10..=29u64 {
            let wall_ms = (tick - 10) * 67;
            let players_a = base_players();
            let mut players_b = base_players();
            if tick == 16 {
                players_b[0].position[0] += 0.02; // player 1: below limit
                players_b[1].position[2] += 0.42; // player 2: exceeds 0.25m limit!
            }
            obs.record_peer_event("A", wall_ms, &make_tick_event(tick, wall_ms, players_a));
            if (12..=27).contains(&tick) {
                obs.record_peer_event("B", wall_ms, &make_tick_event(tick, wall_ms, players_b));
            }
        }

        let w = obs.analyze_window("boundary-test", &peers, 0, 1340, false, &tol);
        assert_eq!(w.window_tick_span, Some((10, 29)));
        assert_eq!(w.tick_range_compared, Some((12, 27)));
        assert_eq!(w.shared_ticks_compared, 16);
        assert_eq!(w.expected_ticks_in_range, 20);
        let cov = w.snapshot_coverage.expect("coverage");
        assert!((cov - 0.80).abs() < 1e-6, "expected 16/20 = 0.80, got {cov}");
        assert_eq!(w.missing_tick_gaps.len(), 2);
        assert_eq!((w.missing_tick_gaps[0].from_tick, w.missing_tick_gaps[0].to_tick), (10, 11));
        assert_eq!((w.missing_tick_gaps[1].from_tick, w.missing_tick_gaps[1].to_tick), (28, 29));

        // Must attribute the violation to player 2 (0.42m), NOT player 1 (0.02m)!
        let viol = w.first_tolerance_violation.as_ref().expect("violation");
        assert_eq!(viol.tick, 16);
        assert_eq!(viol.player_id, Some(2));
        let fd = viol.field_diff.as_ref().expect("field_diff");
        assert_eq!(fd.player_id, Some(2));
        assert!(fd.magnitude.unwrap() > 0.41 && fd.magnitude.unwrap() < 0.43);

        // Room structure passed (no roster/color mismatch), but replication MUST fail independently!
        let struct_v = evaluate_room_structure(&[w.clone()]);
        let repl_v = evaluate_realtime_replication(&[w], &tol);
        assert!(struct_v.passed);
        assert!(!repl_v.passed);
        assert!(repl_v.failures.len() >= 2); // both coverage < 0.95 AND position tolerance violation

        // Total stall over 4000ms window must report 0% coverage (not None).
        let empty_obs = Observer::new(None).unwrap();
        let stall_w = empty_obs.analyze_window("stall", &peers, 0, 4000, false, &tol);
        assert_eq!(stall_w.shared_ticks_compared, 0);
        assert_eq!(stall_w.expected_ticks_from_wall, 60);
        assert_eq!(stall_w.snapshot_coverage, Some(0.0));
        assert!(!evaluate_room_structure(&[stall_w.clone()]).passed);
        assert!(!evaluate_realtime_replication(&[stall_w], &tol).passed);
    }

    #[test]
    fn observer_aligns_one_tick_phase_offset_without_hiding_real_boundary_gaps() {
        let mut obs = Observer::new(None).unwrap();
        let peers = vec!["A".to_string(), "B".to_string()];
        let tol = ToleranceConfig::default();

        // Two healthy peers ticking at 15 Hz (~67ms) with a 25ms phase offset between processes.
        // Window is [1000ms, 2000ms]: A emits tick 15 at 985ms (15ms before start) and ticks 16..=30
        // inside [1000, 2000]; B emits ticks 15..=29 inside [1000, 2000] and tick 30 at 2015ms.
        for tick in 14..=31u64 {
            let wall_a = 918 + (tick - 14) * 67;
            let wall_b = 943 + (tick - 14) * 67;
            obs.record_peer_event("A", wall_a, &make_tick_event(tick, wall_a, base_players()));
            obs.record_peer_event("B", wall_b, &make_tick_event(tick, wall_b, base_players()));
        }

        let w = obs.analyze_window("phase_aligned", &peers, 1000, 2000, false, &tol);
        assert_eq!(w.window_tick_span, Some((15, 30)));
        assert_eq!(w.shared_ticks_compared, 16);
        assert_eq!(w.expected_ticks_in_range, 16);
        assert_eq!(w.snapshot_coverage, Some(1.0));
        assert!(w.missing_tick_gaps.is_empty());

        // Negative control: peer B genuinely DROPPED tick 30 (skipped to tick 31) -> MUST be caught!
        let mut obs_drop = Observer::new(None).unwrap();
        for tick in 14..=31u64 {
            let wall_a = 918 + (tick - 14) * 67;
            let wall_b = 943 + (tick - 14) * 67;
            obs_drop.record_peer_event("A", wall_a, &make_tick_event(tick, wall_a, base_players()));
            if tick != 30 {
                obs_drop.record_peer_event(
                    "B",
                    wall_b,
                    &make_tick_event(tick, wall_b, base_players()),
                );
            }
        }
        let w_drop = obs_drop.analyze_window("dropped_edge", &peers, 1000, 2000, false, &tol);
        assert_eq!(w_drop.missing_tick_gaps.len(), 1);
        assert_eq!(w_drop.missing_tick_gaps[0].peer, "B");
        assert_eq!(w_drop.missing_tick_gaps[0].from_tick, 30);
        assert!(w_drop.snapshot_coverage.unwrap() < 0.95);
    }

    #[test]
    fn hash_check_coverage_uses_host_broadcast_schedule_and_membership_periods() {
        let mut obs = Observer::new(None).unwrap();
        let players = base_players();

        // Host A (player 1) and follower B (player 2) run ticks 1..=90.
        // Host A broadcasts StateHashCheck at ticks 30, 60, 90 (3 broadcasts).
        // Follower B matches 2 of them and misses 1 -> expected=3, matched=2, coverage=2/3.
        for tick in [30u64, 60, 90] {
            let wall_ms = tick * 67;
            let mut host_ev = make_tick_event(tick, wall_ms, players.clone());
            if let PeerEvent::TickSnapshot {
                ref mut local_player_id,
                ref mut host_player_id,
                ref mut is_host,
                ..
            } = host_ev
            {
                *local_player_id = Some(1);
                *host_player_id = Some(1);
                *is_host = true;
            }
            let mut follower_ev = make_tick_event(tick, wall_ms, players.clone());
            if let PeerEvent::TickSnapshot {
                ref mut local_player_id,
                ref mut host_player_id,
                ref mut is_host,
                ..
            } = follower_ev
            {
                *local_player_id = Some(2);
                *host_player_id = Some(1);
                *is_host = false;
            }
            obs.record_peer_event("A", wall_ms, &host_ev);
            obs.record_peer_event("B", wall_ms, &follower_ev);
            obs.record_peer_event(
                "A",
                wall_ms,
                &PeerEvent::StateHashCheckSent {
                    wall_ms,
                    tick,
                    check_tick: tick,
                    state_hash: format!("h-{tick}"),
                },
            );
            if tick != 60 {
                obs.record_peer_event(
                    "B",
                    wall_ms + 5,
                    &PeerEvent::StateHashCheckReceived {
                        wall_ms: wall_ms + 5,
                        tick,
                        from_player: 1,
                        remote_tick: tick,
                        local_tick: tick,
                        remote_hash: format!("h-{tick}"),
                        local_hash_if_matched: Some(format!("h-{tick}")),
                        resolution: PeerHashResolution::MatchedEqual,
                        status_after: SyncStatus::Synced,
                    },
                );
            }
        }

        let reports = obs.hash_reports();
        // Host has 0 expected incoming checks -> coverage is None (not 0.0 or >1.0)
        assert_eq!(reports["A"].sent, 3);
        assert_eq!(reports["A"].expected_checks, 0);
        assert_eq!(reports["A"].coverage, None);
        // Follower has exact expected=3 from host schedule, matched=2 -> coverage=2/3
        assert_eq!(reports["B"].expected_checks, 3);
        assert_eq!(reports["B"].matched_tick, 2);
        assert_eq!(reports["B"].match_rate, Some(1.0));
        let cov = reports["B"].coverage.expect("coverage");
        assert!((cov - (2.0 / 3.0)).abs() < 1e-6, "got {cov}");
    }
}
