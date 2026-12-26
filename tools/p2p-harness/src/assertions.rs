use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sr2_protocol::PlayerId;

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
    pub motion_vel_p95_err_mps: f64,
    pub max_tick_lag: u64,
    pub convergence_window_ms: u64,
    pub min_snapshot_coverage: f64,
    pub rationale: String,
}

impl Default for ToleranceConfig {
    fn default() -> Self {
        Self {
            rest_pos_err_m: 0.25,
            motion_pos_err_m: 0.75,
            recovery_pos_err_m: 0.35,
            rest_yaw_err_rad: 0.15,
            motion_yaw_err_rad: 0.35,
            rest_vel_err_mps: 0.25,
            motion_vel_p95_err_mps: 0.50,
            max_tick_lag: 2,
            convergence_window_ms: 3000,
            min_snapshot_coverage: 0.95,
            rationale: "Preliminary local-profile tolerances fixed prior to 5-run baseline desync-repro series (Checkpoint 1).".to_string(),
        }
    }
}

/// First observed violation of a configured tolerance threshold, attributed to the exact player
/// whose measured error exceeded the configured limit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToleranceViolation {
    pub tick: u64,
    pub window: String,
    pub peer_a: String,
    pub peer_b: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub player_id: Option<PlayerId>,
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
    pub window_duration_ms: u64,
    pub tick_rate_hz: u32,
    /// Full union tick span observed across any active peer inside the wall-time window.
    pub window_tick_span: Option<(u64, u64)>,
    /// Intersection tick range where all active peers had snapshots.
    pub tick_range_compared: Option<(u64, u64)>,
    pub shared_ticks_compared: usize,
    pub expected_ticks_from_wall: usize,
    pub expected_ticks_in_range: usize,
    pub per_peer_observed_ticks: BTreeMap<String, usize>,
    pub snapshot_coverage: Option<f64>,
    pub missing_tick_gaps: Vec<MissingTickGap>,
    pub pairwise_comparisons: usize,
    pub exact_diff_ticks: usize,
    pub exact_diff_fields_total: usize,
    pub tolerance_violation_count: usize,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<String>,
}

/// Layer 2: Live real-time replication verdict (evaluated independently of room structure
/// and separately from exact SHA-256 matching).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RealtimeReplicationVerdict {
    pub passed: bool,
    pub exact_state_matched_all_ticks: bool,
    pub exact_diff_ticks_total: usize,
    pub tolerance_violations_total: usize,
    pub details: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<String>,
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

/// Independently evaluates Layer 1 (room structure) across all observed windows.
pub fn evaluate_room_structure(windows: &[WindowAnalysis]) -> RoomStructureVerdict {
    if windows.is_empty() {
        return RoomStructureVerdict {
            passed: false,
            details: "no post-readiness observation windows were recorded".to_string(),
            failures: vec!["no observation windows recorded".to_string()],
        };
    }

    let mut failures = Vec::new();
    for w in windows {
        if w.shared_ticks_compared == 0 {
            failures.push(format!(
                "window '{}' has 0 shared ticks compared (expected_in_range={})",
                w.window_name, w.expected_ticks_in_range
            ));
        }
        if w.roster_mismatch_ticks > 0 {
            failures.push(format!(
                "window '{}' had {} roster mismatch ticks",
                w.window_name, w.roster_mismatch_ticks
            ));
        }
        if w.color_mismatch_ticks > 0 {
            failures.push(format!(
                "window '{}' had {} color mismatch ticks",
                w.window_name, w.color_mismatch_ticks
            ));
        }
    }

    let passed = failures.is_empty();
    let details = if passed {
        format!(
            "verified room structure across {} windows (0 roster/color mismatches)",
            windows.len()
        )
    } else {
        failures.join("; ")
    };

    RoomStructureVerdict {
        passed,
        details,
        failures,
    }
}

/// Independently evaluates Layer 2 (real-time replication tolerances, tick lag, and observer
/// coverage) across all observed windows. Exact bit-for-bit state parity is reported separately.
pub fn evaluate_realtime_replication(
    windows: &[WindowAnalysis],
    tolerances: &ToleranceConfig,
) -> RealtimeReplicationVerdict {
    if windows.is_empty() {
        return RealtimeReplicationVerdict {
            passed: false,
            exact_state_matched_all_ticks: false,
            exact_diff_ticks_total: 0,
            tolerance_violations_total: 0,
            details: "no observation windows recorded for replication analysis".to_string(),
            failures: vec!["no observation windows recorded".to_string()],
        };
    }

    let mut failures = Vec::new();
    let mut exact_diff_ticks_total = 0usize;
    let mut tolerance_violations_total = 0usize;

    for w in windows {
        exact_diff_ticks_total += w.exact_diff_ticks;
        tolerance_violations_total += w.tolerance_violation_count;

        if w.shared_ticks_compared == 0 {
            failures.push(format!(
                "window '{}': 0 shared ticks compared",
                w.window_name
            ));
            continue;
        }

        match w.snapshot_coverage {
            Some(cov) if cov < tolerances.min_snapshot_coverage => {
                failures.push(format!(
                    "window '{}': snapshot_coverage={cov:.4} < min {:.4} (shared={}/{}, gaps={})",
                    w.window_name,
                    tolerances.min_snapshot_coverage,
                    w.shared_ticks_compared,
                    w.expected_ticks_in_range,
                    w.missing_tick_gaps.len()
                ));
            }
            None => {
                failures.push(format!(
                    "window '{}': snapshot_coverage unavailable (expected_ticks_in_range=0)",
                    w.window_name
                ));
            }
            _ => {}
        }

        if let Some(ref viol) = w.first_tolerance_violation {
            failures.push(format!(
                "window '{}': {} tolerance violations (first at tick {}, {} vs {}, player={:?}, {}={:.4}{} > {:.4}{})",
                w.window_name,
                w.tolerance_violation_count,
                viol.tick,
                viol.peer_a,
                viol.peer_b,
                viol.player_id,
                viol.metric,
                viol.observed,
                viol.unit,
                viol.limit,
                viol.unit
            ));
        }

        if let Some(max_lag) = w.tick_lag_ticks.max
            && max_lag > tolerances.max_tick_lag as f64
        {
            failures.push(format!(
                "window '{}': max_tick_lag={max_lag:.0} > limit {}",
                w.window_name, tolerances.max_tick_lag
            ));
        }

        if w.is_motion_window {
            if let Some(vel_p95) = w.vel_err_xz_mps.p95
                && vel_p95 > tolerances.motion_vel_p95_err_mps
            {
                failures.push(format!(
                    "window '{}': vel_err_p95={vel_p95:.4}m/s > limit {:.4}m/s",
                    w.window_name, tolerances.motion_vel_p95_err_mps
                ));
            }
        }
    }

    let passed = failures.is_empty();
    let exact_state_matched_all_ticks = exact_diff_ticks_total == 0
        && windows.iter().all(|w| w.shared_ticks_compared > 0);
    let details = if passed {
        format!(
            "all {} windows within tolerances (exact_bit_match={}, exact_diff_ticks={})",
            windows.len(),
            exact_state_matched_all_ticks,
            exact_diff_ticks_total
        )
    } else {
        failures.join("; ")
    };

    RealtimeReplicationVerdict {
        passed,
        exact_state_matched_all_ticks,
        exact_diff_ticks_total,
        tolerance_violations_total,
        details,
        failures,
    }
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
        details: format!(
            "bit-exact across {ticks} ticks from snapshot tick {}",
            initial.tick
        ),
    }
}
