use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sr2_protocol::{ArenaSnapshot, PlayerCubeState, PlayerId};
use sr2_simulation::wrap_angle;

/// Single exact field difference observed between two peers at the same simulation tick.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldDiff {
    pub tick: u64,
    pub peer_a: String,
    pub peer_b: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub player_id: Option<PlayerId>,
    pub field_path: String,
    pub value_a: String,
    pub value_b: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub magnitude: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

/// Complete pairwise comparison between two peers' `ArenaSnapshot`s at a given tick.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairwiseSnapshotDiff {
    pub tick: u64,
    pub peer_a: String,
    pub peer_b: String,
    pub exact_diffs: Vec<FieldDiff>,
    pub max_pos_err_xz_m: f64,
    pub worst_pos_player: Option<PlayerId>,
    pub max_vel_err_xz_mps: f64,
    pub worst_vel_player: Option<PlayerId>,
    pub max_yaw_err_rad: f64,
    pub worst_yaw_player: Option<PlayerId>,
    pub roster_mismatch: bool,
    pub color_mismatch: bool,
    pub input_mismatches: usize,
    pub move_target_mismatches: usize,
}

impl PairwiseSnapshotDiff {
    pub fn is_bit_exact(&self) -> bool {
        self.exact_diffs.is_empty()
    }

    pub fn field_diff_for(&self, player_id: PlayerId, suffix: &str) -> Option<&FieldDiff> {
        self.exact_diffs
            .iter()
            .find(|d| d.player_id == Some(player_id) && d.field_path.ends_with(suffix))
    }
}

/// Summary statistics for a numeric distribution with explicit units.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DistributionStats {
    pub count: usize,
    pub unit: String,
    pub mean: Option<f64>,
    pub p50: Option<f64>,
    pub p95: Option<f64>,
    pub p99: Option<f64>,
    pub max: Option<f64>,
}

impl DistributionStats {
    pub fn from_samples(samples: &[f64], unit: impl Into<String>) -> Self {
        let unit = unit.into();
        if samples.is_empty() {
            return Self {
                count: 0,
                unit,
                mean: None,
                p50: None,
                p95: None,
                p99: None,
                max: None,
            };
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let sum: f64 = sorted.iter().copied().sum();
        let mean = sum / sorted.len() as f64;
        Self {
            count: sorted.len(),
            unit,
            mean: Some(mean),
            p50: Some(percentile_sorted(&sorted, 0.50)),
            p95: Some(percentile_sorted(&sorted, 0.95)),
            p99: Some(percentile_sorted(&sorted, 0.99)),
            max: sorted.last().copied(),
        }
    }
}

fn percentile_sorted(sorted: &[f64], q: f64) -> f64 {
    debug_assert!(!sorted.is_empty());
    let n = sorted.len();
    if n == 1 {
        return sorted[0];
    }
    let idx = ((n - 1) as f64 * q.clamp(0.0, 1.0)).ceil() as usize;
    sorted[idx.min(n - 1)]
}

fn canonical_f32_bits(v: f32) -> u32 {
    if v == 0.0 {
        0.0f32.to_bits()
    } else if v.is_nan() {
        f32::NAN.to_bits()
    } else {
        v.to_bits()
    }
}

fn f32_exact_eq(a: f32, b: f32) -> bool {
    canonical_f32_bits(a) == canonical_f32_bits(b)
}

fn dist_xz_f64(a: [f32; 3], b: [f32; 3]) -> f64 {
    let dx = a[0] as f64 - b[0] as f64;
    let dz = a[2] as f64 - b[2] as f64;
    (dx * dx + dz * dz).sqrt()
}

fn fmt_vec3(v: [f32; 3]) -> String {
    format!("[{:?}, {:?}, {:?}]", v[0], v[1], v[2])
}

fn fmt_target(t: Option<[f32; 2]>) -> String {
    match t {
        None => "None".to_string(),
        Some([x, z]) => format!("Some([{x:?}, {z:?}])"),
    }
}

/// Compares two full `ArenaSnapshot`s at the same simulation tick without rounding.
pub fn compare_snapshots(
    tick: u64,
    peer_a: &str,
    snap_a: &ArenaSnapshot,
    peer_b: &str,
    snap_b: &ArenaSnapshot,
) -> PairwiseSnapshotDiff {
    let mut exact_diffs = Vec::new();
    let mut max_pos_err_xz_m = 0.0f64;
    let mut worst_pos_player: Option<PlayerId> = None;
    let mut max_vel_err_xz_mps = 0.0f64;
    let mut worst_vel_player: Option<PlayerId> = None;
    let mut max_yaw_err_rad = 0.0f64;
    let mut worst_yaw_player: Option<PlayerId> = None;
    let mut roster_mismatch = false;
    let mut color_mismatch = false;
    let mut input_mismatches = 0usize;
    let mut move_target_mismatches = 0usize;

    if snap_a.tick_rate_hz != snap_b.tick_rate_hz {
        exact_diffs.push(FieldDiff {
            tick,
            peer_a: peer_a.to_string(),
            peer_b: peer_b.to_string(),
            player_id: None,
            field_path: "arena.tick_rate_hz".to_string(),
            value_a: snap_a.tick_rate_hz.to_string(),
            value_b: snap_b.tick_rate_hz.to_string(),
            magnitude: Some((snap_a.tick_rate_hz as f64 - snap_b.tick_rate_hz as f64).abs()),
            unit: Some("Hz".to_string()),
        });
    }

    if snap_a.room_seed != snap_b.room_seed {
        exact_diffs.push(FieldDiff {
            tick,
            peer_a: peer_a.to_string(),
            peer_b: peer_b.to_string(),
            player_id: None,
            field_path: "arena.room_seed".to_string(),
            value_a: format!("0x{:016x}", snap_a.room_seed),
            value_b: format!("0x{:016x}", snap_b.room_seed),
            magnitude: None,
            unit: None,
        });
    }

    if !f32_exact_eq(snap_a.arena_half_extent, snap_b.arena_half_extent) {
        exact_diffs.push(FieldDiff {
            tick,
            peer_a: peer_a.to_string(),
            peer_b: peer_b.to_string(),
            player_id: None,
            field_path: "arena.arena_half_extent".to_string(),
            value_a: format!("{:?}", snap_a.arena_half_extent),
            value_b: format!("{:?}", snap_b.arena_half_extent),
            magnitude: Some(
                (snap_a.arena_half_extent as f64 - snap_b.arena_half_extent as f64).abs(),
            ),
            unit: Some("m".to_string()),
        });
    }

    let map_a: BTreeMap<PlayerId, &PlayerCubeState> =
        snap_a.players.iter().map(|p| (p.id, p)).collect();
    let map_b: BTreeMap<PlayerId, &PlayerCubeState> =
        snap_b.players.iter().map(|p| (p.id, p)).collect();
    let all_ids: BTreeSet<PlayerId> = map_a.keys().chain(map_b.keys()).copied().collect();

    for pid in all_ids {
        match (map_a.get(&pid), map_b.get(&pid)) {
            (Some(_), None) => {
                roster_mismatch = true;
                exact_diffs.push(FieldDiff {
                    tick,
                    peer_a: peer_a.to_string(),
                    peer_b: peer_b.to_string(),
                    player_id: Some(pid),
                    field_path: format!("players.{pid:016x}.presence"),
                    value_a: "present".to_string(),
                    value_b: "missing".to_string(),
                    magnitude: None,
                    unit: None,
                });
            }
            (None, Some(_)) => {
                roster_mismatch = true;
                exact_diffs.push(FieldDiff {
                    tick,
                    peer_a: peer_a.to_string(),
                    peer_b: peer_b.to_string(),
                    player_id: Some(pid),
                    field_path: format!("players.{pid:016x}.presence"),
                    value_a: "missing".to_string(),
                    value_b: "present".to_string(),
                    magnitude: None,
                    unit: None,
                });
            }
            (Some(pa), Some(pb)) => {
                if pa.color_index != pb.color_index {
                    color_mismatch = true;
                    exact_diffs.push(FieldDiff {
                        tick,
                        peer_a: peer_a.to_string(),
                        peer_b: peer_b.to_string(),
                        player_id: Some(pid),
                        field_path: format!("players.{pid:016x}.color_index"),
                        value_a: pa.color_index.to_string(),
                        value_b: pb.color_index.to_string(),
                        magnitude: None,
                        unit: None,
                    });
                }

                let pos_same = f32_exact_eq(pa.position[0], pb.position[0])
                    && f32_exact_eq(pa.position[1], pb.position[1])
                    && f32_exact_eq(pa.position[2], pb.position[2]);
                let pos_err = dist_xz_f64(pa.position, pb.position);
                if pos_err > max_pos_err_xz_m || (pos_err > 0.0 && worst_pos_player.is_none()) {
                    max_pos_err_xz_m = pos_err;
                    worst_pos_player = Some(pid);
                }
                if !pos_same {
                    exact_diffs.push(FieldDiff {
                        tick,
                        peer_a: peer_a.to_string(),
                        peer_b: peer_b.to_string(),
                        player_id: Some(pid),
                        field_path: format!("players.{pid:016x}.position"),
                        value_a: fmt_vec3(pa.position),
                        value_b: fmt_vec3(pb.position),
                        magnitude: Some(pos_err),
                        unit: Some("m".to_string()),
                    });
                }

                let vel_same = f32_exact_eq(pa.velocity[0], pb.velocity[0])
                    && f32_exact_eq(pa.velocity[1], pb.velocity[1])
                    && f32_exact_eq(pa.velocity[2], pb.velocity[2]);
                let vel_err = dist_xz_f64(pa.velocity, pb.velocity);
                if vel_err > max_vel_err_xz_mps || (vel_err > 0.0 && worst_vel_player.is_none()) {
                    max_vel_err_xz_mps = vel_err;
                    worst_vel_player = Some(pid);
                }
                if !vel_same {
                    exact_diffs.push(FieldDiff {
                        tick,
                        peer_a: peer_a.to_string(),
                        peer_b: peer_b.to_string(),
                        player_id: Some(pid),
                        field_path: format!("players.{pid:016x}.velocity"),
                        value_a: fmt_vec3(pa.velocity),
                        value_b: fmt_vec3(pb.velocity),
                        magnitude: Some(vel_err),
                        unit: Some("m/s".to_string()),
                    });
                }

                let yaw_err = wrap_angle(pa.yaw - pb.yaw).abs() as f64;
                if yaw_err > max_yaw_err_rad || (yaw_err > 0.0 && worst_yaw_player.is_none()) {
                    max_yaw_err_rad = yaw_err;
                    worst_yaw_player = Some(pid);
                }
                if !f32_exact_eq(pa.yaw, pb.yaw) {
                    exact_diffs.push(FieldDiff {
                        tick,
                        peer_a: peer_a.to_string(),
                        peer_b: peer_b.to_string(),
                        player_id: Some(pid),
                        field_path: format!("players.{pid:016x}.yaw"),
                        value_a: format!("{:?}", pa.yaw),
                        value_b: format!("{:?}", pb.yaw),
                        magnitude: Some(yaw_err),
                        unit: Some("rad".to_string()),
                    });
                }

                if pa.input != pb.input {
                    input_mismatches += 1;
                    exact_diffs.push(FieldDiff {
                        tick,
                        peer_a: peer_a.to_string(),
                        peer_b: peer_b.to_string(),
                        player_id: Some(pid),
                        field_path: format!("players.{pid:016x}.input"),
                        value_a: format!("{:?}", pa.input),
                        value_b: format!("{:?}", pb.input),
                        magnitude: None,
                        unit: None,
                    });
                }

                let target_same = match (pa.move_target, pb.move_target) {
                    (None, None) => true,
                    (Some(ta), Some(tb)) => f32_exact_eq(ta[0], tb[0]) && f32_exact_eq(ta[1], tb[1]),
                    _ => false,
                };
                if !target_same {
                    move_target_mismatches += 1;
                    let mag = match (pa.move_target, pb.move_target) {
                        (Some(ta), Some(tb)) => {
                            let dx = ta[0] as f64 - tb[0] as f64;
                            let dz = ta[1] as f64 - tb[1] as f64;
                            Some((dx * dx + dz * dz).sqrt())
                        }
                        _ => None,
                    };
                    exact_diffs.push(FieldDiff {
                        tick,
                        peer_a: peer_a.to_string(),
                        peer_b: peer_b.to_string(),
                        player_id: Some(pid),
                        field_path: format!("players.{pid:016x}.move_target"),
                        value_a: fmt_target(pa.move_target),
                        value_b: fmt_target(pb.move_target),
                        magnitude: mag,
                        unit: mag.map(|_| "m".to_string()),
                    });
                }
            }
            (None, None) => {}
        }
    }

    PairwiseSnapshotDiff {
        tick,
        peer_a: peer_a.to_string(),
        peer_b: peer_b.to_string(),
        exact_diffs,
        max_pos_err_xz_m,
        worst_pos_player,
        max_vel_err_xz_mps,
        worst_vel_player,
        max_yaw_err_rad,
        worst_yaw_player,
        roster_mismatch,
        color_mismatch,
        input_mismatches,
        move_target_mismatches,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sr2_protocol::MoveInput;
    use sr2_simulation::ArenaSim;

    #[test]
    fn positive_control_identical_history_has_zero_exact_diffs() {
        let mut a = ArenaSim::for_room(15, "pos-ctrl");
        let mut b = ArenaSim::for_room(15, "pos-ctrl");
        for sim in [&mut a, &mut b] {
            sim.spawn_player(11);
            sim.spawn_player(22);
            sim.set_player_input(
                11,
                MoveInput {
                    forward: 1,
                    strafe: -1,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
            );
            sim.set_move_target(22, 6.0, -4.0);
        }
        for _ in 0..40 {
            a.step();
            b.step();
            let diff = compare_snapshots(a.tick, "A", &a.to_snapshot(), "B", &b.to_snapshot());
            assert!(diff.is_bit_exact(), "unexpected diff at tick {}: {:?}", a.tick, diff.exact_diffs);
        }
    }

    #[test]
    fn negative_control_detects_exact_tick_field_and_unrounded_values() {
        let mut a = ArenaSim::for_room(15, "neg-ctrl");
        let mut b = ArenaSim::for_room(15, "neg-ctrl");
        for sim in [&mut a, &mut b] {
            sim.spawn_player(11);
            sim.spawn_player(22);
        }
        for _ in 0..10 {
            a.step();
            b.step();
        }
        let snap_a = a.to_snapshot();
        let mut snap_b = b.to_snapshot();
        // Inject a small sub-0.1m position diff (would be invisible in 0.1m rounded logs)
        snap_b.players[0].position[2] += 0.017;
        // And an input diff with identical coordinates
        snap_b.players[1].input.forward = 1;

        let diff = compare_snapshots(10, "A", &snap_a, "B", &snap_b);
        assert!(!diff.is_bit_exact());
        assert_eq!(diff.tick, 10);
        assert_eq!(diff.input_mismatches, 1);
        assert!(diff.max_pos_err_xz_m > 0.016 && diff.max_pos_err_xz_m < 0.018);
        assert!(diff.exact_diffs.iter().any(|d| d.field_path.ends_with(".position")));
        assert!(diff.exact_diffs.iter().any(|d| d.field_path.ends_with(".input")));
    }
}
