use std::time::{Duration, Instant};

use sr2_protocol::MoveInput;
use sr2_simulation::wrap_angle;

use crate::assertions::{RoomStructureVerdict, verify_simulation_determinism_control};
use crate::bot::short_id;
use crate::cluster::Cluster;
use crate::scenarios::{
    ScenarioContext, ScenarioOutcome, ScenarioSpec, ScenarioStatus, ScenarioSuite,
};

pub fn scenarios() -> Vec<ScenarioSpec> {
    vec![
        ScenarioSpec {
            id: "LEGACY-01",
            name: "simultaneous_join_2_peers_colors_and_host",
            aliases: &["simultaneous_join"],
            suite: ScenarioSuite::Legacy,
            peer_count: 2,
            requires_process_mode: false,
            description: "2 peers join simultaneously; verify host, distinct colors, and initial pose convergence.",
            run: run_simultaneous_join_2_peers,
        },
        ScenarioSpec {
            id: "LEGACY-02",
            name: "wasd_movement_and_convergence",
            aliases: &["wasd_movement"],
            suite: ScenarioSuite::Legacy,
            peer_count: 2,
            requires_process_mode: false,
            description: "2 peers move (world-relative WASD + First-Person turn/forward), stop, and converge.",
            run: run_wasd_movement_and_convergence,
        },
        ScenarioSpec {
            id: "LEGACY-03",
            name: "rts_move_order_sync",
            aliases: &["rts_move_order"],
            suite: ScenarioSuite::Legacy,
            peer_count: 2,
            requires_process_mode: false,
            description: "Peer A issues an RTS move order; verify arrival, target clearing, and replication to Peer B.",
            run: run_rts_move_order_sync,
        },
        ScenarioSpec {
            id: "LEGACY-04",
            name: "late_join_in_progress_3_peers",
            aliases: &["late_join"],
            suite: ScenarioSuite::Legacy,
            peer_count: 3,
            requires_process_mode: false,
            description: "2 peers move and settle, then Peer C joins mid-match and receives authoritative snapshot.",
            run: run_late_join_in_progress_3_peers,
        },
        ScenarioSpec {
            id: "LEGACY-05",
            name: "six_peers_full_mesh",
            aliases: &["six_peers"],
            suite: ScenarioSuite::Legacy,
            peer_count: 6,
            requires_process_mode: false,
            description: "6 peers form full-mesh; one moves and all 5 other peers observe convergence.",
            run: run_six_peers_full_mesh,
        },
        ScenarioSpec {
            id: "LEGACY-06",
            name: "peer_disconnect_and_host_migration",
            aliases: &["host_migration"],
            suite: ScenarioSuite::Legacy,
            peer_count: 3,
            requires_process_mode: false,
            description: "3 peers converge; host disconnects, remaining 2 elect new host and replicate movement.",
            run: run_peer_disconnect_and_host_migration,
        },
    ]
}

fn dist_xz(a: [f32; 3], b: [f32; 3]) -> f64 {
    let dx = a[0] as f64 - b[0] as f64;
    let dz = a[2] as f64 - b[2] as f64;
    (dx * dx + dz * dz).sqrt()
}

fn wrap_outcome(
    id: &str,
    name: &str,
    peers_expected: usize,
    ctx: &ScenarioContext,
    t0: Instant,
    art_dir: Option<std::path::PathBuf>,
    res: Result<(String, Option<Cluster>), (String, Option<Cluster>)>,
) -> ScenarioOutcome {
    let duration_secs = t0.elapsed().as_secs_f64();
    let artifact_str = art_dir.as_ref().map(|p| p.display().to_string());

    match res {
        Ok((summary, cluster_opt)) => {
            let (hash_checks, det) = if let Some(mut cluster) = cluster_opt {
                cluster.observer_mut().flush();
                let det = cluster
                    .active_peer_names()
                    .first()
                    .and_then(|n| cluster.peer_view(n).ok())
                    .and_then(|v| v.latest_snapshot.as_ref())
                    .map(|snap| verify_simulation_determinism_control(snap, 15));
                (cluster.observer().hash_reports(), det)
            } else {
                (Default::default(), None)
            };
            let det_ok = det
                .as_ref()
                .is_some_and(|d| d.evaluated && d.passed == Some(true));
            let passed = det_ok;
            ScenarioOutcome {
                id: id.to_string(),
                name: name.to_string(),
                suite: ScenarioSuite::Legacy,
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
                summary: summary.clone(),
                error: if passed {
                    None
                } else {
                    Some("determinism control check did not pass".to_string())
                },
                artifact_dir: artifact_str,
                room_structure: Some(RoomStructureVerdict {
                    passed: true,
                    details: summary,
                    failures: Vec::new(),
                }),
                replication: None,
                determinism: det,
                windows: Vec::new(),
                hash_checks,
                extra: serde_json::Value::Null,
            }
        }
        Err((err, cluster_opt)) => {
            let hash_checks = if let Some(mut cluster) = cluster_opt {
                cluster.observer_mut().flush();
                cluster.observer().hash_reports()
            } else {
                Default::default()
            };
            ScenarioOutcome {
                id: id.to_string(),
                name: name.to_string(),
                suite: ScenarioSuite::Legacy,
                mode: ctx.mode,
                iteration: ctx.iteration,
                seed: ctx.seed,
                peers_expected,
                status: ScenarioStatus::Fail,
                duration_secs,
                summary: String::new(),
                error: Some(err),
                artifact_dir: artifact_str,
                room_structure: None,
                replication: None,
                determinism: None,
                windows: Vec::new(),
                hash_checks,
                extra: serde_json::Value::Null,
            }
        }
    }
}

fn run_simultaneous_join_2_peers(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("simultaneous_join_2_peers_colors_and_host");
    let res = (|| -> Result<(String, Option<Cluster>), (String, Option<Cluster>)> {
        let mut cluster = Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone())
            .map_err(|e| (e, None))?;
        let room = ctx.unique_room("simul-2");
        let names = ["A", "B"];

        let inner = (|| -> Result<String, String> {
            cluster.spawn_and_join(&names, &room)?;
            let host = cluster.wait_for_convergence(&names, 0.25, 5, Duration::from_secs(14))?;
            let max_pos_err = cluster.max_pairwise_pos_err(&names)?;
            if max_pos_err > 0.25 {
                return Err(format!(
                    "position mismatch on simultaneous join: {max_pos_err:.3}m"
                ));
            }
            let colors = cluster.describe_colors("A");
            Ok(format!(
                "host={}, colors=[{colors}], max_pos_err={max_pos_err:.3}m",
                short_id(host)
            ))
        })();

        match inner {
            Ok(s) => Ok((s, Some(cluster))),
            Err(e) => Err((e, Some(cluster))),
        }
    })();
    wrap_outcome(
        "LEGACY-01",
        "simultaneous_join_2_peers_colors_and_host",
        2,
        ctx,
        t0,
        art_dir,
        res,
    )
}

fn run_wasd_movement_and_convergence(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("wasd_movement_and_convergence");
    let res = (|| -> Result<(String, Option<Cluster>), (String, Option<Cluster>)> {
        let mut cluster = Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone())
            .map_err(|e| (e, None))?;
        let room = ctx.unique_room("wasd-conv");
        let names = ["A", "B"];

        let inner = (|| -> Result<String, String> {
            cluster.spawn_and_join(&names, &room)?;
            let _host = cluster.wait_for_convergence(&names, 0.35, 5, Duration::from_secs(14))?;

            let id_a = cluster
                .peer_view("A")?
                .local_player_id
                .ok_or_else(|| "missing A local_player_id".to_string())?;
            let id_b = cluster
                .peer_view("B")?
                .local_player_id
                .ok_or_else(|| "missing B local_player_id".to_string())?;
            let start_a = cluster.peer_view("A")?.players_map()[&id_a].position;
            let start_b = cluster.peer_view("B")?.players_map()[&id_b].position;

            cluster.set_input(
                "A",
                MoveInput {
                    forward: 1,
                    strafe: 1,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
            )?;
            cluster.set_input(
                "B",
                MoveInput {
                    forward: 1,
                    strafe: 0,
                    turn: 1,
                    world_relative: false,
                    aim_yaw_q: None,
                },
            )?;
            cluster.wait_ticks_all(&names, 25, Duration::from_secs(10))?;

            cluster.stop_peer("A", true)?;
            cluster.stop_peer("B", false)?;
            cluster.wait_ticks_all(&names, 18, Duration::from_secs(10))?;

            let map_a = cluster.peer_view("A")?.players_map();
            let map_b = cluster.peer_view("B")?.players_map();
            let moved_a = dist_xz(start_a, map_a[&id_a].position);
            let moved_b = dist_xz(start_b, map_b[&id_b].position);
            if moved_a < 2.0 || moved_b < 2.0 {
                return Err(format!(
                    "expected both peers to move >2m (moved_a={moved_a:.2}m, moved_b={moved_b:.2}m)"
                ));
            }

            cluster.verify_mesh_structure(&names, true)?;

            let mut max_pos_err = 0.0f64;
            let mut max_yaw_err = 0.0f64;
            for id in [id_a, id_b] {
                let pa = &map_a[&id];
                let pb = &map_b[&id];
                max_pos_err = max_pos_err.max(dist_xz(pa.position, pb.position));
                max_yaw_err = max_yaw_err.max(wrap_angle(pa.yaw - pb.yaw).abs() as f64);
            }

            if max_pos_err >= 0.25 {
                return Err(format!(
                    "position divergence after WASD/FP move: {max_pos_err:.3}m >= 0.25m"
                ));
            }
            if max_yaw_err >= 0.15 {
                return Err(format!(
                    "yaw divergence after WASD/FP move: {max_yaw_err:.3}rad >= 0.15rad"
                ));
            }

            Ok(format!(
                "moved=({moved_a:.2}m, {moved_b:.2}m), max_pos_err={max_pos_err:.3}m, max_yaw_err={max_yaw_err:.3}rad"
            ))
        })();

        match inner {
            Ok(s) => Ok((s, Some(cluster))),
            Err(e) => Err((e, Some(cluster))),
        }
    })();
    wrap_outcome(
        "LEGACY-02",
        "wasd_movement_and_convergence",
        2,
        ctx,
        t0,
        art_dir,
        res,
    )
}

fn run_rts_move_order_sync(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("rts_move_order_sync");
    let res = (|| -> Result<(String, Option<Cluster>), (String, Option<Cluster>)> {
        let mut cluster = Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone())
            .map_err(|e| (e, None))?;
        let room = ctx.unique_room("rts-order");
        let names = ["A", "B"];

        let inner = (|| -> Result<String, String> {
            cluster.spawn_and_join(&names, &room)?;
            let _host = cluster.wait_for_convergence(&names, 0.35, 5, Duration::from_secs(14))?;

            let id_a = cluster.peer_view("A")?.local_player_id.unwrap();
            let id_b = cluster.peer_view("B")?.local_player_id.unwrap();
            let target = [8.0f32, -6.0f32];

            // Move B out of the way if it spawned right on A's destination.
            let pos_b = cluster.peer_view("B")?.players_map()[&id_b].position;
            if dist_xz(pos_b, [target[0], 0.0, target[1]]) < 2.8 {
                cluster.move_to("B", -8.0, 6.0)?;
            }
            cluster.move_to("A", target[0], target[1])?;

            cluster.wait_steady_ticks(&names, 6, Duration::from_secs(10), |c| {
                let pa = c.peer_view("A")?.players_map();
                let pb = c.peer_view("B")?.players_map();
                let a_self = pa
                    .get(&id_a)
                    .ok_or_else(|| "A missing self".to_string())?;
                let b_view_a = pb
                    .get(&id_a)
                    .ok_or_else(|| "B missing A".to_string())?;
                let da = dist_xz(a_self.position, [target[0], 0.0, target[1]]);
                let db = dist_xz(b_view_a.position, [target[0], 0.0, target[1]]);
                if da < 0.6 && db < 0.6 && a_self.move_target.is_none() {
                    Ok((da, db))
                } else {
                    Err(format!(
                        "still moving to target: dist_a={da:.3}m, dist_b={db:.3}m, target={:?}",
                        a_self.move_target
                    ))
                }
            })?;

            let pa = cluster.peer_view("A")?.players_map();
            let pb = cluster.peer_view("B")?.players_map();
            let da = dist_xz(pa[&id_a].position, [target[0], 0.0, target[1]]);
            let db = dist_xz(pb[&id_a].position, [target[0], 0.0, target[1]]);
            cluster.verify_mesh_structure(&names, true)?;

            Ok(format!(
                "target=({:.1},{:.1}), dist_a={da:.3}m, dist_b={db:.3}m",
                target[0], target[1]
            ))
        })();

        match inner {
            Ok(s) => Ok((s, Some(cluster))),
            Err(e) => Err((e, Some(cluster))),
        }
    })();
    wrap_outcome(
        "LEGACY-03",
        "rts_move_order_sync",
        2,
        ctx,
        t0,
        art_dir,
        res,
    )
}

fn run_late_join_in_progress_3_peers(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("late_join_in_progress_3_peers");
    let res = (|| -> Result<(String, Option<Cluster>), (String, Option<Cluster>)> {
        let mut cluster = Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone())
            .map_err(|e| (e, None))?;
        let room = ctx.unique_room("late-join-3");
        let ab = ["A", "B"];
        let abc = ["A", "B", "C"];

        let inner = (|| -> Result<String, String> {
            cluster.spawn_and_join(&ab, &room)?;
            let _host_ab = cluster.wait_for_convergence(&ab, 0.35, 5, Duration::from_secs(14))?;

            let id_a = cluster.peer_view("A")?.local_player_id.unwrap();
            let id_b = cluster.peer_view("B")?.local_player_id.unwrap();
            let spawn_a = cluster.peer_view("A")?.players_map()[&id_a].position;
            let spawn_b = cluster.peer_view("B")?.players_map()[&id_b].position;

            cluster.set_input(
                "A",
                MoveInput {
                    forward: 1,
                    strafe: -1,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
            )?;
            cluster.set_input(
                "B",
                MoveInput {
                    forward: -1,
                    strafe: 1,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
            )?;
            cluster.wait_ticks_all(&ab, 30, Duration::from_secs(10))?;

            cluster.stop_peer("A", true)?;
            cluster.stop_peer("B", true)?;
            cluster.wait_ticks_all(&ab, 10, Duration::from_secs(10))?;

            let moved_a = cluster.peer_view("A")?.players_map()[&id_a].position;
            let moved_b = cluster.peer_view("B")?.players_map()[&id_b].position;
            if dist_xz(spawn_a, moved_a) < 2.5 || dist_xz(spawn_b, moved_b) < 2.5 {
                return Err("A and B did not displace enough before late join".to_string());
            }

            cluster.spawn_peer("C")?;
            cluster.join_peer("C", &room)?;

            let host_abc = cluster.wait_for_convergence(&abc, 0.35, 5, Duration::from_secs(16))?;
            cluster.verify_mesh_structure(&abc, true)?;

            let map_c = cluster.peer_view("C")?.players_map();
            let err_a = dist_xz(map_c[&id_a].position, moved_a);
            let err_b = dist_xz(map_c[&id_b].position, moved_b);
            if err_a >= 0.35 || err_b >= 0.35 {
                return Err(format!(
                    "late joiner C position mismatch: err_a={err_a:.3}m, err_b={err_b:.3}m (limit 0.35m)"
                ));
            }

            let colors = cluster.describe_colors("C");
            let c_tick = cluster.peer_view("C")?.tick;
            Ok(format!(
                "host={}, colors=[{colors}], c_err=({err_a:.3}m, {err_b:.3}m), c_tick={c_tick}",
                short_id(host_abc)
            ))
        })();

        match inner {
            Ok(s) => Ok((s, Some(cluster))),
            Err(e) => Err((e, Some(cluster))),
        }
    })();
    wrap_outcome(
        "LEGACY-04",
        "late_join_in_progress_3_peers",
        3,
        ctx,
        t0,
        art_dir,
        res,
    )
}

fn run_six_peers_full_mesh(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("six_peers_full_mesh");
    let res = (|| -> Result<(String, Option<Cluster>), (String, Option<Cluster>)> {
        let mut cluster = Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone())
            .map_err(|e| (e, None))?;
        let room = ctx.unique_room("mesh-6");
        let names = ["A", "B", "C", "D", "E", "F"];

        let inner = (|| -> Result<String, String> {
            cluster.spawn_and_join(&names, &room)?;
            let host = cluster.wait_for_convergence(&names, 0.35, 5, Duration::from_secs(24))?;
            cluster.verify_mesh_structure(&names, true)?;

            let mover = "D";
            let mover_id = cluster.peer_view(mover)?.local_player_id.unwrap();
            let start_pos = cluster.peer_view(mover)?.players_map()[&mover_id].position;

            cluster.set_input(
                mover,
                MoveInput {
                    forward: 1,
                    strafe: -1,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
            )?;
            cluster.wait_ticks_all(&names, 20, Duration::from_secs(12))?;
            cluster.stop_peer(mover, true)?;
            cluster.wait_ticks_all(&names, 16, Duration::from_secs(12))?;

            cluster.verify_mesh_structure(&names, true)?;

            let final_pos = cluster.peer_view(mover)?.players_map()[&mover_id].position;
            let moved = dist_xz(start_pos, final_pos);
            if moved < 2.0 {
                return Err(format!("mover peer only displaced {moved:.2}m"));
            }

            let mut max_remote_err = 0.0f64;
            for &name in &names {
                if name == mover {
                    continue;
                }
                let remote_pos = cluster.peer_view(name)?.players_map()[&mover_id].position;
                max_remote_err = max_remote_err.max(dist_xz(final_pos, remote_pos));
            }
            if max_remote_err >= 0.35 {
                return Err(format!(
                    "6-peer movement replication error too large: {max_remote_err:.3}m >= 0.35m"
                ));
            }

            let colors = cluster.describe_colors("A");
            Ok(format!(
                "host={}, colors=[{colors}], mover={} displaced={moved:.2}m, max_err={max_remote_err:.3}m",
                short_id(host),
                short_id(mover_id)
            ))
        })();

        match inner {
            Ok(s) => Ok((s, Some(cluster))),
            Err(e) => Err((e, Some(cluster))),
        }
    })();
    wrap_outcome(
        "LEGACY-05",
        "six_peers_full_mesh",
        6,
        ctx,
        t0,
        art_dir,
        res,
    )
}

fn run_peer_disconnect_and_host_migration(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("peer_disconnect_and_host_migration");
    let res = (|| -> Result<(String, Option<Cluster>), (String, Option<Cluster>)> {
        let mut cluster = Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone())
            .map_err(|e| (e, None))?;
        let room = ctx.unique_room("host-mig");
        let all = ["A", "B", "C"];

        let inner = (|| -> Result<String, String> {
            cluster.spawn_and_join(&all, &room)?;
            let old_host = cluster.wait_for_convergence(&all, 0.35, 5, Duration::from_secs(16))?;
            let (host_name, host_pid) = cluster.current_host_name(&all)?;
            if host_pid != old_host {
                return Err(format!("host mismatch: {host_pid} != {old_host}"));
            }

            cluster.leave_peer(&host_name)?;
            cluster.shutdown_peer(&host_name)?;

            let remaining: Vec<&str> = all
                .iter()
                .copied()
                .filter(|&n| n != host_name.as_str())
                .collect();

            let new_host = cluster.wait_steady_ticks(
                &remaining,
                5,
                Duration::from_secs(14),
                |c| {
                    for &n in &remaining {
                        if c.peer_view(n)?.players_map().contains_key(&old_host) {
                            return Err(format!("peer '{n}' still has old host {}", short_id(old_host)));
                        }
                    }
                    let elected = c.verify_mesh_structure(&remaining, true)?;
                    if elected == old_host {
                        return Err("elected host is still old host".to_string());
                    }
                    Ok(elected)
                },
            )?;

            let mover = remaining[0];
            let observer = remaining[1];
            let mover_id = cluster.peer_view(mover)?.local_player_id.unwrap();
            let start_pos = cluster.peer_view(mover)?.players_map()[&mover_id].position;

            cluster.set_input(
                mover,
                MoveInput {
                    forward: -1,
                    strafe: 1,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
            )?;
            cluster.wait_ticks_all(&remaining, 20, Duration::from_secs(10))?;
            cluster.stop_peer(mover, true)?;
            cluster.wait_ticks_all(&remaining, 16, Duration::from_secs(10))?;

            let end_pos = cluster.peer_view(mover)?.players_map()[&mover_id].position;
            let moved = dist_xz(start_pos, end_pos);
            if moved < 2.0 {
                return Err(format!("post-migration mover only displaced {moved:.2}m"));
            }

            let remote_pos = cluster.peer_view(observer)?.players_map()[&mover_id].position;
            let err = dist_xz(end_pos, remote_pos);
            if err >= 0.35 {
                return Err(format!(
                    "post-migration movement sync failed: err={err:.3}m >= 0.35m"
                ));
            }

            Ok(format!(
                "migrated {} ({host_name}) -> {}, post_move={moved:.2}m, sync_err={err:.3}m",
                short_id(old_host),
                short_id(new_host)
            ))
        })();

        match inner {
            Ok(s) => Ok((s, Some(cluster))),
            Err(e) => Err((e, Some(cluster))),
        }
    })();
    wrap_outcome(
        "LEGACY-06",
        "peer_disconnect_and_host_migration",
        3,
        ctx,
        t0,
        art_dir,
        res,
    )
}
