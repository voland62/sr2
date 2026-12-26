use serde::{Deserialize, Serialize};

use crate::state_diff::{DistributionStats, FieldDiff};

/// Explicit numeric tolerances, windows, and coverage thresholds serialized into every report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToleranceConfig {
    pub rest_pos_err_m: f64,
    pub motion_pos_err_m: f64,
    pub recovery_pos_err_m: f64,
    pub rest_yaw_err_rad: f64,
    pub motion_yaw_err_rad: f64,
    pub rest_vel_err_mps: f64,
    pub motion_vel_err_mps: f64,
    pub max_tick_lag: u64,
    pub convergence_window_ms: u64,
    pub min_snapshot_coverage: f64,
    pub rationale: String,
}

impl Default for ToleranceConfig {
    fn default() -> Self {
        Self {
            rest_pos_err_m: 0.25,
            motion_pos_err_m: 1.50,
            recovery_pos_err_m: 0.35,
            rest_yaw_err_rad: 0.15,
            motion_yaw_err_rad: 0.45,
            rest_vel_err_mps: 0.25,
            motion_vel_err_mps: 3.00,
            max_tick_lag: 4,
            convergence_window_ms: 3000,
            min_snapshot_coverage: 0.80,
            rationale: "Initial baseline tolerances prior to calibration from Stage B desync-repro measurements.".to_string(),
        }
    }
}

/// First observed violation of a configured tolerance threshold.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToleranceViolation {
    pub tick: u64,
    pub window: String,
    pub peer_a: String,
    pub peer_b: String,
    pub metric: String,
    pub observed: f64,
    pub limit: f64,
    pub unit: String,
    pub field_diff: Option<FieldDiff>,
}

/// Recorded gap where an expected active peer had missing tick snapshots in an analysis window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissingTickGap {
    pub peer: String,
    pub from_tick: u64,
    pub to_tick: u64,
    pub missing_count: u64,
}

/// Artifact written to `first-divergence.json` whenever exact diffs or tolerance violations exist.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirstDivergenceRecord {
    pub scenario: String,
    pub history_complete: bool,
    pub observation_note: String,
    pub attribution_note: String,
    pub missing_tick_gaps: Vec<MissingTickGap>,
    pub first_exact_diff: Option<FieldDiff>,
    pub first_tolerance_violation: Option<ToleranceViolation>,
}

/// Per-window pairwise comparison summary produced by the independent observer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowAnalysis {
    pub window_name: String,
    pub active_peers: Vec<String>,
    pub is_motion_window: bool,
    pub tick_range_compared: Option<(u64, u64)>,
    pub shared_ticks_compared: usize,
    pub expected_ticks_in_range: usize,
    pub snapshot_coverage: Option<f64>,
    pub missing_tick_gaps: Vec<MissingTickGap>,
    pub pairwise_comparisons: usize,
    pub exact_diff_ticks: usize,
    pub exact_diff_fields_total: usize,
    pub roster_mismatch_ticks: usize,
    pub color_mismatch_ticks: usize,
    pub input_mismatch_events: usize,
    pub move_target_mismatch_events: usize,
    pub pos_err_xz_m: DistributionStats,
    pub vel_err_xz_mps: DistributionStats,
    pub yaw_err_rad: DistributionStats,
    pub tick_lag_ticks: DistributionStats,
    pub first_exact_diff: Option<FieldDiff>,
    pub first_tolerance_violation: Option<ToleranceViolation>,
}

/// Layer 1: Room structure invariant verdict.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomStructureVerdict {
    pub passed: bool,
    pub details: String,
}

/// Layer 2: Live real-time replication verdict (separate from exact SHA-256 matching).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RealtimeReplicationVerdict {
    pub passed: bool,
    pub exact_state_matched_all_ticks: bool,
    pub details: String,
}

/// Layer 3: Pure simulation determinism verdict (same snapshot + identical ordered commands).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeterminismVerdict {
    pub evaluated: bool,
    pub passed: Option<bool>,
    pub ticks_checked: u64,
    pub first_diff: Option<FieldDiff>,
    pub details: String,
}

/// Runs a standalone positive determinism control on two fresh `ArenaSim` instances
/// given an initial snapshot and identical ordered inputs (without live pose-blending).
pub fn verify_simulation_determinism_control(
    initial: &sr2_protocol::ArenaSnapshot,
    ticks: u64,
) -> DeterminismVerdict {
    use crate::state_diff::compare_snapshots;
    use sr2_simulation::ArenaSim;

    let mut sim_a = ArenaSim::from_snapshot(initial);
    let mut sim_b = ArenaSim::from_snapshot(initial);
    for _ in 0..ticks {
        sim_a.step();
        sim_b.step();
        let diff = compare_snapshots(
            sim_a.tick,
            "control_A",
            &sim_a.to_snapshot(),
            "control_B",
            &sim_b.to_snapshot(),
        );
        if !diff.is_bit_exact() {
            return DeterminismVerdict {
                evaluated: true,
                passed: Some(false),
                ticks_checked: sim_a.tick - initial.tick,
                first_diff: diff.exact_diffs.into_iter().next(),
                details: format!("determinism diverged at tick {}", sim_a.tick),
            };
        }
    }
    DeterminismVerdict {
        evaluated: true,
        passed: Some(true),
        ticks_checked: ticks,
        first_diff: None,
        details: format!("bit-exact across {ticks} ticks from snapshot tick {}", initial.tick),
    }
}
