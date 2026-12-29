//! Per-peer monotonic latency, CPU timing, provisional error, and memory footprint telemetry
//! for Phase 1.6 Task 1.6.6 comparative benchmarks.

use std::collections::VecDeque;

use lightyear_core::time::Instant;
use serde::{Deserialize, Serialize};
use sr2_protocol::PlayerId;

/// Bounded sample ring capacities for live performance telemetry.
pub const DEFAULT_PERF_STEP_CAP: usize = 4096;
pub const DEFAULT_PERF_ROLLBACK_CAP: usize = 1024;
pub const DEFAULT_PERF_CMD_LATENCY_CAP: usize = 1024;

/// Category of local user command for separated direct-control vs RTS latency reporting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandLatencyKind {
    /// Held movement / direct pilot input change (`Command::Input`).
    DirectControl,
    /// One-shot RTS order (`Command::MoveOrder` / `Cancel`).
    RtsOrder,
}

/// Monotonic-clock latency sample recorded strictly on the submitting peer's local clock.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandLatencyRecord {
    pub kind: CommandLatencyKind,
    pub apply_tick: u64,
    pub order_id: Option<u64>,
    /// Elapsed microseconds from `submit()` to first simulation execution of `apply_tick`.
    pub local_effect_us: Option<u64>,
    /// Elapsed microseconds from `submit()` to irreversible confirmation (`confirmed >= apply_tick`).
    pub confirmed_us: Option<u64>,
}

/// Internal in-flight command tracker awaiting local execution and/or confirmation.
#[derive(Clone, Debug)]
pub(crate) struct PendingCommandLatency {
    pub kind: CommandLatencyKind,
    pub apply_tick: u64,
    pub order_id: Option<u64>,
    pub submitted_at: Instant,
    pub local_effect_us: Option<u64>,
    pub confirmed_us: Option<u64>,
}

/// CPU time breakdown for a single forward fixed simulation tick (microseconds).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickCpuSample {
    pub tick: u64,
    /// Pure simulation + Avian physics step time excluding snapshot/hash capture (`us`).
    pub step_us: u64,
    /// Canonical + extended snapshot projection, SHA-256 hashing, and optional checkpoint save (`us`).
    pub snapshot_save_us: u64,
    /// Combined forward tick + history/snapshot save time (`step_us + snapshot_save_us`, `us`).
    pub total_us: u64,
}

/// CPU time and provisional correction magnitude for a single rollback replay event.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RollbackCpuSample {
    pub restore_tick: u64,
    pub replay_from_tick: u64,
    pub replay_to_tick: u64,
    pub depth: u64,
    /// Time spent inside stock Lightyear `RollbackSystems::Prepare` (`us`).
    pub restore_us: u64,
    /// Total rollback duration for this frame (`Prepare` + full replay + `EndRollback`, `us`).
    pub replay_frame_us: u64,
    /// Maximum XZ position jump across all entities comparing overwritten provisional snapshot vs
    /// post-replay snapshot at `replay_to_tick` (meters).
    pub max_provisional_pos_err_m: f32,
}

/// Per-peer memory footprint snapshot of history rings and serialized payload sizes (bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryFootprintStats {
    /// Exact measured bytes of `ConfirmedWorldHistory` + staged checkpoints.
    pub state_history_exact_bytes: usize,
    /// Documented estimate of Lightyear's internal `PredictionHistory` component buffers
    /// (`history_window_ticks * entity_count * 256` bytes across Position/Rotation/Vel/Control).
    pub lightyear_component_history_est_bytes: usize,
    /// Exact measured bytes of `ContiguousInputLedger` + `SessionInputJournal` input maps.
    pub input_ledger_bytes: usize,
    /// Exact measured bytes of `LockstepTickRecord`, `RollbackCorrectionRecord`, `GameEffectRecord`,
    /// and `LockstepPauseRecord` history rings.
    pub hash_record_history_bytes: usize,
    /// Total accounted history memory (`state_exact + lightyear_est + input_ledger + hash_records`).
    pub total_history_bytes: usize,
    /// Exact serialized byte size of the latest canonical `ArenaSnapshot` (JSON).
    pub snapshot_serialized_bytes: usize,
    /// Exact serialized byte size of the latest `ArenaWorldCheckpoint` (JSON, 0 if none).
    pub checkpoint_serialized_bytes: usize,
    pub entity_count: usize,
    pub history_window_ticks: usize,
}

/// Aggregated per-peer performance telemetry drained or queried by comparative harnesses.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionPerfMetrics {
    pub step_samples: Vec<TickCpuSample>,
    pub rollback_samples: Vec<RollbackCpuSample>,
    pub command_latencies: Vec<CommandLatencyRecord>,
    pub confirm_lag_ticks_samples: Vec<u64>,
    pub memory_footprint: MemoryFootprintStats,
    pub step_samples_dropped: u64,
    pub rollback_samples_dropped: u64,
    pub command_latencies_dropped: u64,
}

#[derive(Default)]
pub(crate) struct PerfMetricsCollector {
    pub step_samples: VecDeque<TickCpuSample>,
    pub rollback_samples: VecDeque<RollbackCpuSample>,
    pub pending_commands: Vec<PendingCommandLatency>,
    pub completed_commands: VecDeque<CommandLatencyRecord>,
    pub confirm_lag_ticks_samples: VecDeque<u64>,
    pub step_samples_dropped: u64,
    pub rollback_samples_dropped: u64,
    pub command_latencies_dropped: u64,
    pub last_snapshot_bytes: usize,
    pub last_checkpoint_bytes: usize,
}

impl PerfMetricsCollector {
    pub fn clear(&mut self) {
        self.step_samples.clear();
        self.rollback_samples.clear();
        self.pending_commands.clear();
        self.completed_commands.clear();
        self.confirm_lag_ticks_samples.clear();
        self.step_samples_dropped = 0;
        self.rollback_samples_dropped = 0;
        self.command_latencies_dropped = 0;
        self.last_snapshot_bytes = 0;
        self.last_checkpoint_bytes = 0;
    }

    pub fn push_step(&mut self, sample: TickCpuSample) {
        if self.step_samples.len() >= DEFAULT_PERF_STEP_CAP {
            self.step_samples.pop_front();
            self.step_samples_dropped += 1;
        }
        self.step_samples.push_back(sample);
    }

    pub fn push_rollback(&mut self, sample: RollbackCpuSample) {
        if self.rollback_samples.len() >= DEFAULT_PERF_ROLLBACK_CAP {
            self.rollback_samples.pop_front();
            self.rollback_samples_dropped += 1;
        }
        self.rollback_samples.push_back(sample);
    }

    pub fn push_confirm_lag(&mut self, lag: u64) {
        if self.confirm_lag_ticks_samples.len() >= DEFAULT_PERF_STEP_CAP {
            self.confirm_lag_ticks_samples.pop_front();
        }
        self.confirm_lag_ticks_samples.push_back(lag);
    }

    pub fn record_submit(
        &mut self,
        kind: CommandLatencyKind,
        apply_tick: u64,
        order_id: Option<u64>,
        now: Instant,
    ) {
        if self.pending_commands.len() >= DEFAULT_PERF_CMD_LATENCY_CAP {
            self.pending_commands.remove(0);
            self.command_latencies_dropped += 1;
        }
        self.pending_commands.push(PendingCommandLatency {
            kind,
            apply_tick,
            order_id,
            submitted_at: now,
            local_effect_us: None,
            confirmed_us: None,
        });
    }

    pub fn on_tick_executed(&mut self, executed_tick: u64, now: Instant) {
        for p in &mut self.pending_commands {
            if p.local_effect_us.is_none() && executed_tick >= p.apply_tick {
                p.local_effect_us =
                    Some(now.saturating_duration_since(p.submitted_at).as_micros() as u64);
            }
        }
    }

    pub fn on_tick_confirmed(&mut self, confirmed_tick: u64, now: Instant) {
        let mut still_pending = Vec::with_capacity(self.pending_commands.len());
        for mut p in self.pending_commands.drain(..) {
            if p.confirmed_us.is_none() && confirmed_tick >= p.apply_tick {
                let us = now.saturating_duration_since(p.submitted_at).as_micros() as u64;
                p.confirmed_us = Some(us);
                if p.local_effect_us.is_none() {
                    p.local_effect_us = Some(us);
                }
                if self.completed_commands.len() >= DEFAULT_PERF_CMD_LATENCY_CAP {
                    self.completed_commands.pop_front();
                    self.command_latencies_dropped += 1;
                }
                self.completed_commands.push_back(CommandLatencyRecord {
                    kind: p.kind,
                    apply_tick: p.apply_tick,
                    order_id: p.order_id,
                    local_effect_us: p.local_effect_us,
                    confirmed_us: p.confirmed_us,
                });
            } else {
                still_pending.push(p);
            }
        }
        self.pending_commands = still_pending;
    }

    pub fn snapshot(&self, memory_footprint: MemoryFootprintStats) -> SessionPerfMetrics {
        let mut command_latencies: Vec<CommandLatencyRecord> =
            self.completed_commands.iter().cloned().collect();
        // Include still-unconfirmed commands explicitly with confirmed_us = None (never hidden!).
        for p in &self.pending_commands {
            command_latencies.push(CommandLatencyRecord {
                kind: p.kind,
                apply_tick: p.apply_tick,
                order_id: p.order_id,
                local_effect_us: p.local_effect_us,
                confirmed_us: None,
            });
        }
        SessionPerfMetrics {
            step_samples: self.step_samples.iter().copied().collect(),
            rollback_samples: self.rollback_samples.iter().copied().collect(),
            command_latencies,
            confirm_lag_ticks_samples: self.confirm_lag_ticks_samples.iter().copied().collect(),
            memory_footprint,
            step_samples_dropped: self.step_samples_dropped,
            rollback_samples_dropped: self.rollback_samples_dropped,
            command_latencies_dropped: self.command_latencies_dropped,
        }
    }
}

/// Computes maximum XZ Euclidean position jump (meters) between two snapshots across common entities.
pub(crate) fn max_snapshot_pos_jump_m(
    before: &sr2_protocol::ArenaSnapshot,
    after: &sr2_protocol::ArenaSnapshot,
) -> f32 {
    let mut max_err = 0.0f32;
    for pa in &after.players {
        if let Some(pb) = before.players.iter().find(|p| p.id == pa.id) {
            let dx = pa.position[0] - pb.position[0];
            let dz = pa.position[2] - pb.position[2];
            let d = (dx * dx + dz * dz).sqrt();
            if d > max_err {
                max_err = d;
            }
        }
    }
    max_err
}

/// Helper to compute exact `PlayerId` -> serialized JSON size of a snapshot.
pub(crate) fn serialized_json_len<T: Serialize>(val: &T) -> usize {
    serde_json::to_vec(val).map_or(0, |v| v.len())
}

/// Estimates total heap bytes of `Vec<T>`/`BTreeMap` entries conservatively using `size_of` + payload.
#[allow(dead_code)]
pub(crate) fn estimate_player_input_map_bytes(
    map: &std::collections::BTreeMap<PlayerId, std::collections::BTreeMap<u64, sr2_protocol::TickInput>>,
) -> usize {
    let mut total = std::mem::size_of_val(map);
    for inner in map.values() {
        total += 64 + inner.len() * (std::mem::size_of::<u64>() + std::mem::size_of::<sr2_protocol::TickInput>() + 48);
        for inp in inner.values() {
            total += inp.orders.len() * (std::mem::size_of::<sr2_protocol::TickOrder>() + 32);
        }
    }
    total
}
