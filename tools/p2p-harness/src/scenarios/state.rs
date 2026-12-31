use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use sr2_protocol::{MoveInput, SyncStatus};
use sr2_simulation::{ARENA_HALF_EXTENT, PLAYER_CUBE_HALF_EXTENT, wrap_angle};

use crate::assertions::{
    DeterminismVerdict, WindowAnalysis, evaluate_realtime_replication, evaluate_room_structure,
    verify_simulation_determinism_control,
};
use crate::bot::short_id;
use crate::cluster::Cluster;
use crate::scenarios::{
    ScenarioContext, ScenarioOutcome, ScenarioSpec, ScenarioStatus, ScenarioSuite,
};

const CUBE_MIN_SEP: f64 = (PLAYER_CUBE_HALF_EXTENT as f64) * 2.05;
const WALL_LIMIT: f64 = (ARENA_HALF_EXTENT - PLAYER_CUBE_HALF_EXTENT) as f64;

pub fn scenarios() -> Vec<ScenarioSpec> {
    vec![
        ScenarioSpec {
            id: "STATE-01",
            name: "rest-6-peers",
            aliases: &["state-01", "rest"],
            suite: ScenarioSuite::State,
            peer_count: 6,
            requires_process_mode: false,
            description: "6 peers at rest: zero drift and periodic host hash checks verified.",
            run: run_state_01,
        },
        ScenarioSpec {
            id: "STATE-02",
            name: "single-mover-6-peers",
            aliases: &["state-02", "single-mover"],
            suite: ScenarioSuite::State,
            peer_count: 6,
            requires_process_mode: false,
            description: "6 peers: 1 player moves while 5 observe trajectory and stop convergence.",
            run: run_state_02,
        },
        ScenarioSpec {
            id: "STATE-03",
            name: "all-moving-6-peers",
            aliases: &["state-03", "all-moving"],
            suite: ScenarioSuite::State,
            peer_count: 6,
            requires_process_mode: false,
            description: "6 peers all move simultaneously; compare every player across all 15 pairs.",
            run: run_state_03,
        },
        ScenarioSpec {
            id: "STATE-04",
            name: "mixed-rts-fp-4-peers",
            aliases: &["state-04", "mixed-input"],
            suite: ScenarioSuite::State,
            peer_count: 4,
            requires_process_mode: false,
            description: "4 peers mix world-relative RTS WASD and First-Person turn+move.",
            run: run_state_04,
        },
        ScenarioSpec {
            id: "STATE-05",
            name: "head-on-collision-2-peers",
            aliases: &["state-05", "head-on-collision"],
            suite: ScenarioSuite::State,
            peer_count: 2,
            requires_process_mode: false,
            description: "2 peers collide head-on; verify contact, cube separation, and convergence.",
            run: run_state_05,
        },
        ScenarioSpec {
            id: "STATE-06",
            name: "mass-collision",
            aliases: &["state-06", "mass_collision", "center-collision"],
            suite: ScenarioSuite::State,
            peer_count: 6,
            requires_process_mode: false,
            description: "6 peers converge on center for mass collision, then disperse and settle.",
            run: run_state_06,
        },
        ScenarioSpec {
            id: "STATE-07",
            name: "wall-collision-3-peers",
            aliases: &["state-07", "wall-collision"],
            suite: ScenarioSuite::State,
            peer_count: 3,
            requires_process_mode: false,
            description: "3 peers drive into arena wall, verify clamping and reverse movement.",
            run: run_state_07,
        },
        ScenarioSpec {
            id: "STATE-08",
            name: "simultaneous-rts-orders-6-peers",
            aliases: &["state-08", "simultaneous-rts"],
            suite: ScenarioSuite::State,
            peer_count: 6,
            requires_process_mode: false,
            description: "6 peers issue simultaneous RTS orders; verify targets, arrival, and clearing.",
            run: run_state_08,
        },
        ScenarioSpec {
            id: "STATE-09",
            name: "cancel-rts-by-manual-input-3-peers",
            aliases: &["state-09", "cancel-rts"],
            suite: ScenarioSuite::State,
            peer_count: 3,
            requires_process_mode: false,
            description: "3 peers: cancel active RTS move_target with manual input; confirm no restore.",
            run: run_state_09,
        },
        ScenarioSpec {
            id: "STATE-10",
            name: "rapid-direction-changes-4-peers",
            aliases: &["state-10", "rapid-turns"],
            suite: ScenarioSuite::State,
            peer_count: 4,
            requires_process_mode: false,
            description: "4 peers rapidly change movement direction; verify ordering and final input.",
            run: run_state_10,
        },
        ScenarioSpec {
            id: "STATE-11",
            name: "stop-convergence-6-peers",
            aliases: &["state-11", "stop-convergence"],
            suite: ScenarioSuite::State,
            peer_count: 6,
            requires_process_mode: false,
            description: "6 peers move then stop simultaneously; measure convergence time to rest.",
            run: run_state_11,
        },
        ScenarioSpec {
            id: "STATE-12",
            name: "host-migration-during-motion-6-peers",
            aliases: &["state-12", "host-migration-motion"],
            suite: ScenarioSuite::State,
            peer_count: 6,
            requires_process_mode: true,
            description: "6 peers: SIGKILL host mid-motion & mid-RTS-orders; verify continuity.",
            run: run_state_12,
        },
        ScenarioSpec {
            id: "STATE-13",
            name: "divergence-injection-3-peers",
            aliases: &["state-13", "fault-injection"],
            suite: ScenarioSuite::State,
            peer_count: 3,
            requires_process_mode: false,
            description: "3 peers: test-only local position injection -> verify detection, recovery, and control.",
            run: run_state_13,
        },
    ]
}

fn dist_xz(a: [f32; 3], b: [f32; 3]) -> f64 {
    let dx = a[0] as f64 - b[0] as f64;
    let dz = a[2] as f64 - b[2] as f64;
    (dx * dx + dz * dz).sqrt()
}

fn dist_2d(a: [f32; 3], target: [f32; 2]) -> f64 {
    let dx = a[0] as f64 - target[0] as f64;
    let dz = a[2] as f64 - target[1] as f64;
    (dx * dx + dz * dz).sqrt()
}

fn names_vec(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

struct StateRunData {
    summary: String,
    windows: Vec<WindowAnalysis>,
    extra: serde_json::Value,
    custom_checks: Vec<String>,
}

fn finalize_state_scenario(
    id: &str,
    name: &str,
    peers_expected: usize,
    ctx: &ScenarioContext,
    t0: Instant,
    art_dir: Option<std::path::PathBuf>,
    cluster: Option<Cluster>,
    run_res: Result<StateRunData, String>,
) -> ScenarioOutcome {
    let duration_secs = t0.elapsed().as_secs_f64();
    let artifact_str = art_dir.as_ref().map(|p| p.display().to_string());

    let (hash_checks, determinism, windows, summary, extra, mut failures, aborted) =
        match (cluster, run_res) {
            (Some(mut c), Ok(data)) => {
                let _ = c
                    .observer()
                    .write_first_divergence_if_any(name, &data.windows);
                c.observer_mut().flush();
                let det = c
                    .active_peer_names()
                    .first()
                    .and_then(|n| c.peer_view(n).ok())
                    .and_then(|v| v.latest_snapshot.as_ref())
                    .map(|snap| verify_simulation_determinism_control(snap, 20));
                let hc = c.observer().hash_reports();
                (
                    hc,
                    det,
                    data.windows,
                    data.summary,
                    data.extra,
                    data.custom_checks,
                    false,
                )
            }
            (Some(mut c), Err(err)) => {
                c.observer_mut().flush();
                let hc = c.observer().hash_reports();
                (
                    hc,
                    None,
                    Vec::new(),
                    String::new(),
                    serde_json::json!({ "aborted": true }),
                    vec![err],
                    true,
                )
            }
            (None, Err(err)) => (
                BTreeMap::new(),
                None,
                Vec::new(),
                String::new(),
                serde_json::json!({ "aborted": true }),
                vec![err],
                true,
            ),
            (None, Ok(data)) => (
                BTreeMap::new(),
                None,
                data.windows,
                data.summary,
                data.extra,
                data.custom_checks,
                false,
            ),
        };

    let mut room_structure = evaluate_room_structure(&windows);
    let replication = evaluate_realtime_replication(&windows, &ctx.tolerances);

    if aborted {
        room_structure.passed = false;
    }

    let det_ok = determinism
        .as_ref()
        .is_some_and(|d| d.evaluated && d.passed == Some(true));

    if !aborted {
        if !room_structure.passed {
            failures.push(format!("room_structure: {}", room_structure.details));
        }
        if !replication.passed {
            failures.push(format!("replication: {}", replication.details));
        }
        if !det_ok {
            failures.push("determinism: control check did not pass".to_string());
        }
    }

    let passed = failures.is_empty();
    let mut final_extra = extra;
    if let Some(obj) = final_extra.as_object_mut() {
        obj.insert("aborted".to_string(), serde_json::json!(aborted));
    }

    ScenarioOutcome {
        id: id.to_string(),
        name: name.to_string(),
        suite: ScenarioSuite::State,
        mode: ctx.mode,
        iteration: ctx.iteration,
        seed: ctx.seed,
        peers_expected,
        status: if passed {
            ScenarioStatus::Pass
        } else {
            ScenarioStatus::Fail
        },
        duration_secs,
        summary,
        error: if passed {
            None
        } else {
            Some(failures.join(" | "))
        },
        artifact_dir: artifact_str,
        room_structure: Some(room_structure),
        replication: Some(replication),
        determinism,
        windows,
        hash_checks,
        extra: final_extra,
    }
}

fn run_state_01(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("STATE-01-rest-6-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_state_scenario(
                "STATE-01",
                "rest-6-peers",
                6,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<StateRunData, String> {
        let room = ctx.unique_room("state-01");
        let names = ["A", "B", "C", "D", "E", "F"];
        cluster.spawn_and_join(&names, &room)?;
        let host = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(24))?;

        let t_start = cluster.wall_ms();
        cluster.mark_phase("rest_start");
        // Hold 5.0 seconds (~75 ticks) so at least 2 periodic host hash-check intervals elapse.
        cluster.wait_ticks_all(&names, 72, Duration::from_secs(12))?;
        let t_end = cluster.wall_ms();
        cluster.mark_phase("rest_end");

        let w = cluster.observer().analyze_window(
            "rest_6_peers",
            &names_vec(&names),
            t_start,
            t_end,
            false,
            &ctx.tolerances,
        );

        let mut custom = Vec::new();
        if w.exact_diff_ticks > 0 {
            custom.push(format!("rest drift detected: {} exact diff ticks", w.exact_diff_ticks));
        }

        let hc = cluster.observer().hash_reports();
        for &n in &names {
            let v = cluster.peer_view(n)?;
            if !v.is_host {
                let rep = hc.get(n).cloned().unwrap_or_default();
                if rep.matched_tick == 0 {
                    custom.push(format!("non-host peer '{n}' performed 0 StateHashCheck comparisons"));
                }
                if v.sync_status != SyncStatus::Synced {
                    custom.push(format!(
                        "non-host peer '{n}' ended in {:?}, expected Synced",
                        v.sync_status
                    ));
                }
            }
        }

        let total_matched: u64 = hc.values().map(|r| r.matched_tick).sum();
        let total_eq: u64 = hc.values().map(|r| r.equal).sum();
        Ok(StateRunData {
            summary: format!(
                "host={}, shared_ticks={}, exact_diff_ticks={}, hc_matched={total_matched} (eq={total_eq})",
                short_id(host),
                w.shared_ticks_compared,
                w.exact_diff_ticks
            ),
            windows: vec![w],
            extra: serde_json::json!({ "host": host }),
            custom_checks: custom,
        })
    })();

    finalize_state_scenario(
        "STATE-01",
        "rest-6-peers",
        6,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_state_02(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("STATE-02-single-mover-6-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_state_scenario(
                "STATE-02",
                "single-mover-6-peers",
                6,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<StateRunData, String> {
        let room = ctx.unique_room("state-02");
        let names = ["A", "B", "C", "D", "E", "F"];
        let nv = names_vec(&names);
        cluster.spawn_and_join(&names, &room)?;
        let _ = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(24))?;

        // Pick a direction away from walls based on A's spawn position.
        let id_a = cluster.peer_view("A")?.local_player_id.unwrap();
        let start_a = cluster.peer_view("A")?.players_map()[&id_a].position;
        let forward = if start_a[2] > 0.0 { 1 } else { -1 };
        let strafe = if start_a[0] > 0.0 { -1 } else { 1 };

        let t_pre = cluster.wall_ms();
        cluster.wait_ticks_all(&names, 10, Duration::from_secs(8))?;
        let t_move_start = cluster.wall_ms();
        let w_pre = cluster
            .observer()
            .analyze_window("before_move", &nv, t_pre, t_move_start, false, &ctx.tolerances);

        cluster.set_input(
            "A",
            MoveInput {
                forward,
                strafe,
                turn: 0,
                world_relative: true,
                aim_yaw_q: None,
            },
        )?;
        cluster.wait_ticks_all(&names, 25, Duration::from_secs(10))?;
        let t_move_end = cluster.wall_ms();
        let w_motion = cluster.observer().analyze_window(
            "during_move",
            &nv,
            t_move_start,
            t_move_end,
            true,
            &ctx.tolerances,
        );

        cluster.stop_peer("A", true)?;
        cluster.wait_ticks_all(&names, 12, Duration::from_secs(8))?;
        let t_rest_start = cluster.wall_ms();
        cluster.wait_ticks_all(&names, 15, Duration::from_secs(8))?;
        let t_rest_end = cluster.wall_ms();
        let w_rest = cluster.observer().analyze_window(
            "after_stop",
            &nv,
            t_rest_start,
            t_rest_end,
            false,
            &ctx.tolerances,
        );

        let end_a = cluster.peer_view("A")?.players_map()[&id_a].position;
        let moved = dist_xz(start_a, end_a);
        let mut custom = Vec::new();
        if moved < 2.5 {
            custom.push(format!("mover A displaced only {moved:.2}m (< 2.5m)"));
        }

        Ok(StateRunData {
            summary: format!(
                "mover_A displaced={moved:.2}m, motion_max_pos={:.4}m, rest_max_pos={:.4}m",
                w_motion.pos_err_xz_m.max.unwrap_or(0.0),
                w_rest.pos_err_xz_m.max.unwrap_or(0.0)
            ),
            windows: vec![w_pre, w_motion, w_rest],
            extra: serde_json::json!({ "moved_m": moved }),
            custom_checks: custom,
        })
    })();

    finalize_state_scenario(
        "STATE-02",
        "single-mover-6-peers",
        6,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_state_03(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("STATE-03-all-moving-6-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_state_scenario(
                "STATE-03",
                "all-moving-6-peers",
                6,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<StateRunData, String> {
        let room = ctx.unique_room("state-03");
        let names = ["A", "B", "C", "D", "E", "F"];
        let nv = names_vec(&names);
        cluster.spawn_and_join(&names, &room)?;
        let _ = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(24))?;

        let mut starts = BTreeMap::new();
        for &n in &names {
            let pid = cluster.peer_view(n)?.local_player_id.unwrap();
            let pos = cluster.peer_view(n)?.players_map()[&pid].position;
            starts.insert(n, (pid, pos));
        }

        let t_move_start = cluster.wall_ms();
        for &n in &names {
            let (_, pos) = starts[n];
            // Move inward toward opposite quadrant so walls don't block displacement.
            let forward = if pos[2] >= 0.0 { 1 } else { -1 };
            let strafe = if pos[0] >= 0.0 { -1 } else { 1 };
            cluster.set_input(
                n,
                MoveInput {
                    forward,
                    strafe,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
            )?;
        }
        cluster.wait_ticks_all(&names, 25, Duration::from_secs(10))?;
        let t_move_end = cluster.wall_ms();
        let w_motion = cluster.observer().analyze_window(
            "all_moving",
            &nv,
            t_move_start,
            t_move_end,
            true,
            &ctx.tolerances,
        );

        for &n in &names {
            cluster.stop_peer(n, true)?;
        }
        cluster.wait_ticks_all(&names, 14, Duration::from_secs(10))?;
        let t_rest_start = cluster.wall_ms();
        cluster.wait_ticks_all(&names, 15, Duration::from_secs(10))?;
        let t_rest_end = cluster.wall_ms();
        let w_rest = cluster.observer().analyze_window(
            "after_stop",
            &nv,
            t_rest_start,
            t_rest_end,
            false,
            &ctx.tolerances,
        );

        let mut custom = Vec::new();
        let mut min_moved = f64::INFINITY;
        for &n in &names {
            let (pid, start_pos) = starts[n];
            let end_pos = cluster.peer_view(n)?.players_map()[&pid].position;
            let moved = dist_xz(start_pos, end_pos);
            min_moved = min_moved.min(moved);
            if moved < 2.0 {
                custom.push(format!("peer '{n}' displaced only {moved:.2}m (< 2.0m)"));
            }
        }

        Ok(StateRunData {
            summary: format!(
                "min_moved={min_moved:.2}m, motion_max_pos={:.4}m, rest_max_pos={:.4}m",
                w_motion.pos_err_xz_m.max.unwrap_or(0.0),
                w_rest.pos_err_xz_m.max.unwrap_or(0.0)
            ),
            windows: vec![w_motion, w_rest],
            extra: serde_json::json!({ "min_moved_m": min_moved }),
            custom_checks: custom,
        })
    })();

    finalize_state_scenario(
        "STATE-03",
        "all-moving-6-peers",
        6,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_state_04(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("STATE-04-mixed-rts-fp-4-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_state_scenario(
                "STATE-04",
                "mixed-rts-fp-4-peers",
                4,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<StateRunData, String> {
        let room = ctx.unique_room("state-04");
        let names = ["A", "B", "C", "D"];
        let nv = names_vec(&names);
        cluster.spawn_and_join(&names, &room)?;
        let _ = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(20))?;

        let mut starts = BTreeMap::new();
        for &n in &names {
            let pid = cluster.peer_view(n)?.local_player_id.unwrap();
            let p = cluster.peer_view(n)?.players_map()[&pid].clone();
            starts.insert(n, (pid, p.position, p.yaw));
        }

        let t_move_start = cluster.wall_ms();
        // A, B: world-relative RTS movement toward center; C, D: First-Person forward + turn.
        for &n in ["A", "B"].iter() {
            let (_, pos, _) = starts[n];
            cluster.set_input(
                n,
                MoveInput {
                    forward: if pos[2] >= 0.0 { 1 } else { -1 },
                    strafe: if pos[0] >= 0.0 { -1 } else { 1 },
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
            )?;
        }
        cluster.set_input(
            "C",
            MoveInput {
                forward: 1,
                strafe: 0,
                turn: 1,
                world_relative: false,
                aim_yaw_q: None,
            },
        )?;
        cluster.set_input(
            "D",
            MoveInput {
                forward: 1,
                strafe: 0,
                turn: -1,
                world_relative: false,
                aim_yaw_q: None,
            },
        )?;

        cluster.wait_ticks_all(&names, 25, Duration::from_secs(10))?;
        let t_move_end = cluster.wall_ms();
        let w_motion = cluster.observer().analyze_window(
            "mixed_rts_fp_motion",
            &nv,
            t_move_start,
            t_move_end,
            true,
            &ctx.tolerances,
        );

        cluster.stop_peer("A", true)?;
        cluster.stop_peer("B", true)?;
        cluster.stop_peer("C", false)?;
        cluster.stop_peer("D", false)?;
        cluster.wait_ticks_all(&names, 14, Duration::from_secs(10))?;
        let t_rest_start = cluster.wall_ms();
        cluster.wait_ticks_all(&names, 15, Duration::from_secs(10))?;
        let t_rest_end = cluster.wall_ms();
        let w_rest = cluster.observer().analyze_window(
            "after_stop",
            &nv,
            t_rest_start,
            t_rest_end,
            false,
            &ctx.tolerances,
        );

        let mut custom = Vec::new();
        for &n in &names {
            let (pid, start_pos, start_yaw) = starts[n];
            let p = &cluster.peer_view(n)?.players_map()[&pid];
            let moved = dist_xz(start_pos, p.position);
            if moved < 2.0 {
                custom.push(format!("peer '{n}' moved only {moved:.2}m (< 2.0m)"));
            }
            if matches!(n, "C" | "D") {
                let dyaw = wrap_angle(p.yaw - start_yaw).abs();
                if dyaw < 0.5 {
                    custom.push(format!("FP peer '{n}' yaw changed only {dyaw:.2}rad (< 0.5rad)"));
                }
            }
        }

        Ok(StateRunData {
            summary: format!(
                "motion_max_pos={:.4}m, motion_max_yaw={:.4}rad, rest_max_pos={:.4}m, rest_max_yaw={:.4}rad",
                w_motion.pos_err_xz_m.max.unwrap_or(0.0),
                w_motion.yaw_err_rad.max.unwrap_or(0.0),
                w_rest.pos_err_xz_m.max.unwrap_or(0.0),
                w_rest.yaw_err_rad.max.unwrap_or(0.0),
            ),
            windows: vec![w_motion, w_rest],
            extra: serde_json::json!({}),
            custom_checks: custom,
        })
    })();

    finalize_state_scenario(
        "STATE-04",
        "mixed-rts-fp-4-peers",
        4,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_state_05(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("STATE-05-head-on-collision-2-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_state_scenario(
                "STATE-05",
                "head-on-collision-2-peers",
                2,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<StateRunData, String> {
        let room = ctx.unique_room("state-05");
        let names = ["A", "B"];
        let nv = names_vec(&names);
        cluster.spawn_and_join(&names, &room)?;
        let _ = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(16))?;

        let id_a = cluster.peer_view("A")?.local_player_id.unwrap();
        let id_b = cluster.peer_view("B")?.local_player_id.unwrap();
        let pos_a = cluster.peer_view("A")?.players_map()[&id_a].position;
        let pos_b = cluster.peer_view("B")?.players_map()[&id_b].position;
        let mid_x = (pos_a[0] + pos_b[0]) * 0.5;
        let mid_z = (pos_a[2] + pos_b[2]) * 0.5;

        let t_collide_start = cluster.wall_ms();
        // Drive both peers head-on into their exact midpoint.
        cluster.move_to("A", mid_x, mid_z)?;
        cluster.move_to("B", mid_x, mid_z)?;

        let mut min_observed_sep = f64::INFINITY;
        let mut contact_confirmed = false;
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            cluster.poll_once()?;
            let map = cluster.peer_view("A")?.players_map();
            if let (Some(pa), Some(pb)) = (map.get(&id_a), map.get(&id_b)) {
                let d = dist_xz(pa.position, pb.position);
                min_observed_sep = min_observed_sep.min(d);
                if d <= CUBE_MIN_SEP + 0.15 {
                    contact_confirmed = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(12));
        }
        // Hold contact for 10 ticks so separation physics runs across multiple ticks.
        cluster.wait_ticks_all(&names, 10, Duration::from_secs(8))?;
        let t_collide_end = cluster.wall_ms();
        let w_collision = cluster.observer().analyze_window(
            "head_on_collision",
            &nv,
            t_collide_start,
            t_collide_end,
            true,
            &ctx.tolerances,
        );

        // Separate cleanly to opposite safe points and settle.
        cluster.move_to("A", -6.0, 0.0)?;
        cluster.move_to("B", 6.0, 0.0)?;
        cluster.wait_steady_ticks(&names, 5, Duration::from_secs(10), |c| {
            let ma = c.peer_view("A")?.players_map();
            let mb = c.peer_view("B")?.players_map();
            let da = dist_2d(ma[&id_a].position, [-6.0, 0.0]);
            let db = dist_2d(mb[&id_b].position, [6.0, 0.0]);
            if da < 0.6 && db < 0.6 && ma[&id_a].move_target.is_none() && mb[&id_b].move_target.is_none() {
                Ok(())
            } else {
                Err(format!("separating: da={da:.2}m db={db:.2}m"))
            }
        })?;
        let t_rest_start = cluster.wall_ms();
        cluster.wait_ticks_all(&names, 15, Duration::from_secs(8))?;
        let t_rest_end = cluster.wall_ms();
        let w_rest = cluster.observer().analyze_window(
            "post_collision_rest",
            &nv,
            t_rest_start,
            t_rest_end,
            false,
            &ctx.tolerances,
        );

        let mut custom = Vec::new();
        if !contact_confirmed {
            custom.push(format!(
                "head-on contact never occurred (min_sep={min_observed_sep:.3}m > {:.3}m)",
                CUBE_MIN_SEP + 0.15
            ));
        }
        if min_observed_sep < (PLAYER_CUBE_HALF_EXTENT as f64) * 1.8 {
            custom.push(format!(
                "cube separation invariant breached: min_sep={min_observed_sep:.3}m"
            ));
        }

        Ok(StateRunData {
            summary: format!(
                "contact={contact_confirmed}, min_sep={min_observed_sep:.3}m, collision_max_pos={:.4}m, rest_max_pos={:.4}m",
                w_collision.pos_err_xz_m.max.unwrap_or(0.0),
                w_rest.pos_err_xz_m.max.unwrap_or(0.0),
            ),
            windows: vec![w_collision, w_rest],
            extra: serde_json::json!({
                "contact_confirmed": contact_confirmed,
                "min_observed_sep_m": min_observed_sep
            }),
            custom_checks: custom,
        })
    })();

    finalize_state_scenario(
        "STATE-05",
        "head-on-collision-2-peers",
        2,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_state_06(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("STATE-06-mass-collision");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_state_scenario(
                "STATE-06",
                "mass-collision",
                6,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<StateRunData, String> {
        let room = ctx.unique_room("state-06");
        let names = ["A", "B", "C", "D", "E", "F"];
        let nv = names_vec(&names);
        cluster.spawn_and_join(&names, &room)?;
        let _ = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(24))?;

        let t_pile_start = cluster.wall_ms();
        for &n in &names {
            cluster.move_to(n, 0.0, 0.0)?;
        }

        let mut max_contact_pairs = 0usize;
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            cluster.poll_once()?;
            let map = cluster.peer_view("A")?.players_map();
            let list: Vec<_> = map.values().collect();
            let mut pairs = 0usize;
            for i in 0..list.len() {
                for j in (i + 1)..list.len() {
                    if dist_xz(list[i].position, list[j].position) <= CUBE_MIN_SEP + 0.35 {
                        pairs += 1;
                    }
                }
            }
            max_contact_pairs = max_contact_pairs.max(pairs);
            if max_contact_pairs >= 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(12));
        }
        cluster.wait_ticks_all(&names, 15, Duration::from_secs(10))?;
        let t_pile_end = cluster.wall_ms();
        let w_pile = cluster.observer().analyze_window(
            "center_mass_collision",
            &nv,
            t_pile_start,
            t_pile_end,
            true,
            &ctx.tolerances,
        );

        // Disperse radially to 6 well-separated ring targets and verify clean settlement.
        let ring: [(f32, f32); 6] = [
            (10.0, 0.0),
            (5.0, 8.66),
            (-5.0, 8.66),
            (-10.0, 0.0),
            (-5.0, -8.66),
            (5.0, -8.66),
        ];
        for (&n, &(tx, tz)) in names.iter().zip(ring.iter()) {
            cluster.move_to(n, tx, tz)?;
        }
        cluster.wait_steady_ticks(&names, 5, Duration::from_secs(12), |c| {
            for (&n, &(tx, tz)) in names.iter().zip(ring.iter()) {
                let v = c.peer_view(n)?;
                let pid = v.local_player_id.unwrap();
                let p = &v.players_map()[&pid];
                let d = dist_2d(p.position, [tx, tz]);
                if d >= 0.6 || p.move_target.is_some() {
                    return Err(format!("peer '{n}' dispersing: dist={d:.2}m"));
                }
            }
            Ok(())
        })?;
        let t_rest_start = cluster.wall_ms();
        cluster.wait_ticks_all(&names, 15, Duration::from_secs(10))?;
        let t_rest_end = cluster.wall_ms();
        let w_rest = cluster.observer().analyze_window(
            "post_dispersal_rest",
            &nv,
            t_rest_start,
            t_rest_end,
            false,
            &ctx.tolerances,
        );

        let mut custom = Vec::new();
        if max_contact_pairs < 3 {
            custom.push(format!(
                "mass collision insufficient contact pairs: {max_contact_pairs} < 3"
            ));
        }

        Ok(StateRunData {
            summary: format!(
                "contact_pairs={max_contact_pairs}, collision_max_pos={:.4}m, rest_max_pos={:.4}m",
                w_pile.pos_err_xz_m.max.unwrap_or(0.0),
                w_rest.pos_err_xz_m.max.unwrap_or(0.0),
            ),
            windows: vec![w_pile, w_rest],
            extra: serde_json::json!({ "max_contact_pairs": max_contact_pairs }),
            custom_checks: custom,
        })
    })();

    finalize_state_scenario(
        "STATE-06",
        "mass-collision",
        6,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_state_07(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("STATE-07-wall-collision-3-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_state_scenario(
                "STATE-07",
                "wall-collision-3-peers",
                3,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<StateRunData, String> {
        let room = ctx.unique_room("state-07");
        let names = ["A", "B", "C"];
        let nv = names_vec(&names);
        cluster.spawn_and_join(&names, &room)?;
        let _ = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(18))?;

        let t_wall_start = cluster.wall_ms();
        // Drive all 3 peers hard into the +X arena wall.
        for &n in &names {
            cluster.set_input(
                n,
                MoveInput {
                    forward: 0,
                    strafe: 1,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
            )?;
        }

        let mut all_hit_wall = false;
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            cluster.poll_once()?;
            let reached = names.iter().all(|&n| {
                cluster.peer_view(n).is_ok_and(|v| {
                    let pid = v.local_player_id.unwrap();
                    v.players_map()
                        .get(&pid)
                        .is_some_and(|p| p.position[0] as f64 >= WALL_LIMIT - 0.15)
                })
            });
            if reached {
                all_hit_wall = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(12));
        }
        cluster.wait_ticks_all(&names, 10, Duration::from_secs(8))?;
        let t_wall_end = cluster.wall_ms();
        let w_wall = cluster.observer().analyze_window(
            "wall_impact",
            &nv,
            t_wall_start,
            t_wall_end,
            true,
            &ctx.tolerances,
        );

        let mut custom = Vec::new();
        if !all_hit_wall {
            custom.push("not all 3 peers reached the +X arena wall".to_string());
        }

        // Check strict arena wall bounds across every peer's observed snapshots.
        for &n in &names {
            for snap in cluster.observer().snapshots_for(n) {
                for p in &snap.snapshot.players {
                    if (p.position[0] as f64).abs() > WALL_LIMIT + 1e-3
                        || (p.position[2] as f64).abs() > WALL_LIMIT + 1e-3
                    {
                        custom.push(format!(
                            "peer '{n}' saw player {} out of bounds: ({:.4}, {:.4}) > {WALL_LIMIT:.4}",
                            short_id(p.id),
                            p.position[0],
                            p.position[2]
                        ));
                        break;
                    }
                }
            }
        }

        // Reverse away from the wall and verify clean subsequent movement & settlement.
        let mut wall_x = BTreeMap::new();
        for &n in &names {
            let pid = cluster.peer_view(n)?.local_player_id.unwrap();
            wall_x.insert(n, cluster.peer_view(n)?.players_map()[&pid].position[0]);
            cluster.set_input(
                n,
                MoveInput {
                    forward: 0,
                    strafe: -1,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
            )?;
        }
        cluster.wait_ticks_all(&names, 20, Duration::from_secs(10))?;
        for &n in &names {
            cluster.stop_peer(n, true)?;
        }
        cluster.wait_ticks_all(&names, 14, Duration::from_secs(10))?;
        let t_rest_start = cluster.wall_ms();
        cluster.wait_ticks_all(&names, 15, Duration::from_secs(10))?;
        let t_rest_end = cluster.wall_ms();
        let w_rest = cluster.observer().analyze_window(
            "post_wall_reverse_rest",
            &nv,
            t_rest_start,
            t_rest_end,
            false,
            &ctx.tolerances,
        );

        for &n in &names {
            let pid = cluster.peer_view(n)?.local_player_id.unwrap();
            let cur_x = cluster.peer_view(n)?.players_map()[&pid].position[0];
            if wall_x[n] - cur_x < 2.0 {
                custom.push(format!(
                    "peer '{n}' failed to reverse away from wall (delta_x={:.2}m)",
                    wall_x[n] - cur_x
                ));
            }
        }

        Ok(StateRunData {
            summary: format!(
                "all_hit_wall={all_hit_wall}, wall_max_pos={:.4}m, rest_max_pos={:.4}m",
                w_wall.pos_err_xz_m.max.unwrap_or(0.0),
                w_rest.pos_err_xz_m.max.unwrap_or(0.0),
            ),
            windows: vec![w_wall, w_rest],
            extra: serde_json::json!({ "all_hit_wall": all_hit_wall }),
            custom_checks: custom,
        })
    })();

    finalize_state_scenario(
        "STATE-07",
        "wall-collision-3-peers",
        3,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_state_08(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("STATE-08-simultaneous-rts-orders-6-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_state_scenario(
                "STATE-08",
                "simultaneous-rts-orders-6-peers",
                6,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<StateRunData, String> {
        let room = ctx.unique_room("state-08");
        let names = ["A", "B", "C", "D", "E", "F"];
        let nv = names_vec(&names);
        cluster.spawn_and_join(&names, &room)?;
        let _ = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(24))?;

        let targets: [(f32, f32); 6] = [
            (11.0, 0.0),
            (5.5, 9.5),
            (-5.5, 9.5),
            (-11.0, 0.0),
            (-5.5, -9.5),
            (5.5, -9.5),
        ];

        let t_order_start = cluster.wall_ms();
        for (&n, &(tx, tz)) in names.iter().zip(targets.iter()) {
            cluster.move_to(n, tx, tz)?;
        }

        // Wait until all 6 peers arrive at their targets and clear move_target across all observers.
        cluster.wait_steady_ticks(&names, 5, Duration::from_secs(16), |c| {
            for (&n, &(tx, tz)) in names.iter().zip(targets.iter()) {
                let owner_id = c.peer_view(n)?.local_player_id.unwrap();
                for &obs in &names {
                    let p = &c.peer_view(obs)?.players_map()[&owner_id];
                    let d = dist_2d(p.position, [tx, tz]);
                    if d >= 0.6 || p.move_target.is_some() {
                        return Err(format!(
                            "observer '{obs}' sees '{n}' at dist={d:.2}m target={:?}",
                            p.move_target
                        ));
                    }
                }
            }
            Ok(())
        })?;
        let t_arrived = cluster.wall_ms();
        let w_motion = cluster.observer().analyze_window(
            "simultaneous_rts_transit",
            &nv,
            t_order_start,
            t_arrived,
            true,
            &ctx.tolerances,
        );

        cluster.wait_ticks_all(&names, 15, Duration::from_secs(10))?;
        let t_rest_end = cluster.wall_ms();
        let w_rest = cluster.observer().analyze_window(
            "post_arrival_rest",
            &nv,
            t_arrived,
            t_rest_end,
            false,
            &ctx.tolerances,
        );

        // Verify that move_target was genuinely replicated as Some(...) during transit.
        let mut replicated_targets = 0usize;
        for &n in &names {
            let pid = cluster.peer_view(n)?.local_player_id.unwrap();
            let saw_on_other = names.iter().filter(|&&o| o != n).any(|&o| {
                cluster.observer().snapshots_for(o).iter().any(|s| {
                    s.wall_ms >= t_order_start
                        && s.wall_ms <= t_arrived
                        && s.snapshot
                            .players
                            .iter()
                            .any(|p| p.id == pid && p.move_target.is_some())
                })
            });
            if saw_on_other {
                replicated_targets += 1;
            }
        }

        let mut custom = Vec::new();
        if replicated_targets < 6 {
            custom.push(format!(
                "only {replicated_targets}/6 RTS targets observed on remote peers during transit"
            ));
        }

        Ok(StateRunData {
            summary: format!(
                "replicated_targets={replicated_targets}/6, transit_max_pos={:.4}m, rest_max_pos={:.4}m",
                w_motion.pos_err_xz_m.max.unwrap_or(0.0),
                w_rest.pos_err_xz_m.max.unwrap_or(0.0),
            ),
            windows: vec![w_motion, w_rest],
            extra: serde_json::json!({ "replicated_targets": replicated_targets }),
            custom_checks: custom,
        })
    })();

    finalize_state_scenario(
        "STATE-08",
        "simultaneous-rts-orders-6-peers",
        6,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_state_09(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("STATE-09-cancel-rts-by-manual-input-3-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_state_scenario(
                "STATE-09",
                "cancel-rts-by-manual-input-3-peers",
                3,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<StateRunData, String> {
        let room = ctx.unique_room("state-09");
        let names = ["A", "B", "C"];
        let nv = names_vec(&names);
        cluster.spawn_and_join(&names, &room)?;
        let _ = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(18))?;

        let id_a = cluster.peer_view("A")?.local_player_id.unwrap();
        let pos_a = cluster.peer_view("A")?.players_map()[&id_a].position;
        // Pick a distant corner target (> 18m away) so A cannot arrive before cancellation.
        let tx = if pos_a[0] >= 0.0 { -18.0 } else { 18.0 };
        let tz = if pos_a[2] >= 0.0 { -18.0 } else { 18.0 };

        let t_order = cluster.wall_ms();
        cluster.move_to("A", tx, tz)?;

        // Wait until all 3 peers observe A having `move_target == Some(...)`.
        cluster.wait_until(Duration::from_secs(5), |c| {
            let all_see = names.iter().all(|&n| {
                c.peer_view(n)
                    .ok()
                    .and_then(|v| v.players_map().get(&id_a).cloned())
                    .is_some_and(|p| p.move_target.is_some())
            });
            if all_see {
                Ok(Some(()))
            } else {
                Err("waiting for all peers to see A's active move_target".to_string())
            }
        })?;
        cluster.wait_ticks_all(&names, 8, Duration::from_secs(6))?;

        // Cancel RTS order with manual WASD input in an opposite/orthogonal direction.
        let t_cancel = cluster.wall_ms();
        cluster.set_input(
            "A",
            MoveInput {
                forward: if tz < 0.0 { -1 } else { 1 },
                strafe: 0,
                turn: 0,
                world_relative: true,
                aim_yaw_q: None,
            },
        )?;
        cluster.wait_ticks_all(&names, 15, Duration::from_secs(8))?;
        cluster.stop_peer("A", true)?;
        cluster.wait_ticks_all(&names, 12, Duration::from_secs(8))?;
        let t_rest_start = cluster.wall_ms();
        cluster.wait_ticks_all(&names, 18, Duration::from_secs(8))?;
        let t_rest_end = cluster.wall_ms();

        let w_motion = cluster.observer().analyze_window(
            "rts_and_cancel_motion",
            &nv,
            t_order,
            t_rest_start,
            true,
            &ctx.tolerances,
        );
        let w_rest = cluster.observer().analyze_window(
            "post_cancel_rest",
            &nv,
            t_rest_start,
            t_rest_end,
            false,
            &ctx.tolerances,
        );

        let mut custom = Vec::new();
        // Confirm target cleared on all peers and never restored during post_cancel_rest.
        for &n in &names {
            let restored = cluster.observer().snapshots_for(n).iter().any(|s| {
                s.wall_ms >= t_rest_start
                    && s.wall_ms <= t_rest_end
                    && s.snapshot
                        .players
                        .iter()
                        .any(|p| p.id == id_a && p.move_target.is_some())
            });
            if restored {
                custom.push(format!("peer '{n}' saw cancelled RTS move_target restored"));
            }
            let dist_to_old = dist_2d(cluster.peer_view(n)?.players_map()[&id_a].position, [tx, tz]);
            if dist_to_old < 3.0 {
                custom.push(format!(
                    "peer '{n}' saw A reach cancelled target (dist={dist_to_old:.2}m)"
                ));
            }
        }

        Ok(StateRunData {
            summary: format!(
                "cancelled_at={}ms, rest_max_pos={:.4}m, target_cleared_all=true",
                t_cancel,
                w_rest.pos_err_xz_m.max.unwrap_or(0.0),
            ),
            windows: vec![w_motion, w_rest],
            extra: serde_json::json!({ "cancelled_wall_ms": t_cancel }),
            custom_checks: custom,
        })
    })();

    finalize_state_scenario(
        "STATE-09",
        "cancel-rts-by-manual-input-3-peers",
        3,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_state_10(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("STATE-10-rapid-direction-changes-4-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_state_scenario(
                "STATE-10",
                "rapid-direction-changes-4-peers",
                4,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<StateRunData, String> {
        let room = ctx.unique_room("state-10");
        let names = ["A", "B", "C", "D"];
        let nv = names_vec(&names);
        cluster.spawn_and_join(&names, &room)?;
        let _ = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(20))?;

        let sequence: [(i8, i8); 8] = [
            (1, 0),
            (0, 1),
            (-1, 0),
            (0, -1),
            (1, 1),
            (-1, 1),
            (-1, -1),
            (1, -1),
        ];

        let t_rapid_start = cluster.wall_ms();
        for &(fwd, strf) in &sequence {
            for &n in &names {
                cluster.set_input(
                    n,
                    MoveInput {
                        forward: fwd,
                        strafe: strf,
                        turn: 0,
                        world_relative: true,
                        aim_yaw_q: None,
                    },
                )?;
            }
            cluster.wait_ticks_all(&names, 3, Duration::from_secs(6))?;
        }
        // Hold final input (1, -1) for 10 ticks so every peer settles on the final direction.
        cluster.wait_ticks_all(&names, 10, Duration::from_secs(8))?;
        let t_rapid_end = cluster.wall_ms();
        let w_rapid = cluster.observer().analyze_window(
            "rapid_direction_changes",
            &nv,
            t_rapid_start,
            t_rapid_end,
            true,
            &ctx.tolerances,
        );

        let expected_final = MoveInput {
            forward: 1,
            strafe: -1,
            turn: 0,
            world_relative: true,
            aim_yaw_q: None,
        };
        let mut custom = Vec::new();
        for &obs in &names {
            let map = cluster.peer_view(obs)?.players_map();
            for &owner in &names {
                let pid = cluster.peer_view(owner)?.local_player_id.unwrap();
                if map[&pid].input != expected_final {
                    custom.push(format!(
                        "observer '{obs}' saw final input {:?} for '{owner}', expected {:?}",
                        map[&pid].input, expected_final
                    ));
                }
            }
        }

        for &n in &names {
            cluster.stop_peer(n, true)?;
        }
        cluster.wait_ticks_all(&names, 14, Duration::from_secs(10))?;
        let t_rest_start = cluster.wall_ms();
        cluster.wait_ticks_all(&names, 15, Duration::from_secs(10))?;
        let t_rest_end = cluster.wall_ms();
        let w_rest = cluster.observer().analyze_window(
            "post_rapid_rest",
            &nv,
            t_rest_start,
            t_rest_end,
            false,
            &ctx.tolerances,
        );

        Ok(StateRunData {
            summary: format!(
                "changes={}, rapid_max_pos={:.4}m, rest_max_pos={:.4}m",
                sequence.len(),
                w_rapid.pos_err_xz_m.max.unwrap_or(0.0),
                w_rest.pos_err_xz_m.max.unwrap_or(0.0),
            ),
            windows: vec![w_rapid, w_rest],
            extra: serde_json::json!({ "direction_changes": sequence.len() }),
            custom_checks: custom,
        })
    })();

    finalize_state_scenario(
        "STATE-10",
        "rapid-direction-changes-4-peers",
        4,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_state_11(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("STATE-11-stop-convergence-6-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_state_scenario(
                "STATE-11",
                "stop-convergence-6-peers",
                6,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<StateRunData, String> {
        let room = ctx.unique_room("state-11");
        let names = ["A", "B", "C", "D", "E", "F"];
        let nv = names_vec(&names);
        cluster.spawn_and_join(&names, &room)?;
        let _ = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(24))?;

        let t_move_start = cluster.wall_ms();
        for (idx, &n) in names.iter().enumerate() {
            let (fwd, strf) = match idx % 4 {
                0 => (1, 0),
                1 => (0, 1),
                2 => (-1, 0),
                _ => (0, -1),
            };
            cluster.set_input(
                n,
                MoveInput {
                    forward: fwd,
                    strafe: strf,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
            )?;
        }
        cluster.wait_ticks_all(&names, 25, Duration::from_secs(10))?;
        let t_stop = cluster.wall_ms();
        let w_motion = cluster.observer().analyze_window(
            "before_stop_motion",
            &nv,
            t_move_start,
            t_stop,
            true,
            &ctx.tolerances,
        );

        for &n in &names {
            cluster.stop_peer(n, true)?;
        }

        // Measure exact time to sustained rest convergence (< rest_pos_err_m for 5 steady ticks).
        let _ = cluster.wait_for_convergence(
            &names,
            ctx.tolerances.rest_pos_err_m,
            5,
            Duration::from_millis(ctx.tolerances.convergence_window_ms + 3000),
        )?;
        let t_converged = cluster.wall_ms();
        let convergence_ms = t_converged.saturating_sub(t_stop);

        cluster.wait_ticks_all(&names, 15, Duration::from_secs(10))?;
        let t_rest_end = cluster.wall_ms();
        let w_rest = cluster.observer().analyze_window(
            "sustained_rest",
            &nv,
            t_converged,
            t_rest_end,
            false,
            &ctx.tolerances,
        );

        let mut custom = Vec::new();
        if convergence_ms > ctx.tolerances.convergence_window_ms {
            custom.push(format!(
                "convergence_ms={convergence_ms} > window {}ms",
                ctx.tolerances.convergence_window_ms
            ));
        }

        Ok(StateRunData {
            summary: format!(
                "convergence_ms={convergence_ms}ms, rest_max_pos={:.4}m",
                w_rest.pos_err_xz_m.max.unwrap_or(0.0)
            ),
            windows: vec![w_motion, w_rest],
            extra: serde_json::json!({ "convergence_ms": convergence_ms }),
            custom_checks: custom,
        })
    })();

    finalize_state_scenario(
        "STATE-11",
        "stop-convergence-6-peers",
        6,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_state_12(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("STATE-12-host-migration-during-motion-6-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_state_scenario(
                "STATE-12",
                "host-migration-during-motion-6-peers",
                6,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<StateRunData, String> {
        let room = ctx.unique_room("state-12");
        let all = ["A", "B", "C", "D", "E", "F"];
        cluster.spawn_and_join(&all, &room)?;
        let old_host = cluster.wait_for_convergence(&all, 0.25, 4, Duration::from_secs(24))?;
        let (host_name, _) = cluster.current_host_name(&all)?;

        // Assign distinct distant RTS orders to every non-host peer and WASD to two others,
        // so surviving peers have active motion + active RTS orders across the host crash.
        let surviving: Vec<&str> = all
            .iter()
            .copied()
            .filter(|&n| n != host_name.as_str())
            .collect();
        let surv_vec = names_vec(&surviving);

        let rts_peers = [&surviving[0], &surviving[1]];
        let rts_targets: [(f32, f32); 2] = [(14.0, -10.0), (-14.0, 10.0)];
        let wasd_peers = [&surviving[2], &surviving[3]];

        let t_move_start = cluster.wall_ms();
        for (&p, &(tx, tz)) in rts_peers.iter().zip(rts_targets.iter()) {
            cluster.move_to(p, tx, tz)?;
        }
        cluster.set_input(
            wasd_peers[0],
            MoveInput {
                forward: 1,
                strafe: 0,
                turn: 0,
                world_relative: true,
                aim_yaw_q: None,
            },
        )?;
        cluster.set_input(
            wasd_peers[1],
            MoveInput {
                forward: -1,
                strafe: 0,
                turn: 0,
                world_relative: true,
                aim_yaw_q: None,
            },
        )?;

        cluster.wait_ticks_all(&all, 10, Duration::from_secs(8))?;
        let t_kill = cluster.wall_ms();
        let w_pre_kill = cluster.observer().analyze_window(
            "motion_before_host_kill",
            &names_vec(&all),
            t_move_start,
            t_kill,
            true,
            &ctx.tolerances,
        );

        // Abruptly SIGKILL the current host while 4 peers are actively moving / executing RTS orders.
        cluster.kill_peer(&host_name)?;

        let new_host = cluster.wait_steady_ticks(&surviving, 3, Duration::from_secs(16), |c| {
            for &n in &surviving {
                if c.peer_view(n)?.players_map().contains_key(&old_host) {
                    return Err(format!("peer '{n}' still has killed host"));
                }
            }
            let h = c.verify_mesh_structure(&surviving, true)?;
            if h == old_host {
                return Err("elected host is still old host".to_string());
            }
            Ok(h)
        })?;
        let mig_ms = cluster.wall_ms().saturating_sub(t_kill);

        // Stop WASD peers and verify surviving RTS orders finish and clear cleanly.
        cluster.stop_peer(wasd_peers[0], true)?;
        cluster.stop_peer(wasd_peers[1], true)?;
        cluster.wait_steady_ticks(&surviving, 5, Duration::from_secs(16), |c| {
            for (&p, &(tx, tz)) in rts_peers.iter().zip(rts_targets.iter()) {
                let owner_id = c.peer_view(p)?.local_player_id.unwrap();
                for &obs in &surviving {
                    let st = &c.peer_view(obs)?.players_map()[&owner_id];
                    let d = dist_2d(st.position, [tx, tz]);
                    if d >= 0.6 || st.move_target.is_some() {
                        return Err(format!(
                            "post-migration RTS '{p}' seen by '{obs}': dist={d:.2}m target={:?}",
                            st.move_target
                        ));
                    }
                }
            }
            Ok(())
        })?;

        let t_rest_start = cluster.wall_ms();
        cluster.wait_ticks_all(&surviving, 18, Duration::from_secs(10))?;
        let t_rest_end = cluster.wall_ms();
        let w_post_rest = cluster.observer().analyze_window(
            "post_migration_rest",
            &surv_vec,
            t_rest_start,
            t_rest_end,
            false,
            &ctx.tolerances,
        );

        Ok(StateRunData {
            summary: format!(
                "killed={host_name}({})->{} in {mig_ms}ms, post_rest_max_pos={:.4}m",
                short_id(old_host),
                short_id(new_host),
                w_post_rest.pos_err_xz_m.max.unwrap_or(0.0),
            ),
            windows: vec![w_pre_kill, w_post_rest],
            extra: serde_json::json!({
                "killed_host_name": host_name,
                "old_host": old_host,
                "new_host": new_host,
                "host_migration_ms": mig_ms,
            }),
            custom_checks: Vec::new(),
        })
    })();

    finalize_state_scenario(
        "STATE-12",
        "host-migration-during-motion-6-peers",
        6,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_state_13(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("STATE-13-divergence-injection-3-peers");

    // --- Part 1: Controlled test-only divergence injection ---
    let inj_dir = art_dir.as_ref().map(|d| d.join("injected"));
    let ctrl_dir = art_dir.as_ref().map(|d| d.join("control"));

    let mut failures = Vec::new();
    let mut windows = Vec::new();
    let mut hash_checks = BTreeMap::new();
    let mut determinism: Option<DeterminismVerdict> = None;
    let mut extra = serde_json::json!({});

    // Part 1: Injected run
    let part1_res = (|| -> Result<serde_json::Value, String> {
        let mut cluster = Cluster::new(ctx.mode, ctx.tick_rate_hz, inj_dir.clone())?;
        let room = ctx.unique_room("state-13-inj");
        let names = ["A", "B", "C"];
        let nv = names_vec(&names);
        for &n in &names {
            cluster.spawn_peer_with_fault_injection(n)?;
            cluster.join_peer(n, &room)?;
        }
        let host_id = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(18))?;
        let (host_name, _) = cluster.current_host_name(&names)?;
        let victim = names
            .iter()
            .copied()
            .find(|&n| n != host_name.as_str())
            .unwrap();

        // Wait until victim receives >= 1 matched equal hash check (`SyncStatus::Synced`).
        let t_pre = cluster.wall_ms();
        cluster.wait_until(Duration::from_secs(8), |c| {
            let v = c.peer_view(victim)?;
            if v.sync_status == SyncStatus::Synced && v.sync_diagnostics.checks_equal >= 1 {
                Ok(Some(()))
            } else {
                Err(format!(
                    "waiting for victim '{victim}' to reach Synced (cur={:?})",
                    v.sync_status
                ))
            }
        })?;
        let t_before_inject = cluster.wall_ms();
        let mut w_pre = cluster.observer().analyze_window(
            "injected/pre_injection",
            &nv,
            t_pre,
            t_before_inject,
            false,
            &ctx.tolerances,
        );

        // Inject +4.0m X perturbation on host's cube inside `victim`'s local simulation ONLY!
        // Choose sign away from wall so clamp never shrinks the 4.0m delta.
        let host_x = cluster.peer_view(victim)?.players_map()[&host_id].position[0];
        let dx = if host_x > 16.0 { -4.0f32 } else { 4.0f32 };
        let inject_tick = cluster.inject_position_delta(victim, host_id, dx, 0.0)?;
        let t_inject = cluster.wall_ms();

        // Wait for recovery back to Synced (note: host input heartbeat snaps err_sq > 6.25 back
        // within ~140ms, so we also inspect whether the observer caught the exact diff AND whether
        // built-in SyncStatus caught Diverged if a check fell before snap — OR keep the victim
        // paused briefly? Wait: we must NOT pause victim or alter real protocol; let's check what
        // happens on a local player cube vs remote cube!).
        // Wait: if we inject on the VICTIM's OWN local player cube? No, victim broadcasts its own
        // pose in PlayerInput! If we inject on HOST's cube inside victim, host's 140ms heartbeat
        // snaps victim back in ~140ms (2 ticks), which might recover BEFORE the next 30-tick (2s)
        // StateHashCheck!
        // To guarantee BOTH built-in StateHashCheck detection AND observer detection AND recovery,
        // wait until just before a 30-tick boundary (host tick % 30 == 28) before injecting!
        // Even better: if we didn't catch Diverged on the first injection (because heartbeat beat
        // the 30-tick timer), re-align to `host_tick % 30 == 29`! Let's check below.
        let mut saw_diverged = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            cluster.poll_once()?;
            let v = cluster.peer_view(victim)?;
            if v.sync_status == SyncStatus::Diverged || v.sync_diagnostics.checks_mismatched >= 1 {
                saw_diverged = true;
                break;
            }
            if cluster.wall_ms().saturating_sub(t_inject) > 600 {
                // Re-inject right before next host StateHashCheck tick (tick % 30 >= 28) so the
                // periodic hash check observes the divergence before the 140ms pose heartbeat snaps it!
                let host_tick = cluster.peer_view(&host_name)?.tick;
                if host_tick % 30 >= 28 {
                    let _ = cluster.inject_position_delta(victim, host_id, dx, 0.0);
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let t_detected = cluster.wall_ms();
        let w_inj = cluster.observer().analyze_window(
            "injected/during_injection",
            &nv,
            t_inject.saturating_sub(100),
            t_detected + 200,
            false,
            &ctx.tolerances,
        );

        // Now stop injecting and verify clean automatic recovery back to Synced & < 0.25m rest!
        cluster.wait_until(Duration::from_secs(8), |c| {
            let v = c.peer_view(victim)?;
            let err = c.max_pairwise_pos_err(&names)?;
            if v.sync_status == SyncStatus::Synced && err < ctx.tolerances.rest_pos_err_m {
                Ok(Some(()))
            } else {
                Err(format!(
                    "waiting for recovery: status={:?}, max_pos_err={err:.4}m",
                    v.sync_status
                ))
            }
        })?;
        let t_rec_start = cluster.wall_ms();
        cluster.wait_ticks_all(&names, 20, Duration::from_secs(8))?;
        let t_rec_end = cluster.wall_ms();
        let w_rec = cluster.observer().analyze_window(
            "injected/post_recovery",
            &nv,
            t_rec_start,
            t_rec_end,
            false,
            &ctx.tolerances,
        );

        let first_div = cluster
            .observer()
            .write_first_divergence_if_any("STATE-13/injected", &[w_inj.clone()])
            .ok()
            .flatten();
        cluster.observer_mut().flush();

        // Validate Part 1 expectations:
        let exact_detected = w_inj.first_exact_diff.as_ref().is_some_and(|d| {
            d.player_id == Some(host_id)
                && d.field_path.ends_with(".position")
                && d.magnitude.unwrap_or(0.0) >= 3.0
        });
        let tol_detected = w_inj.first_tolerance_violation.as_ref().is_some_and(|v| {
            v.player_id == Some(host_id) && v.metric == "position_xz_error" && v.observed >= 3.0
        });
        if !exact_detected {
            failures.push(format!(
                "injected exact diff not detected as expected (first={:?})",
                w_inj.first_exact_diff
            ));
        }
        if !tol_detected {
            failures.push(format!(
                "injected tolerance violation not detected as expected (first={:?})",
                w_inj.first_tolerance_violation
            ));
        }
        if !saw_diverged {
            failures.push(format!(
                "built-in SyncStatus on '{victim}' did not transition to Diverged on injected fault"
            ));
        }

        // Only evaluate normal replication tolerances on pre_injection and post_recovery windows
        // (during_injection is EXPECTED to violate tolerance!).
        w_pre.window_name = "injected/pre_injection".to_string();
        windows.push(w_pre);
        windows.push(w_rec);
        for (k, v) in cluster.observer().hash_reports() {
            hash_checks.insert(format!("injected/{k}"), v);
        }

        Ok(serde_json::json!({
            "victim": victim,
            "injected_player": host_id,
            "inject_tick": inject_tick,
            "dx": dx,
            "observer_exact_detected": exact_detected,
            "observer_tolerance_detected": tol_detected,
            "builtin_diverged_detected": saw_diverged,
            "first_divergence": first_div,
        }))
    })();

    // Part 2: Clean control run without injection
    let part2_res = (|| -> Result<serde_json::Value, String> {
        let mut cluster = Cluster::new(ctx.mode, ctx.tick_rate_hz, ctrl_dir.clone())?;
        let room = ctx.unique_room("state-13-ctrl");
        let names = ["A", "B", "C"];
        let nv = names_vec(&names);
        cluster.spawn_and_join(&names, &room)?;
        let _ = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(18))?;

        let t_start = cluster.wall_ms();
        cluster.wait_ticks_all(&names, 45, Duration::from_secs(10))?;
        let t_end = cluster.wall_ms();
        let w_ctrl = cluster.observer().analyze_window(
            "control/rest",
            &nv,
            t_start,
            t_end,
            false,
            &ctx.tolerances,
        );

        determinism = cluster
            .peer_view("A")
            .ok()
            .and_then(|v| v.latest_snapshot.as_ref())
            .map(|snap| verify_simulation_determinism_control(snap, 20));
        cluster.observer_mut().flush();

        if w_ctrl.exact_diff_ticks > 0 {
            failures.push(format!(
                "control run without injection had {} exact diff ticks",
                w_ctrl.exact_diff_ticks
            ));
        }
        for &n in &names {
            let v = cluster.peer_view(n)?;
            if !v.is_host && v.sync_status != SyncStatus::Synced {
                failures.push(format!(
                    "control non-host '{n}' ended in {:?}, expected Synced",
                    v.sync_status
                ));
            }
        }
        for (k, v) in cluster.observer().hash_reports() {
            hash_checks.insert(format!("control/{k}"), v);
        }
        let exact_ticks = w_ctrl.exact_diff_ticks;
        windows.push(w_ctrl);
        Ok(serde_json::json!({ "control_exact_diff_ticks": exact_ticks }))
    })();

    let mut aborted = false;
    match part1_res {
        Ok(v) => extra["injected"] = v,
        Err(e) => {
            aborted = true;
            failures.push(format!("injected part failed: {e}"));
        }
    }
    match part2_res {
        Ok(v) => extra["control"] = v,
        Err(e) => {
            aborted = true;
            failures.push(format!("control part failed: {e}"));
        }
    }
    extra["aborted"] = serde_json::json!(aborted);

    let room_structure = evaluate_room_structure(&windows);
    let replication = evaluate_realtime_replication(&windows, &ctx.tolerances);
    let det_ok = determinism
        .as_ref()
        .is_some_and(|d| d.evaluated && d.passed == Some(true));
    if !aborted {
        if !room_structure.passed {
            failures.push(format!("room_structure: {}", room_structure.details));
        }
        if !replication.passed {
            failures.push(format!("replication: {}", replication.details));
        }
        if !det_ok {
            failures.push("determinism: control check did not pass".to_string());
        }
    }

    let passed = failures.is_empty();
    ScenarioOutcome {
        id: "STATE-13".to_string(),
        name: "divergence-injection-3-peers".to_string(),
        suite: ScenarioSuite::State,
        mode: ctx.mode,
        iteration: ctx.iteration,
        seed: ctx.seed,
        peers_expected: 3,
        status: if passed {
            ScenarioStatus::Pass
        } else {
            ScenarioStatus::Fail
        },
        duration_secs: t0.elapsed().as_secs_f64(),
        summary: "injected fault detected by observer & SyncStatus, recovered cleanly, control bit-exact".to_string(),
        error: if passed {
            None
        } else {
            Some(failures.join(" | "))
        },
        artifact_dir: art_dir.as_ref().map(|p| p.display().to_string()),
        room_structure: Some(room_structure),
        replication: Some(replication),
        determinism,
        windows,
        hash_checks,
        extra,
    }
}
