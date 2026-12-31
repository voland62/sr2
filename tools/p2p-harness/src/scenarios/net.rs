use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use sr2_protocol::{MoveInput, NetConnectionState, PlayerId, SignalingStatus, SyncStatus};

use crate::assertions::{
    WindowAnalysis, evaluate_realtime_replication, evaluate_room_structure,
    verify_simulation_determinism_control,
};
use crate::bot::short_id;
use crate::cluster::Cluster;
use crate::scenarios::{
    ScenarioContext, ScenarioOutcome, ScenarioSpec, ScenarioStatus, ScenarioSuite,
};

pub fn scenarios() -> Vec<ScenarioSpec> {
    vec![
        ScenarioSpec {
            id: "NET-01",
            name: "simul-join-2-peers",
            aliases: &["net-01"],
            suite: ScenarioSuite::Net,
            peer_count: 2,
            requires_process_mode: false,
            description: "2 peers join simultaneously; verify composition, distinct colors, and host.",
            run: run_net_01,
        },
        ScenarioSpec {
            id: "NET-02",
            name: "sequential-join-6-peers",
            aliases: &["net-02"],
            suite: ScenarioSuite::Net,
            peer_count: 6,
            requires_process_mode: false,
            description: "6 peers join sequentially; verify mesh, colors, and host after every join.",
            run: run_net_02,
        },
        ScenarioSpec {
            id: "NET-03",
            name: "simul-join-6-peers-full-mesh",
            aliases: &["net-03"],
            suite: ScenarioSuite::Net,
            peer_count: 6,
            requires_process_mode: false,
            description: "6 peers join simultaneously; confirm all 15 bidirectional full-mesh links.",
            run: run_net_03,
        },
        ScenarioSpec {
            id: "NET-04",
            name: "late-join-during-motion-3-peers",
            aliases: &["net-04"],
            suite: ScenarioSuite::Net,
            peer_count: 3,
            requires_process_mode: false,
            description: "Late joiner C joins while A and B move uninterrupted; verify pose & input.",
            run: run_net_04,
        },
        ScenarioSpec {
            id: "NET-05",
            name: "late-join-during-rts-order-3-peers",
            aliases: &["net-05"],
            suite: ScenarioSuite::Net,
            peer_count: 3,
            requires_process_mode: false,
            description: "Late joiner C joins mid-RTS order; verify active target & completion.",
            run: run_net_05,
        },
        ScenarioSpec {
            id: "NET-06",
            name: "clean-leave-4-peers",
            aliases: &["net-06"],
            suite: ScenarioSuite::Net,
            peer_count: 4,
            requires_process_mode: false,
            description: "4 peers: clean leave removes player and remaining 3 continue exchanging.",
            run: run_net_06,
        },
        ScenarioSpec {
            id: "NET-07",
            name: "crash-non-host-4-peers",
            aliases: &["net-07"],
            suite: ScenarioSuite::Net,
            peer_count: 4,
            requires_process_mode: true,
            description: "4 peers: SIGKILL non-host peer; verify loss detection, cleanup, and sync.",
            run: run_net_07,
        },
        ScenarioSpec {
            id: "NET-08",
            name: "crash-host-6-peers",
            aliases: &["net-08"],
            suite: ScenarioSuite::Net,
            peer_count: 6,
            requires_process_mode: true,
            description: "6 peers: SIGKILL host; verify single successor and post-migration exchange.",
            run: run_net_08,
        },
        ScenarioSpec {
            id: "NET-09",
            name: "rejoin-3-peers",
            aliases: &["net-09"],
            suite: ScenarioSuite::Net,
            peer_count: 3,
            requires_process_mode: false,
            description: "3 peers: C leaves and rejoins with fresh identity; verify no stale entry.",
            run: run_net_09,
        },
        ScenarioSpec {
            id: "NET-10",
            name: "room-isolation-3-plus-3",
            aliases: &["net-10", "room-isolation"],
            suite: ScenarioSuite::Net,
            peer_count: 6,
            requires_process_mode: false,
            description: "3+3 peers in two rooms on one signaling server; verify strict isolation.",
            run: run_net_10,
        },
        ScenarioSpec {
            id: "NET-11",
            name: "sequential-host-migrations-6-peers",
            aliases: &["net-11", "multi-host-migration"],
            suite: ScenarioSuite::Net,
            peer_count: 6,
            requires_process_mode: true,
            description: "6 peers: 3 consecutive host SIGKILLs; verify roster, host, and hash checks.",
            run: run_net_11,
        },
        ScenarioSpec {
            id: "NET-12",
            name: "signaling-kill-4-peers",
            aliases: &["net-12", "signaling-kill"],
            suite: ScenarioSuite::Net,
            peer_count: 4,
            requires_process_mode: true,
            description: "4 peers: kill sr2-signaling after mesh; check DataChannels, status, and new join.",
            run: run_net_12,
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

struct NetRunData {
    summary: String,
    windows: Vec<WindowAnalysis>,
    extra: serde_json::Value,
    custom_checks: Vec<String>,
}

fn finalize_net_scenario(
    id: &str,
    name: &str,
    peers_expected: usize,
    ctx: &ScenarioContext,
    t0: Instant,
    art_dir: Option<std::path::PathBuf>,
    cluster: Option<Cluster>,
    run_res: Result<NetRunData, String>,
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
        suite: ScenarioSuite::Net,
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

fn verify_movement_replicates(
    cluster: &mut Cluster,
    active: &[&str],
    mover: &str,
    input: MoveInput,
    ticks: u64,
    settle_ticks: u64,
) -> Result<(f64, u64, u64), String> {
    let mover_id = cluster.peer_view(mover)?.local_player_id.unwrap();
    let start_pos = cluster.peer_view(mover)?.players_map()[&mover_id].position;

    cluster.set_input(mover, input)?;
    cluster.wait_ticks_all(active, ticks, Duration::from_secs(10))?;
    cluster.stop_peer(mover, input.world_relative)?;
    cluster.wait_ticks_all(active, settle_ticks, Duration::from_secs(10))?;

    let t_rest_start = cluster.wall_ms();
    cluster.wait_ticks_all(active, 12, Duration::from_secs(10))?;
    let t_rest_end = cluster.wall_ms();

    let end_pos = cluster.peer_view(mover)?.players_map()[&mover_id].position;
    let moved = dist_xz(start_pos, end_pos);
    if moved < 2.0 {
        return Err(format!("mover '{mover}' displaced only {moved:.2}m (< 2.0m)"));
    }
    Ok((moved, t_rest_start, t_rest_end))
}

fn run_net_01(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("NET-01-simul-join-2-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_net_scenario(
                "NET-01",
                "simul-join-2-peers",
                2,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<NetRunData, String> {
        let room = ctx.unique_room("net-01");
        let names = ["A", "B"];
        let t_join = cluster.wall_ms();
        cluster.spawn_and_join(&names, &room)?;
        let host = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(14))?;
        let join_ms = cluster.wall_ms().saturating_sub(t_join);

        let t_start = cluster.wall_ms();
        cluster.wait_ticks_all(&names, 20, Duration::from_secs(8))?;
        let t_end = cluster.wall_ms();
        let w = cluster.observer().analyze_window(
            "steady_2_peers",
            &names_vec(&names),
            t_start,
            t_end,
            false,
            &ctx.tolerances,
        );

        Ok(NetRunData {
            summary: format!(
                "host={}, colors=[{}], mesh_ms={join_ms}ms",
                short_id(host),
                cluster.describe_colors("A")
            ),
            windows: vec![w],
            extra: serde_json::json!({ "mesh_formation_ms": join_ms }),
            custom_checks: Vec::new(),
        })
    })();

    finalize_net_scenario(
        "NET-01",
        "simul-join-2-peers",
        2,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_net_02(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("NET-02-sequential-join-6-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_net_scenario(
                "NET-02",
                "sequential-join-6-peers",
                6,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<NetRunData, String> {
        let room = ctx.unique_room("net-02");
        let all = ["A", "B", "C", "D", "E", "F"];
        let mut windows = Vec::new();
        let mut joined: Vec<&str> = Vec::new();

        for &peer in &all {
            cluster.spawn_peer(peer)?;
            cluster.join_peer(peer, &room)?;
            joined.push(peer);
            if joined.len() >= 2 {
                let _ = cluster.wait_for_convergence(&joined, 0.35, 3, Duration::from_secs(18))?;
                let t_s = cluster.wall_ms();
                cluster.wait_ticks_all(&joined, 10, Duration::from_secs(8))?;
                let t_e = cluster.wall_ms();
                windows.push(cluster.observer().analyze_window(
                    &format!("after_join_{}", joined.len()),
                    &names_vec(&joined),
                    t_s,
                    t_e,
                    false,
                    &ctx.tolerances,
                ));
            } else {
                cluster.wait_until(Duration::from_secs(8), |c| {
                    if c.peer_view(peer)?.local_player_id.is_some() {
                        Ok(Some(()))
                    } else {
                        Err("waiting for A local_player_id".to_string())
                    }
                })?;
            }
        }

        let host = cluster.verify_mesh_structure(&all, true)?;
        Ok(NetRunData {
            summary: format!(
                "6/6 sequential joins verified, host={}, colors=[{}]",
                short_id(host),
                cluster.describe_colors("A")
            ),
            windows,
            extra: serde_json::json!({ "final_host": host }),
            custom_checks: Vec::new(),
        })
    })();

    finalize_net_scenario(
        "NET-02",
        "sequential-join-6-peers",
        6,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_net_03(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("NET-03-simul-join-6-peers-full-mesh");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_net_scenario(
                "NET-03",
                "simul-join-6-peers-full-mesh",
                6,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<NetRunData, String> {
        let room = ctx.unique_room("net-03");
        let names = ["A", "B", "C", "D", "E", "F"];
        let t_join = cluster.wall_ms();
        cluster.spawn_and_join(&names, &room)?;
        let host = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(24))?;
        let mesh_ms = cluster.wall_ms().saturating_sub(t_join);

        // Explicitly count unique bidirectional edges across all 6 peers (must be 6*5/2 = 15).
        let mut directed_edges: BTreeSet<(PlayerId, PlayerId)> = BTreeSet::new();
        for &n in &names {
            let v = cluster.peer_view(n)?;
            let local = v.local_player_id.unwrap();
            for &remote in &v.connected_player_ids {
                directed_edges.insert((local, remote));
            }
        }
        let mut bidirectional = 0usize;
        for &(a, b) in &directed_edges {
            if a < b && directed_edges.contains(&(b, a)) {
                bidirectional += 1;
            }
        }

        let t_s = cluster.wall_ms();
        cluster.wait_ticks_all(&names, 20, Duration::from_secs(10))?;
        let t_e = cluster.wall_ms();
        let w = cluster.observer().analyze_window(
            "full_mesh_6_steady",
            &names_vec(&names),
            t_s,
            t_e,
            false,
            &ctx.tolerances,
        );

        let mut custom = Vec::new();
        if bidirectional != 15 {
            custom.push(format!("expected 15 bidirectional links, found {bidirectional}"));
        }

        Ok(NetRunData {
            summary: format!(
                "bidirectional_links={bidirectional}/15, mesh_ms={mesh_ms}ms, host={}",
                short_id(host)
            ),
            windows: vec![w],
            extra: serde_json::json!({ "bidirectional_links": bidirectional, "mesh_ms": mesh_ms }),
            custom_checks: custom,
        })
    })();

    finalize_net_scenario(
        "NET-03",
        "simul-join-6-peers-full-mesh",
        6,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_net_04(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("NET-04-late-join-during-motion-3-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_net_scenario(
                "NET-04",
                "late-join-during-motion-3-peers",
                3,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<NetRunData, String> {
        let room = ctx.unique_room("net-04");
        let ab = ["A", "B"];
        let abc = ["A", "B", "C"];
        cluster.spawn_and_join(&ab, &room)?;
        let _ = cluster.wait_for_convergence(&ab, 0.25, 4, Duration::from_secs(16))?;

        let id_a = cluster.peer_view("A")?.local_player_id.unwrap();
        let id_b = cluster.peer_view("B")?.local_player_id.unwrap();
        let pos_a0 = cluster.peer_view("A")?.players_map()[&id_a].position;
        let pos_b0 = cluster.peer_view("B")?.players_map()[&id_b].position;

        // Start continuous movement on A and B toward center (do NOT stop them while C joins!).
        let inp_a = MoveInput {
            forward: if pos_a0[2] >= 0.0 { 1 } else { -1 },
            strafe: if pos_a0[0] >= 0.0 { -1 } else { 1 },
            turn: 0,
            world_relative: true,
            aim_yaw_q: None,
        };
        let inp_b = MoveInput {
            forward: if pos_b0[2] >= 0.0 { 1 } else { -1 },
            strafe: if pos_b0[0] >= 0.0 { -1 } else { 1 },
            turn: 0,
            world_relative: true,
            aim_yaw_q: None,
        };
        cluster.set_input("A", inp_a)?;
        cluster.set_input("B", inp_b)?;
        cluster.wait_ticks_all(&ab, 20, Duration::from_secs(8))?;

        // Late joiner C joins while A and B are actively moving.
        cluster.spawn_peer("C")?;
        cluster.join_peer("C", &room)?;
        cluster.wait_steady_ticks(&abc, 3, Duration::from_secs(16), |c| {
            c.verify_mesh_structure(&abc, true)?;
            if !c.peer_view("C")?.synced_from_host {
                return Err("waiting for C RoomStateSync".to_string());
            }
            Ok(())
        })?;

        let t_motion_abc = cluster.wall_ms();
        cluster.wait_ticks_all(&abc, 18, Duration::from_secs(8))?;
        let t_stop = cluster.wall_ms();

        // Check that C observed A's and B's non-zero input while moving.
        let c_map_mid = cluster.peer_view("C")?.players_map();
        let c_saw_a_input = c_map_mid[&id_a].input == inp_a;
        let c_saw_b_input = c_map_mid[&id_b].input == inp_b;

        let w_motion = cluster.observer().analyze_window(
            "late_join_during_motion",
            &names_vec(&abc),
            t_motion_abc,
            t_stop,
            true,
            &ctx.tolerances,
        );

        cluster.stop_peer("A", true)?;
        cluster.stop_peer("B", true)?;
        cluster.wait_ticks_all(&abc, 14, Duration::from_secs(8))?;
        let t_rest_s = cluster.wall_ms();
        cluster.wait_ticks_all(&abc, 15, Duration::from_secs(8))?;
        let t_rest_e = cluster.wall_ms();
        let w_rest = cluster.observer().analyze_window(
            "post_late_join_rest",
            &names_vec(&abc),
            t_rest_s,
            t_rest_e,
            false,
            &ctx.tolerances,
        );

        let mut custom = Vec::new();
        if !c_saw_a_input || !c_saw_b_input {
            custom.push(format!(
                "late joiner C missing active inputs during motion (saw_a={c_saw_a_input}, saw_b={c_saw_b_input})"
            ));
        }

        Ok(NetRunData {
            summary: format!(
                "c_saw_inputs=({c_saw_a_input},{c_saw_b_input}), motion_max_pos={:.4}m, rest_max_pos={:.4}m",
                w_motion.pos_err_xz_m.max.unwrap_or(0.0),
                w_rest.pos_err_xz_m.max.unwrap_or(0.0),
            ),
            windows: vec![w_motion, w_rest],
            extra: serde_json::json!({ "c_saw_a_input": c_saw_a_input, "c_saw_b_input": c_saw_b_input }),
            custom_checks: custom,
        })
    })();

    finalize_net_scenario(
        "NET-04",
        "late-join-during-motion-3-peers",
        3,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_net_05(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("NET-05-late-join-during-rts-order-3-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_net_scenario(
                "NET-05",
                "late-join-during-rts-order-3-peers",
                3,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<NetRunData, String> {
        let room = ctx.unique_room("net-05");
        let ab = ["A", "B"];
        let abc = ["A", "B", "C"];
        cluster.spawn_and_join(&ab, &room)?;
        let _ = cluster.wait_for_convergence(&ab, 0.25, 4, Duration::from_secs(16))?;

        // Build room age (>15 ticks) first so late-join snapshot path triggers cleanly.
        cluster.wait_ticks_all(&ab, 18, Duration::from_secs(8))?;

        let id_a = cluster.peer_view("A")?.local_player_id.unwrap();
        let pos_a = cluster.peer_view("A")?.players_map()[&id_a].position;
        let tx = if pos_a[0] >= 0.0 { -19.0 } else { 19.0 };
        let tz = if pos_a[2] >= 0.0 { -19.0 } else { 19.0 };

        // Issue long RTS order (~28-40m across arena, takes ~3-4s) and immediately spawn late joiner C.
        cluster.move_to("A", tx, tz)?;
        let t_order = cluster.wall_ms();
        cluster.spawn_peer("C")?;
        cluster.join_peer("C", &room)?;

        cluster.wait_steady_ticks(&abc, 3, Duration::from_secs(16), |c| {
            c.verify_mesh_structure(&abc, true)?;
            if !c.peer_view("C")?.synced_from_host {
                return Err("waiting for C RoomStateSync".to_string());
            }
            Ok(())
        })?;
        let t_abc_ready = cluster.wall_ms();

        // Wait until A finishes the RTS order and clears move_target across all 3 peers.
        cluster.wait_steady_ticks(&abc, 5, Duration::from_secs(16), |c| {
            for &obs in &abc {
                let st = &c.peer_view(obs)?.players_map()[&id_a];
                let d = dist_2d(st.position, [tx, tz]);
                if d >= 0.6 || st.move_target.is_some() {
                    return Err(format!("'{obs}' sees A dist={d:.2}m target={:?}", st.move_target));
                }
            }
            Ok(())
        })?;
        let t_arrived = cluster.wall_ms();
        cluster.wait_ticks_all(&abc, 15, Duration::from_secs(8))?;
        let t_rest_end = cluster.wall_ms();

        let w_rest = cluster.observer().analyze_window(
            "post_rts_arrival_rest",
            &names_vec(&abc),
            t_arrived,
            t_rest_end,
            false,
            &ctx.tolerances,
        );

        let c_saw_target = cluster.observer().snapshots_for("C").iter().any(|s| {
            s.wall_ms >= t_order
                && s.wall_ms <= t_arrived
                && s.snapshot
                    .players
                    .iter()
                    .any(|p| p.id == id_a && p.move_target.is_some())
        });

        let mut custom = Vec::new();
        if !c_saw_target {
            custom.push(format!(
                "late joiner C never observed A's active RTS move_target (joined at {}ms, arrived at {}ms)",
                t_abc_ready, t_arrived
            ));
        }

        Ok(NetRunData {
            summary: format!(
                "c_saw_active_target={c_saw_target}, target=({tx:.1},{tz:.1}), rest_max_pos={:.4}m",
                w_rest.pos_err_xz_m.max.unwrap_or(0.0),
            ),
            windows: vec![w_rest],
            extra: serde_json::json!({ "c_saw_active_target": c_saw_target }),
            custom_checks: custom,
        })
    })();

    finalize_net_scenario(
        "NET-05",
        "late-join-during-rts-order-3-peers",
        3,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_net_06(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("NET-06-clean-leave-4-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_net_scenario(
                "NET-06",
                "clean-leave-4-peers",
                4,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<NetRunData, String> {
        let room = ctx.unique_room("net-06");
        let all = ["A", "B", "C", "D"];
        cluster.spawn_and_join(&all, &room)?;
        let host = cluster.wait_for_convergence(&all, 0.25, 4, Duration::from_secs(20))?;
        let (host_name, _) = cluster.current_host_name(&all)?;
        let leaver = all
            .iter()
            .copied()
            .find(|&n| n != host_name.as_str())
            .unwrap();
        let leaver_id = cluster.peer_view(leaver)?.local_player_id.unwrap();
        let remaining: Vec<&str> = all.iter().copied().filter(|&n| n != leaver).collect();

        cluster.leave_peer(leaver)?;
        cluster.shutdown_peer(leaver)?;

        cluster.wait_steady_ticks(&remaining, 4, Duration::from_secs(12), |c| {
            for &n in &remaining {
                if c.peer_view(n)?.players_map().contains_key(&leaver_id) {
                    return Err(format!("peer '{n}' still contains departed player"));
                }
            }
            let h = c.verify_mesh_structure(&remaining, true)?;
            if h != host {
                return Err("host unexpectedly changed on non-host leave".to_string());
            }
            Ok(())
        })?;

        let (moved, t_s, t_e) = verify_movement_replicates(
            &mut cluster,
            &remaining,
            remaining[0],
            MoveInput {
                forward: 1,
                strafe: -1,
                turn: 0,
                world_relative: true,
                aim_yaw_q: None,
            },
            20,
            14,
        )?;
        let w = cluster.observer().analyze_window(
            "post_clean_leave_rest",
            &names_vec(&remaining),
            t_s,
            t_e,
            false,
            &ctx.tolerances,
        );

        Ok(NetRunData {
            summary: format!(
                "leaver={leaver}({}) removed, post_move={moved:.2}m, rest_max_pos={:.4}m",
                short_id(leaver_id),
                w.pos_err_xz_m.max.unwrap_or(0.0),
            ),
            windows: vec![w],
            extra: serde_json::json!({ "leaver": leaver, "post_move_m": moved }),
            custom_checks: Vec::new(),
        })
    })();

    finalize_net_scenario(
        "NET-06",
        "clean-leave-4-peers",
        4,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_net_07(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("NET-07-crash-non-host-4-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_net_scenario(
                "NET-07",
                "crash-non-host-4-peers",
                4,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<NetRunData, String> {
        let room = ctx.unique_room("net-07");
        let all = ["A", "B", "C", "D"];
        cluster.spawn_and_join(&all, &room)?;
        let host = cluster.wait_for_convergence(&all, 0.25, 4, Duration::from_secs(20))?;
        let (host_name, _) = cluster.current_host_name(&all)?;
        let victim = all
            .iter()
            .copied()
            .find(|&n| n != host_name.as_str())
            .unwrap();
        let victim_id = cluster.peer_view(victim)?.local_player_id.unwrap();
        let remaining: Vec<&str> = all.iter().copied().filter(|&n| n != victim).collect();

        let t_kill = cluster.wall_ms();
        cluster.kill_peer(victim)?;

        cluster.wait_steady_ticks(&remaining, 4, Duration::from_secs(16), |c| {
            for &n in &remaining {
                if c.peer_view(n)?.players_map().contains_key(&victim_id) {
                    return Err(format!("peer '{n}' still has killed non-host"));
                }
            }
            let h = c.verify_mesh_structure(&remaining, true)?;
            if h != host {
                return Err("host unexpectedly changed on non-host crash".to_string());
            }
            Ok(())
        })?;
        let detect_ms = cluster.wall_ms().saturating_sub(t_kill);

        let (moved, t_s, t_e) = verify_movement_replicates(
            &mut cluster,
            &remaining,
            remaining[0],
            MoveInput {
                forward: -1,
                strafe: 1,
                turn: 0,
                world_relative: true,
                aim_yaw_q: None,
            },
            20,
            14,
        )?;
        let w = cluster.observer().analyze_window(
            "post_crash_rest",
            &names_vec(&remaining),
            t_s,
            t_e,
            false,
            &ctx.tolerances,
        );

        Ok(NetRunData {
            summary: format!(
                "killed non-host {victim}({}) detected in {detect_ms}ms, post_move={moved:.2}m",
                short_id(victim_id)
            ),
            windows: vec![w],
            extra: serde_json::json!({ "detect_ms": detect_ms, "post_move_m": moved }),
            custom_checks: Vec::new(),
        })
    })();

    finalize_net_scenario(
        "NET-07",
        "crash-non-host-4-peers",
        4,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_net_08(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("NET-08-crash-host-6-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_net_scenario(
                "NET-08",
                "crash-host-6-peers",
                6,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<NetRunData, String> {
        let room = ctx.unique_room("net-08");
        let all = ["A", "B", "C", "D", "E", "F"];
        cluster.spawn_and_join(&all, &room)?;
        let old_host = cluster.wait_for_convergence(&all, 0.25, 4, Duration::from_secs(24))?;
        let (host_name, _) = cluster.current_host_name(&all)?;
        let remaining: Vec<&str> = all
            .iter()
            .copied()
            .filter(|&n| n != host_name.as_str())
            .collect();

        let t_kill = cluster.wall_ms();
        cluster.kill_peer(&host_name)?;

        let new_host = cluster.wait_steady_ticks(&remaining, 4, Duration::from_secs(16), |c| {
            for &n in &remaining {
                if c.peer_view(n)?.players_map().contains_key(&old_host) {
                    return Err(format!("peer '{n}' still has killed host"));
                }
            }
            let h = c.verify_mesh_structure(&remaining, true)?;
            if h == old_host {
                return Err("new host equals killed host".to_string());
            }
            Ok(h)
        })?;
        let mig_ms = cluster.wall_ms().saturating_sub(t_kill);

        let (moved, t_s, t_e) = verify_movement_replicates(
            &mut cluster,
            &remaining,
            remaining[0],
            MoveInput {
                forward: 1,
                strafe: 1,
                turn: 0,
                world_relative: true,
                aim_yaw_q: None,
            },
            20,
            14,
        )?;
        let w = cluster.observer().analyze_window(
            "post_host_crash_rest",
            &names_vec(&remaining),
            t_s,
            t_e,
            false,
            &ctx.tolerances,
        );

        Ok(NetRunData {
            summary: format!(
                "killed host {host_name}({})->{} in {mig_ms}ms, post_move={moved:.2}m",
                short_id(old_host),
                short_id(new_host)
            ),
            windows: vec![w],
            extra: serde_json::json!({ "host_migration_ms": mig_ms, "post_move_m": moved }),
            custom_checks: Vec::new(),
        })
    })();

    finalize_net_scenario(
        "NET-08",
        "crash-host-6-peers",
        6,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_net_09(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("NET-09-rejoin-3-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_net_scenario(
                "NET-09",
                "rejoin-3-peers",
                3,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<NetRunData, String> {
        let room = ctx.unique_room("net-09");
        let abc = ["A", "B", "C"];
        let ab = ["A", "B"];
        cluster.spawn_and_join(&abc, &room)?;
        let _ = cluster.wait_for_convergence(&abc, 0.25, 4, Duration::from_secs(18))?;

        let old_c_id = cluster.peer_view("C")?.local_player_id.unwrap();
        let id_a = cluster.peer_view("A")?.local_player_id.unwrap();

        // Advance room state before C leaves.
        cluster.set_input(
            "A",
            MoveInput {
                forward: 1,
                strafe: 0,
                turn: 0,
                world_relative: true,
                aim_yaw_q: None,
            },
        )?;
        cluster.wait_ticks_all(&abc, 20, Duration::from_secs(8))?;
        cluster.stop_peer("A", true)?;
        cluster.wait_ticks_all(&abc, 12, Duration::from_secs(8))?;
        let moved_a_pos = cluster.peer_view("A")?.players_map()[&id_a].position;

        // C leaves cleanly and shuts down.
        cluster.leave_peer("C")?;
        cluster.shutdown_peer("C")?;
        cluster.wait_steady_ticks(&ab, 4, Duration::from_secs(12), |c| {
            for &n in &ab {
                if c.peer_view(n)?.players_map().contains_key(&old_c_id) {
                    return Err(format!("'{n}' still has old C"));
                }
            }
            c.verify_mesh_structure(&ab, true)?;
            Ok(())
        })?;

        // Rejoin with a brand-new peer identity (`C2`).
        let abc2 = ["A", "B", "C2"];
        cluster.spawn_peer("C2")?;
        cluster.join_peer("C2", &room)?;
        let _ = cluster.wait_for_convergence(&abc2, 0.35, 4, Duration::from_secs(16))?;

        let new_c_id = cluster.peer_view("C2")?.local_player_id.unwrap();
        let c2_view_a = cluster.peer_view("C2")?.players_map()[&id_a].position;
        let err_a = dist_xz(c2_view_a, moved_a_pos);

        let t_s = cluster.wall_ms();
        cluster.wait_ticks_all(&abc2, 15, Duration::from_secs(8))?;
        let t_e = cluster.wall_ms();
        let w = cluster.observer().analyze_window(
            "post_rejoin_rest",
            &names_vec(&abc2),
            t_s,
            t_e,
            false,
            &ctx.tolerances,
        );

        let mut custom = Vec::new();
        if new_c_id == old_c_id {
            custom.push("rejoined peer unexpectedly received identical PlayerId".to_string());
        }
        for &n in &abc2 {
            if cluster.peer_view(n)?.players_map().contains_key(&old_c_id) {
                custom.push(format!("stale old C entry still present on '{n}'"));
            }
        }
        if err_a >= 0.35 {
            custom.push(format!("rejoined C2 saw stale A pose: err={err_a:.3}m"));
        }

        Ok(NetRunData {
            summary: format!(
                "rejoined C({}) -> C2({}), err_a={err_a:.4}m",
                short_id(old_c_id),
                short_id(new_c_id)
            ),
            windows: vec![w],
            extra: serde_json::json!({ "old_c_id": old_c_id, "new_c_id": new_c_id, "err_a_m": err_a }),
            custom_checks: custom,
        })
    })();

    finalize_net_scenario(
        "NET-09",
        "rejoin-3-peers",
        3,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_net_10(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("NET-10-room-isolation-3-plus-3");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_net_scenario(
                "NET-10",
                "room-isolation-3-plus-3",
                6,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<NetRunData, String> {
        let room_alpha = ctx.unique_room("net-10-alpha");
        let room_beta = ctx.unique_room("net-10-beta");
        let alpha = ["A1", "B1", "C1"];
        let beta = ["A2", "B2", "C2"];

        cluster.spawn_and_join(&alpha, &room_alpha)?;
        cluster.spawn_and_join(&beta, &room_beta)?;

        let host_a = cluster.wait_for_convergence(&alpha, 0.25, 4, Duration::from_secs(20))?;
        let host_b = cluster.wait_for_convergence(&beta, 0.25, 4, Duration::from_secs(20))?;

        // Drive movement in alpha and RTS orders in beta simultaneously.
        cluster.set_input(
            "A1",
            MoveInput {
                forward: 1,
                strafe: 1,
                turn: 0,
                world_relative: true,
                aim_yaw_q: None,
            },
        )?;
        cluster.move_to("A2", 6.0, -6.0)?;
        cluster.wait_ticks_all(&["A1", "B1", "C1", "A2", "B2", "C2"], 20, Duration::from_secs(10))?;
        cluster.stop_peer("A1", true)?;
        cluster.wait_ticks_all(&["A1", "B1", "C1", "A2", "B2", "C2"], 16, Duration::from_secs(10))?;

        let t_s = cluster.wall_ms();
        cluster.wait_ticks_all(&["A1", "B1", "C1", "A2", "B2", "C2"], 15, Duration::from_secs(10))?;
        let t_e = cluster.wall_ms();

        let w_alpha = cluster.observer().analyze_window(
            "room_alpha_rest",
            &names_vec(&alpha),
            t_s,
            t_e,
            false,
            &ctx.tolerances,
        );
        let w_beta = cluster.observer().analyze_window(
            "room_beta_rest",
            &names_vec(&beta),
            t_s,
            t_e,
            false,
            &ctx.tolerances,
        );

        let alpha_ids: BTreeSet<PlayerId> = alpha
            .iter()
            .map(|n| cluster.peer_view(n).unwrap().local_player_id.unwrap())
            .collect();
        let beta_ids: BTreeSet<PlayerId> = beta
            .iter()
            .map(|n| cluster.peer_view(n).unwrap().local_player_id.unwrap())
            .collect();

        let mut custom = Vec::new();
        for &n in &alpha {
            let v = cluster.peer_view(n)?;
            for pid in v.players_map().keys() {
                if beta_ids.contains(pid) {
                    custom.push(format!("alpha peer '{n}' saw beta player {}", short_id(*pid)));
                }
            }
            for pid in &v.connected_player_ids {
                if beta_ids.contains(pid) {
                    custom.push(format!("alpha peer '{n}' connected to beta peer {}", short_id(*pid)));
                }
            }
        }
        for &n in &beta {
            let v = cluster.peer_view(n)?;
            for pid in v.players_map().keys() {
                if alpha_ids.contains(pid) {
                    custom.push(format!("beta peer '{n}' saw alpha player {}", short_id(*pid)));
                }
            }
            for pid in &v.connected_player_ids {
                if alpha_ids.contains(pid) {
                    custom.push(format!("beta peer '{n}' connected to alpha peer {}", short_id(*pid)));
                }
            }
        }

        Ok(NetRunData {
            summary: format!(
                "isolated rooms on 1 signaling: alpha_host={}, beta_host={}, cross_leaks=0",
                short_id(host_a),
                short_id(host_b)
            ),
            windows: vec![w_alpha, w_beta],
            extra: serde_json::json!({ "host_alpha": host_a, "host_beta": host_b }),
            custom_checks: custom,
        })
    })();

    finalize_net_scenario(
        "NET-10",
        "room-isolation-3-plus-3",
        6,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_net_11(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("NET-11-sequential-host-migrations-6-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_net_scenario(
                "NET-11",
                "sequential-host-migrations-6-peers",
                6,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<NetRunData, String> {
        let room = ctx.unique_room("net-11");
        let mut alive: Vec<&str> = vec!["A", "B", "C", "D", "E", "F"];
        cluster.spawn_and_join(&alive, &room)?;
        let _ = cluster.wait_for_convergence(&alive, 0.25, 4, Duration::from_secs(24))?;

        let mut windows = Vec::new();
        let mut mig_times = Vec::new();
        let mut custom = Vec::new();

        // Perform 3 consecutive host SIGKILLs (6 -> 5 -> 4 -> 3 peers).
        for step in 1..=3usize {
            let (host_name, old_host) = cluster.current_host_name(&alive)?;
            alive.retain(|&n| n != host_name.as_str());

            let t_kill = cluster.wall_ms();
            cluster.kill_peer(&host_name)?;

            let new_host = cluster.wait_steady_ticks(&alive, 3, Duration::from_secs(16), |c| {
                for &n in &alive {
                    if c.peer_view(n)?.players_map().contains_key(&old_host) {
                        return Err(format!("step {step}: peer '{n}' still has killed host"));
                    }
                }
                let h = c.verify_mesh_structure(&alive, true)?;
                if h == old_host {
                    return Err(format!("step {step}: elected host still old host"));
                }
                Ok(h)
            })?;
            let mig_ms = cluster.wall_ms().saturating_sub(t_kill);
            mig_times.push(mig_ms);

            // Wait for fresh periodic StateHashCheck under the newly elected host (~35 ticks).
            let t_s = cluster.wall_ms();
            cluster.wait_until(Duration::from_secs(10), |c| {
                let all_synced = alive.iter().all(|&n| {
                    c.peer_view(n)
                        .is_ok_and(|v| v.is_host || v.sync_status == SyncStatus::Synced)
                });
                if all_synced {
                    Ok(Some(()))
                } else {
                    Err(format!(
                        "step {step}: waiting for non-hosts to reach Synced under new host {}",
                        short_id(new_host)
                    ))
                }
            })?;
            let t_e = cluster.wall_ms();
            windows.push(cluster.observer().analyze_window(
                &format!("after_migration_{step}"),
                &names_vec(&alive),
                t_s,
                t_e,
                false,
                &ctx.tolerances,
            ));
        }

        // Verify post-cascade movement works across remaining 3 peers.
        let (_, t_s, t_e) = verify_movement_replicates(
            &mut cluster,
            &alive,
            alive[0],
            MoveInput {
                forward: 1,
                strafe: -1,
                turn: 0,
                world_relative: true,
                aim_yaw_q: None,
            },
            18,
            14,
        )?;
        windows.push(cluster.observer().analyze_window(
            "post_3rd_migration_move_rest",
            &names_vec(&alive),
            t_s,
            t_e,
            false,
            &ctx.tolerances,
        ));

        if mig_times.len() != 3 {
            custom.push("expected 3 host migrations".to_string());
        }

        Ok(NetRunData {
            summary: format!(
                "3 consecutive host migrations (6->5->4->3): {:?}ms, all reached Synced",
                mig_times
            ),
            windows,
            extra: serde_json::json!({ "migration_ms": mig_times }),
            custom_checks: custom,
        })
    })();

    finalize_net_scenario(
        "NET-11",
        "sequential-host-migrations-6-peers",
        6,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}

fn run_net_12(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("NET-12-signaling-kill-4-peers");
    let mut cluster = match Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone()) {
        Ok(c) => c,
        Err(e) => {
            return finalize_net_scenario(
                "NET-12",
                "signaling-kill-4-peers",
                4,
                ctx,
                t0,
                art_dir,
                None,
                Err(e),
            );
        }
    };

    let res = (|| -> Result<NetRunData, String> {
        let room = ctx.unique_room("net-12");
        let names = ["A", "B", "C", "D"];
        let nv = names_vec(&names);
        cluster.spawn_and_join(&names, &room)?;
        let _ = cluster.wait_for_convergence(&names, 0.25, 4, Duration::from_secs(20))?;

        let sig_connected_before_kill = names.iter().all(|&n| {
            cluster
                .peer_view(n)
                .is_ok_and(|v| v.signaling_status == SignalingStatus::Connected)
        });

        // Kill signaling server process after 4-peer full-mesh is established.
        cluster.kill_signaling()?;
        cluster.mark_phase("signaling_killed");
        // Allow peers to observe signaling WebSocket closure.
        cluster.run_for_duration(Duration::from_millis(800), |_, _| Ok(()))?;

        let mut peer_states_after_kill = BTreeMap::new();
        for &n in &names {
            let v = cluster.peer_view(n)?;
            peer_states_after_kill.insert(
                n.to_string(),
                serde_json::json!({
                    "net_state": v.net_state,
                    "net_error": v.net_error,
                    "signaling_status": v.signaling_status,
                    "signaling_error": v.signaling_error,
                    "peer_count": v.peer_count,
                    "players": v.players_map().len(),
                }),
            );
        }

        // Check 1: Active DataChannels & state replication continue despite signaling loss.
        let mover = "A";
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
        // Note: use run_for_duration instead of wait_ticks_all so net_error on signaling doesn't abort
        // before we actually measure whether DataChannels replicated the movement!
        cluster.run_for_duration(Duration::from_millis(1600), |_, _| Ok(()))?;
        cluster.stop_peer(mover, true)?;
        cluster.run_for_duration(Duration::from_millis(1200), |_, _| Ok(()))?;

        let t_rest_s = cluster.wall_ms();
        cluster.run_for_duration(Duration::from_millis(2000), |_, _| Ok(()))?;
        let t_rest_e = cluster.wall_ms();

        let end_pos = cluster.peer_view(mover)?.players_map()[&mover_id].position;
        let moved = dist_xz(start_pos, end_pos);
        let mut max_remote_err = 0.0f64;
        for &n in &names {
            if n == mover {
                continue;
            }
            if let Some(p) = cluster.peer_view(n)?.players_map().get(&mover_id) {
                max_remote_err = max_remote_err.max(dist_xz(end_pos, p.position));
            } else {
                max_remote_err = f64::INFINITY;
            }
        }
        let active_channels_ok = moved >= 2.0
            && max_remote_err < 0.35
            && names
                .iter()
                .all(|&n| cluster.peer_view(n).is_ok_and(|v| v.peer_count == 3));

        let w_post = cluster.observer().analyze_window(
            "post_signaling_kill_rest",
            &nv,
            t_rest_s,
            t_rest_e,
            false,
            &ctx.tolerances,
        );

        // Check 2: Newcomer E attempting to join while signaling is dead must NOT connect,
        // and must NOT disturb the existing 4-peer room.
        cluster.spawn_peer("E")?;
        cluster.join_peer("E", &room)?;
        let e_deadline = Instant::now() + Duration::from_millis(4500);
        while Instant::now() < e_deadline {
            cluster.poll_once()?;
            if cluster
                .peer_view("E")
                .is_ok_and(|v| v.net_state == NetConnectionState::Error)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let e_view = cluster.peer_view("E")?;
        let new_join_blocked_cleanly = e_view.peer_count == 0
            && e_view.net_state != NetConnectionState::Connected
            && e_view.signaling_status != SignalingStatus::Connected;
        let e_state_diag = serde_json::json!({
            "net_state": e_view.net_state,
            "net_error": e_view.net_error,
            "signaling_status": e_view.signaling_status,
            "signaling_error": e_view.signaling_error,
            "peer_count": e_view.peer_count,
        });
        let _ = cluster.shutdown_peer("E");

        // Check 3: Signaling loss diagnostic surfaced via dedicated SignalingStatus::Lost
        // while existing sessions stay Connected without fatal room error.
        let signaling_loss_surfaced = names.iter().all(|&n| {
            cluster.peer_view(n).is_ok_and(|v| {
                v.signaling_status == SignalingStatus::Lost && v.signaling_error.is_some()
            })
        });
        let sessions_still_online = names.iter().all(|&n| {
            cluster.peer_view(n).is_ok_and(|v| {
                v.net_state == NetConnectionState::Connected
                    && v.net_error.is_none()
                    && v.peer_count == 3
            })
        });

        let mut custom = Vec::new();
        if !sig_connected_before_kill {
            custom.push("peers did not report SignalingStatus::Connected before signaling kill".to_string());
        }
        if !active_channels_ok {
            custom.push(format!(
                "active WebRTC channels stopped replicating after signaling kill (moved={moved:.2}m, max_remote_err={max_remote_err:.3}m)"
            ));
        }
        if !sessions_still_online {
            custom.push(
                "existing sessions dropped out of Connected state or raised fatal net_error on signaling kill"
                    .to_string(),
            );
        }
        if !signaling_loss_surfaced {
            custom.push(
                "signaling loss was not surfaced via SignalingStatus::Lost + signaling_error"
                    .to_string(),
            );
        }
        if !new_join_blocked_cleanly {
            custom.push("newcomer E unexpectedly connected after signaling kill".to_string());
        }

        Ok(NetRunData {
            summary: format!(
                "active_channels_ok={active_channels_ok} (moved={moved:.2}m, err={max_remote_err:.3}m), sessions_online={sessions_still_online}, sig_lost_diag={signaling_loss_surfaced}, new_join_blocked={new_join_blocked_cleanly}"
            ),
            windows: vec![w_post],
            extra: serde_json::json!({
                "sig_connected_before_kill": sig_connected_before_kill,
                "active_channels_ok": active_channels_ok,
                "sessions_still_online": sessions_still_online,
                "signaling_loss_surfaced": signaling_loss_surfaced,
                "new_join_blocked_cleanly": new_join_blocked_cleanly,
                "moved_m": moved,
                "max_remote_err_m": max_remote_err,
                "peer_states_after_kill": peer_states_after_kill,
                "newcomer_e": e_state_diag,
            }),
            custom_checks: custom,
        })
    })();

    finalize_net_scenario(
        "NET-12",
        "signaling-kill-4-peers",
        4,
        ctx,
        t0,
        art_dir,
        Some(cluster),
        res,
    )
}
