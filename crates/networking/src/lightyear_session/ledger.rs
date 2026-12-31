//! Contiguous per-tick input ledger and Lightyear `ch0` gap-recovery protocol.
//!
//! Guarantees that:
//! - Missing remote ticks are NEVER substituted with hold-last or empty inputs.
//! - Confirmation (`contiguous_confirmed_tick`) advances strictly contiguously `1, 2, 3, ...`
//!   and NEVER jumps over a gap even if newer ticks arrive out of order.
//! - Late older packets arriving after newer packets fill gaps instead of being discarded.
//! - Burst losses longer than `packet_redundancy` trigger targeted NACK/repair recovery over
//!   Lightyear's `ch0` link channel using immutable recorded local inputs.
//! - Retained input history uses a bounded sliding window compacted strictly behind the
//!   globally confirmed & locally executed horizon: unconfirmed ticks and active gaps are
//!   NEVER silently evicted, stale duplicates behind the window are ignored without
//!   re-application, and NACKs for already-compacted ticks produce an explicit
//!   `InputRepairUnavailable` error signal.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sr2_protocol::{ArenaSnapshot, OneShotOrderKind, PlayerId, TickInput, TickInputSlot, TickOrder};

/// Sliding redundancy window carried in each `InputBatch` (matching Lightyear's `InputChannel` default).
pub const LOCKSTEP_INPUT_REDUNDANCY: usize = 10;

/// Default sliding history window (in confirmed & executed ticks) retained per player in
/// [`ContiguousInputLedger`] for answering late NACKs while bounding live session memory.
pub const DEFAULT_LEDGER_HISTORY_WINDOW: usize = 512;

/// Default bounded ring capacity for live [`LockstepTickRecord`] entries inside
/// `LightyearAvianSession` (harnesses/Web drain every tick continuously so 0 ticks are lost).
pub const DEFAULT_TICK_RECORD_RING_CAP: usize = 256;

/// Default bounded ring capacity for live [`LockstepPauseRecord`] entries inside
/// `LightyearAvianSession`.
pub const DEFAULT_PAUSE_RECORD_CAP: usize = 128;

/// Default bounded ring capacity for live [`RollbackCorrectionRecord`] entries.
pub const DEFAULT_ROLLBACK_CORRECTION_CAP: usize = 256;

/// Default bounded ring capacity for live [`GameEffectRecord`] confirmed effects.
pub const DEFAULT_CONFIRMED_EFFECT_CAP: usize = 512;

/// Maximum number of missing ticks requested in a single `InputNack` message.
pub const MAX_NACK_TICKS_PER_MESSAGE: usize = 32;

/// Lightyear `ch0` wire message for deterministic per-tick Lockstep input exchange & gap recovery.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Sr2LockstepWireMsg {
    /// Redundant window of up to `LOCKSTEP_INPUT_REDUNDANCY` consecutive gameplay ticks.
    InputBatch {
        from_player: PlayerId,
        entries: Vec<(u64, TickInput)>,
    },
    /// Targeted request for specific missing ticks detected as a gap or stalled frontier.
    InputNack {
        from_player: PlayerId,
        missing_ticks: Vec<u64>,
    },
    /// Immutable retransmission of previously recorded local inputs for requested ticks.
    InputRepair {
        from_player: PlayerId,
        entries: Vec<(u64, TickInput)>,
    },
    /// Explicit error signal when a peer NACKed tick(s) already compacted out of the sender's
    /// bounded sliding history window (recovery is no longer possible without a resync/restart).
    InputRepairUnavailable {
        from_player: PlayerId,
        unavailable_ticks: Vec<u64>,
        earliest_available_tick: u64,
    },
}

impl Sr2LockstepWireMsg {
    pub fn sender_player_id(&self) -> PlayerId {
        match self {
            Self::InputBatch { from_player, .. }
            | Self::InputNack { from_player, .. }
            | Self::InputRepair { from_player, .. }
            | Self::InputRepairUnavailable { from_player, .. } => *from_player,
        }
    }

    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::InputBatch { .. } => "input_batch",
            Self::InputNack { .. } => "input_nack",
            Self::InputRepair { .. } => "input_repair",
            Self::InputRepairUnavailable { .. } => "input_repair_unavailable",
        }
    }

    pub fn contained_ticks(&self) -> Vec<u64> {
        match self {
            Self::InputBatch { entries, .. } | Self::InputRepair { entries, .. } => {
                entries.iter().map(|(t, _)| *t).collect()
            }
            Self::InputNack { missing_ticks, .. } => missing_ticks.clone(),
            Self::InputRepairUnavailable {
                unavailable_ticks, ..
            } => unavailable_ticks.clone(),
        }
    }
}

/// Outcome of answering a peer's `InputNack` against the bounded local input window.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RepairResponse {
    pub repair: Option<Sr2LockstepWireMsg>,
    pub unavailable: Option<Sr2LockstepWireMsg>,
}

/// Diagnostic counters for [`ContiguousInputLedger`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerStats {
    pub batches_sent: u64,
    pub batches_received: u64,
    pub nacks_sent: u64,
    pub nacks_received: u64,
    pub repairs_sent: u64,
    pub repairs_received: u64,
    pub duplicate_inputs_ignored: u64,
    #[serde(default)]
    pub stale_inputs_ignored: u64,
    pub out_of_order_inputs_accepted: u64,
    pub holes_detected: u64,
    pub holes_repaired: u64,
    pub conflicting_inputs_rejected: u64,
    #[serde(default)]
    pub future_window_overflow_dropped: u64,
    #[serde(default)]
    pub local_ticks_compacted: u64,
    #[serde(default)]
    pub remote_ticks_compacted: u64,
    #[serde(default)]
    pub unrecoverable_nacks_received: u64,
    #[serde(default)]
    pub unrecoverable_repairs_reported: u64,
}

/// Recorded pause interval when strict Lockstep waits for missing remote tick input.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockstepPauseRecord {
    pub pause_index: u64,
    pub paused_at_tick: u64,
    pub waiting_for_tick: u64,
    pub missing_peers: Vec<PlayerId>,
    pub reason: String,
    pub start_wall_ms: u64,
    pub end_wall_ms: Option<u64>,
    pub duration_ms: u64,
    pub polls_during_pause: u64,
    pub advance_calls_during_pause: u64,
}

/// Compact summary of an order applied during a simulation tick.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppliedOrderSummary {
    pub tick: u64,
    pub player: PlayerId,
    pub order_id: u64,
    pub kind: OneShotOrderKind,
}

/// Task 1.6.5 deterministic simulation event kind (isolated from decorative local presentation).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GameEffectKind {
    OrderApplied {
        order_id: u64,
        order_kind: OneShotOrderKind,
    },
    UnitContact {
        peer_a: PlayerId,
        peer_b: PlayerId,
    },
}

/// Task 1.6.5 uniquely identified gameplay effect `(epoch, tick, source, seq)`.
///
/// Speculative effects are staged per tick and cancelled if rolled back; irreversible
/// confirmed effects are published strictly after `tick <= confirmed` with exact-once semantics.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GameEffectRecord {
    pub epoch: u64,
    pub tick: u64,
    pub source: PlayerId,
    pub seq: u32,
    pub effect: GameEffectKind,
}

/// Diagnostic trace emitted for each stock Lightyear rollback restore & replay cycle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RollbackCorrectionRecord {
    pub rollback_index: u64,
    pub wall_ms: u64,
    pub restore_tick: u64,
    pub replay_from_tick: u64,
    pub replay_to_tick: u64,
    pub replayed_ticks: u64,
    pub duration_us: u64,
    pub pre_rollback_state_hash: String,
    pub post_rollback_state_hash: String,
    pub pre_rollback_extended_hash: String,
    pub post_rollback_extended_hash: String,
    pub pre_rollback_contact_ticks: u64,
    pub post_rollback_contact_ticks: u64,
    pub cancelled_speculative_events: Vec<GameEffectRecord>,
}

/// Complete post-step observation recorded for every executed Lockstep or Rollback tick.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LockstepTickRecord {
    #[serde(default)]
    pub epoch: u64,
    pub gameplay_tick: u64,
    pub network_tick: u32,
    pub substep_count: u32,
    #[serde(default)]
    pub sim_unit_steps: u64,
    #[serde(default)]
    pub sim_physics_steps: u64,
    pub confirmed_tick: Option<u64>,
    pub wall_ms: u64,
    pub state_hash: String,
    #[serde(default)]
    pub extended_state_hash: String,
    #[serde(default)]
    pub is_replay: bool,
    #[serde(default)]
    pub is_provisional: bool,
    pub unit_contact_ticks: u64,
    pub applied_orders: Vec<AppliedOrderSummary>,
    pub inputs_by_player: BTreeMap<PlayerId, TickInput>,
    pub snapshot: ArenaSnapshot,
}

/// Tracks exact per-player per-tick inputs with a strictly contiguous confirmation frontier
/// and a bounded sliding history window compacted only behind confirmed & executed ticks.
#[derive(Clone, Debug)]
pub struct ContiguousInputLedger {
    local_id: PlayerId,
    roster: Vec<PlayerId>,
    redundancy: usize,
    history_window: usize,
    base_tick: u64,
    latest_local_tick: u64,
    local_retained_from_tick: u64,
    local_inputs: BTreeMap<u64, TickInput>,
    remote_retained_from_tick: BTreeMap<PlayerId, u64>,
    remote_inputs: BTreeMap<PlayerId, BTreeMap<u64, TickInput>>,
    highest_seen_remote: BTreeMap<PlayerId, u64>,
    contiguous_frontier: BTreeMap<PlayerId, u64>,
    stats: LedgerStats,
}

impl ContiguousInputLedger {
    pub fn new(local_id: PlayerId, roster: Vec<PlayerId>, redundancy: usize) -> Self {
        Self::with_history_window(local_id, roster, redundancy, DEFAULT_LEDGER_HISTORY_WINDOW)
    }

    pub fn with_history_window(
        local_id: PlayerId,
        roster: Vec<PlayerId>,
        redundancy: usize,
        history_window: usize,
    ) -> Self {
        Self::with_base_tick(local_id, roster, redundancy, history_window, 0)
    }

    /// Initializes a ledger starting from an already-confirmed `base_tick` (used when
    /// activating a new dynamic epoch `E+1` at `activation_tick` so ticks continue contiguously
    /// `base_tick + 1, base_tick + 2, ...` without resetting to 0).
    pub fn with_base_tick(
        local_id: PlayerId,
        mut roster: Vec<PlayerId>,
        redundancy: usize,
        history_window: usize,
        base_tick: u64,
    ) -> Self {
        roster.sort_unstable();
        roster.dedup();
        let redundancy = redundancy.max(1);
        let history_window = history_window.max(redundancy);
        let first_tick = base_tick.saturating_add(1);
        let mut remote_inputs = BTreeMap::new();
        let mut remote_retained_from_tick = BTreeMap::new();
        let mut highest_seen_remote = BTreeMap::new();
        let mut contiguous_frontier = BTreeMap::new();
        for &id in &roster {
            contiguous_frontier.insert(id, base_tick);
            if id != local_id {
                remote_inputs.insert(id, BTreeMap::new());
                remote_retained_from_tick.insert(id, first_tick);
                highest_seen_remote.insert(id, base_tick);
            }
        }
        Self {
            local_id,
            roster,
            redundancy,
            history_window,
            base_tick,
            latest_local_tick: base_tick,
            local_retained_from_tick: first_tick,
            local_inputs: BTreeMap::new(),
            remote_retained_from_tick,
            remote_inputs,
            highest_seen_remote,
            contiguous_frontier,
            stats: LedgerStats::default(),
        }
    }

    pub fn base_tick(&self) -> u64 {
        self.base_tick
    }

    /// Returns any locally recorded one-shot orders scheduled strictly after `confirmed_tick`
    /// so an epoch transition caused by a crash/migration never loses unconfirmed local orders.
    pub fn unconfirmed_local_orders_after(&self, confirmed_tick: u64) -> Vec<TickOrder> {
        let mut out = Vec::new();
        for (&t, inp) in self.local_inputs.range((confirmed_tick.saturating_add(1))..) {
            let _ = t;
            out.extend(inp.orders.iter().cloned());
        }
        out
    }

    pub fn local_id(&self) -> PlayerId {
        self.local_id
    }

    pub fn roster(&self) -> &[PlayerId] {
        &self.roster
    }

    pub fn stats(&self) -> LedgerStats {
        self.stats
    }

    pub fn history_window(&self) -> usize {
        self.history_window
    }

    pub fn max_future_span(&self) -> usize {
        self.history_window.max(self.redundancy.saturating_mul(4))
    }

    pub fn latest_local_tick(&self) -> u64 {
        self.latest_local_tick
    }

    pub fn local_retained_from_tick(&self) -> u64 {
        self.local_retained_from_tick
    }

    pub fn local_len(&self) -> usize {
        self.local_inputs.len()
    }

    pub fn remote_len(&self, player: PlayerId) -> usize {
        self.remote_inputs.get(&player).map_or(0, BTreeMap::len)
    }

    /// Records the immutable local [`TickInput`] for `tick` exactly once.
    /// Returns `true` if newly recorded, `false` if already recorded or already compacted.
    pub fn record_local_input(&mut self, tick: u64, input: TickInput) -> bool {
        if tick == 0
            || tick < self.local_retained_from_tick
            || self.local_inputs.contains_key(&tick)
        {
            return false;
        }
        let (canonical, _overflow) = input.into_bounded();
        self.local_inputs.insert(tick, canonical);
        self.latest_local_tick = self.latest_local_tick.max(tick);
        self.recompute_frontier(self.local_id);
        true
    }

    pub fn retained_tick_count(&self) -> usize {
        self.local_inputs.len()
            + self
                .remote_inputs
                .values()
                .map(BTreeMap::len)
                .sum::<usize>()
    }

    /// Compacts retained local and remote input maps strictly behind
    /// `safe_confirmed = global_contiguous_confirmed_tick().min(executed_tick)`, retaining
    /// the last `history_window` confirmed ticks for late NACK recovery.
    ///
    /// Unconfirmed ticks, ticks ahead of `executed_tick`, and active holes are NEVER evicted.
    pub fn compact_through(&mut self, executed_tick: u64) {
        let Some(global_confirmed) = self.global_contiguous_confirmed_tick() else {
            return;
        };
        let safe_confirmed = global_confirmed.min(executed_tick);
        let window = self.history_window as u64;
        if safe_confirmed <= window {
            return;
        }
        let prune_before = safe_confirmed - window + 1;

        if prune_before > self.local_retained_from_tick {
            let retained = self.local_inputs.split_off(&prune_before);
            let evicted = self.local_inputs.len() as u64;
            self.local_inputs = retained;
            self.local_retained_from_tick = prune_before;
            self.stats.local_ticks_compacted += evicted;
        }

        for (&peer, peer_map) in &mut self.remote_inputs {
            let entry = self.remote_retained_from_tick.entry(peer).or_insert(1);
            if prune_before > *entry {
                let retained = peer_map.split_off(&prune_before);
                let evicted = peer_map.len() as u64;
                *peer_map = retained;
                *entry = prune_before;
                self.stats.remote_ticks_compacted += evicted;
            }
        }
    }

    /// Builds a redundant `InputBatch` covering up to `self.redundancy` latest local ticks.
    pub fn build_local_batch(&mut self) -> Option<Sr2LockstepWireMsg> {
        let end_tick = self.latest_local_tick();
        if end_tick <= self.base_tick {
            return None;
        }
        let start_tick = end_tick
            .saturating_sub(self.redundancy as u64 - 1)
            .max(self.local_retained_from_tick)
            .max(self.base_tick.saturating_add(1));
        let mut entries = Vec::with_capacity(self.redundancy);
        for t in start_tick..=end_tick {
            if let Some(inp) = self.local_inputs.get(&t) {
                entries.push((t, inp.clone()));
            }
        }
        if entries.is_empty() {
            return None;
        }
        self.stats.batches_sent += 1;
        Some(Sr2LockstepWireMsg::InputBatch {
            from_player: self.local_id,
            entries,
        })
    }

    /// Answers a peer's `InputNack`: returns available local ticks in `repair`, and if any
    /// requested tick has already been compacted out of the local sliding window, returns an
    /// explicit `InputRepairUnavailable` error signal instead of silently ignoring the NACK.
    pub fn build_repair(&mut self, requested_ticks: &[u64]) -> RepairResponse {
        self.stats.nacks_received += 1;
        let mut entries = Vec::new();
        let mut unavailable = Vec::new();
        for &t in requested_ticks.iter().take(MAX_NACK_TICKS_PER_MESSAGE) {
            if let Some(inp) = self.local_inputs.get(&t) {
                entries.push((t, inp.clone()));
            } else if t > 0 && t < self.local_retained_from_tick && t <= self.latest_local_tick {
                unavailable.push(t);
            }
        }

        let repair = if entries.is_empty() {
            None
        } else {
            self.stats.repairs_sent += 1;
            Some(Sr2LockstepWireMsg::InputRepair {
                from_player: self.local_id,
                entries,
            })
        };

        let unavailable_msg = if unavailable.is_empty() {
            None
        } else {
            self.stats.unrecoverable_nacks_received += 1;
            Some(Sr2LockstepWireMsg::InputRepairUnavailable {
                from_player: self.local_id,
                unavailable_ticks: unavailable,
                earliest_available_tick: self.local_retained_from_tick,
            })
        };

        RepairResponse {
            repair,
            unavailable: unavailable_msg,
        }
    }

    /// Records receipt of an explicit `InputRepairUnavailable` from `from_player` and returns
    /// any reported ticks that are STILL missing ahead of our contiguous frontier (meaning
    /// Lockstep recovery for this peer is genuinely unrecoverable).
    pub fn record_unrecoverable_repair(
        &mut self,
        from_player: PlayerId,
        unavailable_ticks: &[u64],
    ) -> Vec<u64> {
        self.stats.unrecoverable_repairs_reported += 1;
        let frontier = self
            .contiguous_frontier
            .get(&from_player)
            .copied()
            .unwrap_or(0);
        let peer_map = self.remote_inputs.get(&from_player);
        unavailable_ticks
            .iter()
            .copied()
            .filter(|&t| t > frontier && peer_map.is_none_or(|m| !m.contains_key(&t)))
            .collect()
    }

    /// Ingests an inbound `InputBatch` or `InputRepair` from a remote peer and returns
    /// every newly accepted `(tick, canonical_input)` pair (excluding duplicates/stale/conflicts).
    ///
    /// Never fills gaps with hold-last, never drops late older ticks that fill an active hole,
    /// ignores stale duplicates behind the compacted sliding window without re-applying them,
    /// drops runaway future ticks beyond `max_future_span`, and rejects conflicting inputs for
    /// an already-received tick.
    pub fn ingest_remote_entries(
        &mut self,
        from_player: PlayerId,
        is_repair: bool,
        entries: Vec<(u64, TickInput)>,
    ) -> Vec<(u64, TickInput)> {
        if is_repair {
            self.stats.repairs_received += 1;
        } else {
            self.stats.batches_received += 1;
        }
        let mut accepted = Vec::new();
        let max_future_span = self.max_future_span() as u64;
        let retained_from = self
            .remote_retained_from_tick
            .get(&from_player)
            .copied()
            .unwrap_or(1);
        let prev_frontier = self
            .contiguous_frontier
            .get(&from_player)
            .copied()
            .unwrap_or(0);
        let prev_highest = self
            .highest_seen_remote
            .get(&from_player)
            .copied()
            .unwrap_or(0);
        let had_hole_before = prev_highest > prev_frontier;
        let max_allowed_tick = prev_frontier.saturating_add(max_future_span);

        let Some(peer_map) = self.remote_inputs.get_mut(&from_player) else {
            return accepted;
        };

        let mut new_highest = prev_highest;
        for (tick, raw_input) in entries {
            if tick == 0 {
                continue;
            }
            if tick < retained_from {
                // Already confirmed, executed, and compacted behind the sliding window:
                // ignore safely so old duplicates never re-enter the map or re-apply.
                self.stats.duplicate_inputs_ignored += 1;
                self.stats.stale_inputs_ignored += 1;
                continue;
            }
            if tick > max_allowed_tick {
                self.stats.future_window_overflow_dropped += 1;
                continue;
            }
            let (canonical, _overflow) = raw_input.into_bounded();
            if let Some(existing) = peer_map.get(&tick) {
                if existing == &canonical {
                    self.stats.duplicate_inputs_ignored += 1;
                } else {
                    self.stats.conflicting_inputs_rejected += 1;
                }
                continue;
            }
            if tick < new_highest {
                self.stats.out_of_order_inputs_accepted += 1;
            } else {
                new_highest = tick;
            }
            accepted.push((tick, canonical.clone()));
            peer_map.insert(tick, canonical);
        }

        self.highest_seen_remote.insert(from_player, new_highest);
        self.recompute_frontier(from_player);

        let new_frontier = self
            .contiguous_frontier
            .get(&from_player)
            .copied()
            .unwrap_or(0);
        let has_hole_now = new_highest > new_frontier;

        if !had_hole_before && has_hole_now {
            self.stats.holes_detected += 1;
        } else if had_hole_before && !has_hole_now && new_frontier > prev_frontier {
            self.stats.holes_repaired += 1;
        }

        accepted
    }

    fn recompute_frontier(&mut self, player: PlayerId) {
        let mut f = self.contiguous_frontier.get(&player).copied().unwrap_or(0);
        if player == self.local_id {
            while self.local_inputs.contains_key(&(f + 1)) {
                f += 1;
            }
        } else if let Some(peer_map) = self.remote_inputs.get(&player) {
            while peer_map.contains_key(&(f + 1)) {
                f += 1;
            }
        }
        self.contiguous_frontier.insert(player, f);
    }

    /// Returns the explicit [`TickInputSlot`] for `(player, tick)` (`Missing` vs `Received`).
    pub fn slot(&self, player: PlayerId, tick: u64) -> TickInputSlot {
        if tick == 0 {
            return TickInputSlot::Missing;
        }
        let found = if player == self.local_id {
            self.local_inputs.get(&tick)
        } else {
            self.remote_inputs.get(&player).and_then(|m| m.get(&tick))
        };
        match found {
            Some(inp) => TickInputSlot::Received(inp.clone()),
            None => TickInputSlot::Missing,
        }
    }

    /// Returns `true` iff EVERY player in `roster` (local + all remotes) has an actual
    /// received [`TickInput`] for `tick`.
    pub fn has_all_inputs_for(&self, tick: u64) -> bool {
        if tick == 0 || self.roster.is_empty() {
            return false;
        }
        self.roster
            .iter()
            .all(|&p| self.slot(p, tick).is_received())
    }

    /// Sorted list of players whose input for `tick` is still [`TickInputSlot::Missing`].
    pub fn missing_peers_for(&self, tick: u64) -> Vec<PlayerId> {
        self.roster
            .iter()
            .copied()
            .filter(|&p| self.slot(p, tick).is_missing())
            .collect()
    }

    /// Collects all players' exact received inputs for `tick`, or `None` if ANY player is missing.
    pub fn collect_tick_inputs(&self, tick: u64) -> Option<BTreeMap<PlayerId, TickInput>> {
        if !self.has_all_inputs_for(tick) {
            return None;
        }
        let mut out = BTreeMap::new();
        for &p in &self.roster {
            let TickInputSlot::Received(inp) = self.slot(p, tick) else {
                return None;
            };
            out.insert(p, inp);
        }
        Some(out)
    }

    /// Strictly contiguous confirmed frontier across ALL players in `roster` (`None` if `0`).
    ///
    /// Never advances past a hole for any player.
    pub fn global_contiguous_confirmed_tick(&self) -> Option<u64> {
        let min_frontier = self.contiguous_frontier.values().copied().min().unwrap_or(0);
        (min_frontier > 0).then_some(min_frontier)
    }

    /// Returns missing ticks that should be requested via `InputNack` from each remote peer:
    /// - Any gap ticks in `(frontier + 1)..=highest_seen`, plus
    /// - `waiting_for_tick` if `waiting_for_tick` is currently missing.
    pub fn pending_nacks(
        &mut self,
        waiting_for_tick: Option<u64>,
    ) -> Vec<(PlayerId, Sr2LockstepWireMsg)> {
        let mut out = Vec::new();
        for &peer in &self.roster {
            if peer == self.local_id {
                continue;
            }
            let frontier = self.contiguous_frontier.get(&peer).copied().unwrap_or(0);
            let highest = self.highest_seen_remote.get(&peer).copied().unwrap_or(0);
            let upper = highest.max(waiting_for_tick.unwrap_or(0));
            if upper <= frontier {
                continue;
            }
            let Some(peer_map) = self.remote_inputs.get(&peer) else {
                continue;
            };
            let mut missing = Vec::new();
            for t in (frontier + 1)..=upper {
                if !peer_map.contains_key(&t) {
                    missing.push(t);
                    if missing.len() >= MAX_NACK_TICKS_PER_MESSAGE {
                        break;
                    }
                }
            }
            if !missing.is_empty() {
                self.stats.nacks_sent += 1;
                out.push((
                    peer,
                    Sr2LockstepWireMsg::InputNack {
                        from_player: self.local_id,
                        missing_ticks: missing,
                    },
                ));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use sr2_protocol::{MoveInput, TickOrder};

    use super::*;

    #[test]
    fn ledger_never_confirms_past_hole_and_accepts_late_out_of_order_repair() {
        let mut ledger = ContiguousInputLedger::new(1001, vec![1001, 1002], 10);
        for t in 1..=30 {
            assert!(ledger.record_local_input(t, TickInput::empty()));
        }

        // Receive remote ticks 1..=10 cleanly.
        let batch1: Vec<(u64, TickInput)> = (1..=10).map(|t| (t, TickInput::empty())).collect();
        ledger.ingest_remote_entries(1002, false, batch1);
        assert_eq!(ledger.global_contiguous_confirmed_tick(), Some(10));

        // Burst loss drops ticks 11..=25 (15 ticks > redundancy 10!), containing a one-shot order at tick 18.
        // Packet carrying newer ticks 21..=30 arrives FIRST (hole at 11..=20!).
        let batch_newer: Vec<(u64, TickInput)> = (21..=30).map(|t| (t, TickInput::empty())).collect();
        ledger.ingest_remote_entries(1002, false, batch_newer);

        // Frontier MUST stay frozen at 10 (never jump to 30 over the hole!).
        assert_eq!(ledger.global_contiguous_confirmed_tick(), Some(10));
        assert!(ledger.slot(1002, 11).is_missing());
        assert!(ledger.slot(1002, 18).is_missing());
        assert!(!ledger.has_all_inputs_for(11));
        assert_eq!(ledger.stats().holes_detected, 1);

        // Pending NACK must request exact missing ticks 11..=20.
        let nacks = ledger.pending_nacks(Some(11));
        assert_eq!(nacks.len(), 1);
        let (peer, Sr2LockstepWireMsg::InputNack { missing_ticks, .. }) = &nacks[0] else {
            panic!("expected InputNack");
        };
        assert_eq!(*peer, 1002);
        assert_eq!(*missing_ticks, (11..=20).collect::<Vec<_>>());

        // Deliver late older packet / repair containing 11..=20 with a one-shot MoveOrder at tick 18,
        // plus duplicate tick 21.
        let mut repair_entries: Vec<(u64, TickInput)> = (11..=21)
            .map(|t| {
                let mut inp = TickInput::empty();
                if t == 18 {
                    inp.orders.push(TickOrder::move_primary(201, [-3.0, 0.0]));
                }
                (t, inp)
            })
            .collect();
        // Also send a duplicate of tick 18 inside a second repair.
        ledger.ingest_remote_entries(1002, true, repair_entries.clone());
        ledger.ingest_remote_entries(1002, true, repair_entries.split_off(7));

        // Now the hole is closed and frontier jumps contiguously to 30!
        assert_eq!(ledger.global_contiguous_confirmed_tick(), Some(30));
        assert_eq!(ledger.stats().holes_repaired, 1);
        assert!(ledger.stats().out_of_order_inputs_accepted >= 10);
        assert!(ledger.stats().duplicate_inputs_ignored >= 4);

        // Verify tick 18 preserved the exact one-shot order!
        let t18 = ledger.slot(1002, 18);
        let received = t18.as_received().expect("tick 18 received");
        assert_eq!(received.orders.len(), 1);
        assert_eq!(received.orders[0].id, 201);

        // Verify conflicting input for an already-received tick is rejected.
        let mut conflicting = TickInput::empty();
        conflicting.held = MoveInput {
            forward: 1,
            strafe: 0,
            turn: 0,
            world_relative: true,
            aim_yaw_q: None,
        };
        ledger.ingest_remote_entries(1002, false, vec![(18, conflicting)]);
        assert_eq!(ledger.stats().conflicting_inputs_rejected, 1);
        assert_eq!(ledger.slot(1002, 18).as_received().unwrap().orders.len(), 1);
    }

    #[test]
    fn small_sliding_window_bounds_memory_ignores_stale_dups_preserves_unconfirmed_and_reports_unrecoverable_nack()
    {
        // Tiny sliding window (16 ticks) pushed over 240 ticks to verify exact boundary behavior.
        let mut ledger = ContiguousInputLedger::with_history_window(1001, vec![1001, 1002], 4, 16);

        for t in 1..=200u64 {
            assert!(ledger.record_local_input(t, TickInput::empty()));
            ledger.ingest_remote_entries(1002, false, vec![(t, TickInput::empty())]);
            assert!(ledger.has_all_inputs_for(t));
            ledger.compact_through(t);
            assert!(
                ledger.local_len() <= 16,
                "local_inputs exceeded sliding window at tick {t}: {}",
                ledger.local_len()
            );
            assert!(
                ledger.remote_len(1002) <= 16,
                "remote_inputs exceeded sliding window at tick {t}: {}",
                ledger.remote_len(1002)
            );
        }

        // Retained range after 200 ticks with window=16 is [185..=200].
        assert_eq!(ledger.local_retained_from_tick(), 185);
        assert_eq!(ledger.global_contiguous_confirmed_tick(), Some(200));
        assert_eq!(ledger.stats().local_ticks_compacted, 184);
        assert_eq!(ledger.stats().remote_ticks_compacted, 184);

        // Old duplicate carrying an order behind the compacted boundary MUST be ignored cleanly
        // (never re-inserted, never growing memory, never re-applied).
        let mut old_order = TickInput::empty();
        old_order.orders.push(TickOrder::move_primary(999, [5.0, 5.0]));
        ledger.ingest_remote_entries(1002, false, vec![(10, old_order.clone()), (184, old_order)]);
        assert_eq!(ledger.remote_len(1002), 16);
        assert!(ledger.slot(1002, 10).is_missing());
        assert!(ledger.slot(1002, 184).is_missing());
        assert_eq!(ledger.stats().stale_inputs_ignored, 2);

        // Runaway future packet beyond max_future_span (16) is explicitly dropped, bounding memory.
        ledger.ingest_remote_entries(1002, false, vec![(250, TickInput::empty())]);
        assert_eq!(ledger.stats().future_window_overflow_dropped, 1);
        assert_eq!(ledger.remote_len(1002), 16);

        // NACK mixing an already-compacted tick (50) and an available tick (190):
        // returns BOTH repair for 190 AND explicit InputRepairUnavailable for 50!
        let resp = ledger.build_repair(&[50, 190]);
        assert!(matches!(
            resp.repair,
            Some(Sr2LockstepWireMsg::InputRepair { ref entries, .. }) if entries.len() == 1 && entries[0].0 == 190
        ));
        assert!(matches!(
            resp.unavailable,
            Some(Sr2LockstepWireMsg::InputRepairUnavailable {
                ref unavailable_ticks,
                earliest_available_tick: 185,
                ..
            }) if unavailable_ticks == &[50]
        ));
        assert_eq!(ledger.stats().unrecoverable_nacks_received, 1);

        // Unconfirmed hole ahead of 200 (201 missing, 202..=205 received with an order at 203):
        // compact_through(205) MUST NOT evict the unconfirmed ticks or lose the NACK for 201!
        for t in 201..=205u64 {
            assert!(ledger.record_local_input(t, TickInput::empty()));
        }
        let mut t203 = TickInput::empty();
        t203.orders.push(TickOrder::move_primary(555, [1.0, 2.0]));
        ledger.ingest_remote_entries(
            1002,
            false,
            vec![
                (202, TickInput::empty()),
                (203, t203),
                (204, TickInput::empty()),
                (205, TickInput::empty()),
            ],
        );
        ledger.compact_through(205);
        assert_eq!(ledger.global_contiguous_confirmed_tick(), Some(200));
        assert_eq!(
            ledger.slot(1002, 203).as_received().unwrap().orders[0].id,
            555,
            "unconfirmed future order must never be silently evicted"
        );
        let nacks = ledger.pending_nacks(Some(201));
        assert!(matches!(
            nacks.as_slice(),
            [(1002, Sr2LockstepWireMsg::InputNack { missing_ticks, .. })] if missing_ticks == &[201]
        ));

        // Filling the hole at 201 advances contiguously past the boundary to 205!
        ledger.ingest_remote_entries(1002, true, vec![(201, TickInput::empty())]);
        assert_eq!(ledger.global_contiguous_confirmed_tick(), Some(205));
        ledger.compact_through(205);
        assert_eq!(ledger.local_retained_from_tick(), 190);
        assert_eq!(ledger.local_len(), 16);
        assert_eq!(ledger.remote_len(1002), 16);

        // Unrecoverable repair report for already-confirmed tick 190 is ignored; for missing tick 206 is surfaced!
        assert!(ledger.record_unrecoverable_repair(1002, &[190]).is_empty());
        assert_eq!(ledger.record_unrecoverable_repair(1002, &[206]), vec![206]);
    }
}
