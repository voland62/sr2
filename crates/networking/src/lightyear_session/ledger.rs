//! Contiguous per-tick input ledger and Lightyear `ch0` gap-recovery protocol.
//!
//! Guarantees that:
//! - Missing remote ticks are NEVER substituted with hold-last or empty inputs.
//! - Confirmation (`contiguous_confirmed_tick`) advances strictly contiguously `1, 2, 3, ...`
//!   and NEVER jumps over a gap even if newer ticks arrive out of order.
//! - Late older packets arriving after newer packets fill gaps instead of being discarded.
//! - Burst losses longer than `packet_redundancy` trigger targeted NACK/repair recovery over
//!   Lightyear's `ch0` link channel using immutable recorded local inputs.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sr2_protocol::{ArenaSnapshot, OneShotOrderKind, PlayerId, TickInput, TickInputSlot};

/// Sliding redundancy window carried in each `InputBatch` (matching Lightyear's `InputChannel` default).
pub const LOCKSTEP_INPUT_REDUNDANCY: usize = 10;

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
}

impl Sr2LockstepWireMsg {
    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::InputBatch { .. } => "input_batch",
            Self::InputNack { .. } => "input_nack",
            Self::InputRepair { .. } => "input_repair",
        }
    }

    pub fn contained_ticks(&self) -> Vec<u64> {
        match self {
            Self::InputBatch { entries, .. } | Self::InputRepair { entries, .. } => {
                entries.iter().map(|(t, _)| *t).collect()
            }
            Self::InputNack { missing_ticks, .. } => missing_ticks.clone(),
        }
    }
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
    pub out_of_order_inputs_accepted: u64,
    pub holes_detected: u64,
    pub holes_repaired: u64,
    pub conflicting_inputs_rejected: u64,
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

/// Complete post-step observation recorded for every executed Lockstep tick.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LockstepTickRecord {
    pub gameplay_tick: u64,
    pub network_tick: u32,
    pub substep_count: u32,
    pub confirmed_tick: Option<u64>,
    pub wall_ms: u64,
    pub state_hash: String,
    pub unit_contact_ticks: u64,
    pub applied_orders: Vec<AppliedOrderSummary>,
    pub inputs_by_player: BTreeMap<PlayerId, TickInput>,
    pub snapshot: ArenaSnapshot,
}

/// Tracks exact per-player per-tick inputs with a strictly contiguous confirmation frontier.
#[derive(Clone, Debug)]
pub struct ContiguousInputLedger {
    local_id: PlayerId,
    roster: Vec<PlayerId>,
    redundancy: usize,
    local_inputs: BTreeMap<u64, TickInput>,
    remote_inputs: BTreeMap<PlayerId, BTreeMap<u64, TickInput>>,
    highest_seen_remote: BTreeMap<PlayerId, u64>,
    contiguous_frontier: BTreeMap<PlayerId, u64>,
    stats: LedgerStats,
}

impl ContiguousInputLedger {
    pub fn new(local_id: PlayerId, mut roster: Vec<PlayerId>, redundancy: usize) -> Self {
        roster.sort_unstable();
        roster.dedup();
        let mut remote_inputs = BTreeMap::new();
        let mut highest_seen_remote = BTreeMap::new();
        let mut contiguous_frontier = BTreeMap::new();
        for &id in &roster {
            contiguous_frontier.insert(id, 0);
            if id != local_id {
                remote_inputs.insert(id, BTreeMap::new());
                highest_seen_remote.insert(id, 0);
            }
        }
        Self {
            local_id,
            roster,
            redundancy: redundancy.max(1),
            local_inputs: BTreeMap::new(),
            remote_inputs,
            highest_seen_remote,
            contiguous_frontier,
            stats: LedgerStats::default(),
        }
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

    pub fn latest_local_tick(&self) -> u64 {
        self.local_inputs.keys().next_back().copied().unwrap_or(0)
    }

    /// Records the immutable local [`TickInput`] for `tick` exactly once.
    /// Returns `true` if newly recorded, `false` if already recorded (never overwrites).
    pub fn record_local_input(&mut self, tick: u64, input: TickInput) -> bool {
        if tick == 0 || self.local_inputs.contains_key(&tick) {
            return false;
        }
        let (canonical, _overflow) = input.into_bounded();
        self.local_inputs.insert(tick, canonical);
        self.recompute_frontier(self.local_id);
        true
    }

    /// Builds a redundant `InputBatch` covering up to `self.redundancy` latest local ticks.
    pub fn build_local_batch(&mut self) -> Option<Sr2LockstepWireMsg> {
        let end_tick = self.latest_local_tick();
        if end_tick == 0 {
            return None;
        }
        let start_tick = end_tick.saturating_sub(self.redundancy as u64 - 1).max(1);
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

    /// Builds a targeted `InputRepair` answering a peer's `InputNack`.
    pub fn build_repair(&mut self, requested_ticks: &[u64]) -> Option<Sr2LockstepWireMsg> {
        self.stats.nacks_received += 1;
        let mut entries = Vec::new();
        for &t in requested_ticks.iter().take(MAX_NACK_TICKS_PER_MESSAGE) {
            if let Some(inp) = self.local_inputs.get(&t) {
                entries.push((t, inp.clone()));
            }
        }
        if entries.is_empty() {
            return None;
        }
        self.stats.repairs_sent += 1;
        Some(Sr2LockstepWireMsg::InputRepair {
            from_player: self.local_id,
            entries,
        })
    }

    /// Ingests an inbound `InputBatch` or `InputRepair` from a remote peer.
    ///
    /// Never fills gaps with hold-last, never drops late older ticks that fill a hole,
    /// ignores identical duplicates, and rejects conflicting inputs for an already-received tick.
    pub fn ingest_remote_entries(
        &mut self,
        from_player: PlayerId,
        is_repair: bool,
        entries: Vec<(u64, TickInput)>,
    ) {
        if is_repair {
            self.stats.repairs_received += 1;
        } else {
            self.stats.batches_received += 1;
        }
        let Some(peer_map) = self.remote_inputs.get_mut(&from_player) else {
            return;
        };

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

        let mut new_highest = prev_highest;
        for (tick, raw_input) in entries {
            if tick == 0 {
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
        };
        ledger.ingest_remote_entries(1002, false, vec![(18, conflicting)]);
        assert_eq!(ledger.stats().conflicting_inputs_rejected, 1);
        assert_eq!(ledger.slot(1002, 18).as_received().unwrap().orders.len(), 1);
    }
}
