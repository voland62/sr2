use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sr2_protocol::{MoveInput, PlayerId};

use crate::assertions::{
    DeterminismVerdict, RealtimeReplicationVerdict, RoomStructureVerdict, WindowAnalysis,
    evaluate_realtime_replication, evaluate_room_structure, verify_simulation_determinism_control,
};
use crate::bot::{short_id, walk_pattern_input};
use crate::cluster::Cluster;
use crate::observer::PeerHashCheckReport;
use crate::scenarios::{
    ScenarioContext, ScenarioOutcome, ScenarioSpec, ScenarioStatus, ScenarioSuite,
};

const AB_OBSERVE_SECS: u64 = 4;
const ABC_OBSERVE_SECS: u64 = 9;
const POST_MIGRATION_OBSERVE_SECS: u64 = 9;

pub fn scenarios() -> Vec<ScenarioSpec> {
    vec![ScenarioSpec {
        id: "REPRO-01",
        name: "desync-repro",
        aliases: &["desync_repro"],
        suite: ScenarioSuite::Repro,
        peer_count: 3,
        requires_process_mode: true,
        description: "Paired 3-process baseline (idle vs --walk): A+B -> +4s C -> +9s SIGKILL host -> +9s observe.",
        run: run_desync_repro,
    }]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VariantReport {
    variant: String,
    moving_peers: Vec<String>,
    room_id: String,
    ab_host: PlayerId,
    abc_host: PlayerId,
    killed_host_name: String,
    killed_host_id: PlayerId,
    post_migration_host_id: PlayerId,
    host_migration_ms: u64,
    surviving_peers: Vec<String>,
    peer_identities: BTreeMap<String, Option<PlayerId>>,
    room_structure: RoomStructureVerdict,
    replication: RealtimeReplicationVerdict,
    windows: Vec<WindowAnalysis>,
    hash_checks: BTreeMap<String, PeerHashCheckReport>,
    determinism_control: Option<DeterminismVerdict>,
    first_divergence_saved: bool,
    artifact_dir: Option<String>,
}

fn run_single_variant(
    ctx: &ScenarioContext,
    variant_name: &str,
    walk_ab: bool,
) -> Result<VariantReport, String> {
    let art_dir: Option<PathBuf> = ctx
        .artifact_dir
        .as_ref()
        .map(|d| d.join("desync-repro").join(variant_name));
    let mut cluster = Cluster::new(ctx.mode, ctx.tick_rate_hz, art_dir.clone())?;
    let room = ctx.unique_room(&format!("repro-{variant_name}"));
    let ab = ["A", "B"];
    let abc = ["A", "B", "C"];

    // 1. Launch A and B, wait until both are ready & converged.
    cluster.spawn_and_join(&ab, &room)?;
    let ab_host = cluster.wait_for_convergence(&ab, 0.35, 4, Duration::from_secs(16))?;
    let t_ab_ready = cluster.wall_ms();
    cluster.mark_phase("ab_ready");

    let walk_clock_start = Instant::now();
    let mut last_sent_walk_a: Option<MoveInput> = None;
    let mut last_sent_walk_b: Option<MoveInput> = None;

    let mut apply_walk_if_enabled = |c: &mut Cluster, active_a: bool, active_b: bool| -> Result<(), String> {
        if !walk_ab {
            return Ok(());
        }
        let inp = walk_pattern_input(walk_clock_start.elapsed().as_secs_f32());
        if active_a && last_sent_walk_a != Some(inp) {
            c.set_input("A", inp)?;
            last_sent_walk_a = Some(inp);
        }
        if active_b && last_sent_walk_b != Some(inp) {
            c.set_input("B", inp)?;
            last_sent_walk_b = Some(inp);
        }
        Ok(())
    };

    // 2. Run 4 seconds after A+B readiness (A and B walk in `walk` variant).
    apply_walk_if_enabled(&mut cluster, true, true)?;
    cluster.run_for_duration(Duration::from_secs(AB_OBSERVE_SECS), |c, _| {
        apply_walk_if_enabled(c, true, true)
    })?;
    let t_pre_late_join_end = cluster.wall_ms();
    cluster.mark_phase("pre_late_join_end");

    // 3. Spawn stationary late joiner C while A & B continue uninterrupted.
    cluster.spawn_peer("C")?;
    cluster.join_peer("C", &room)?;

    // Wait for structural readiness of A+B+C (3 peers, N-1=2 connections, agreed host, distinct colors)
    // WITHOUT stopping A and B in the walk variant.
    let abc_ready_deadline = Instant::now() + Duration::from_secs(18);
    let mut steady_ticks = 0u64;
    let mut last_ticks: BTreeMap<&str, u64> = BTreeMap::new();
    let mut last_err = String::from("waiting for C to join A+B");
    let abc_host = loop {
        if Instant::now() >= abc_ready_deadline {
            return Err(format!(
                "[{variant_name}] timed out waiting for A+B+C readiness: {last_err}"
            ));
        }
        cluster.poll_once()?;
        apply_walk_if_enabled(&mut cluster, true, true)?;

        match cluster.verify_mesh_structure(&abc, true) {
            Ok(host) => {
                // Also verify C has caught up on tick (synced_from_host) when late joining.
                let c_synced = cluster.peer_view("C")?.synced_from_host;
                if !c_synced {
                    steady_ticks = 0;
                    last_err = "C connected but has not applied host RoomStateSync yet".to_string();
                } else {
                    let all_advanced = abc.iter().all(|&n| {
                        cluster
                            .peer_view(n)
                            .is_ok_and(|v| v.tick > *last_ticks.get(n).unwrap_or(&0))
                    });
                    if all_advanced {
                        for &n in &abc {
                            if let Ok(v) = cluster.peer_view(n) {
                                last_ticks.insert(n, v.tick);
                            }
                        }
                        steady_ticks += 1;
                        if steady_ticks >= 3 {
                            break host;
                        }
                    }
                }
            }
            Err(e) => {
                steady_ticks = 0;
                last_err = e;
            }
        }
        std::thread::sleep(Duration::from_millis(12));
    };

    let t_abc_ready = cluster.wall_ms();
    cluster.mark_phase("abc_ready");

    // Capture a mid-match snapshot for the standalone bit-exact determinism control.
    let determinism_control = cluster
        .peer_view("A")
        .ok()
        .and_then(|v| v.latest_snapshot.as_ref())
        .map(|snap| verify_simulation_determinism_control(snap, 30));

    // Record identities before host kill.
    let mut peer_identities = BTreeMap::new();
    for &n in &abc {
        peer_identities.insert(n.to_string(), cluster.peer_view(n)?.local_player_id);
    }

    // 4. Observe A+B+C for 9 seconds after readiness.
    cluster.run_for_duration(Duration::from_secs(ABC_OBSERVE_SECS), |c, _| {
        apply_walk_if_enabled(c, true, true)
    })?;
    let t_pre_host_kill = cluster.wall_ms();
    cluster.mark_phase("pre_host_kill");

    // 5. Identify actual current host and SIGKILL it without `leave`.
    let (killed_host_name, killed_host_id) = cluster.current_host_name(&abc)?;
    let surviving: Vec<&str> = abc
        .iter()
        .copied()
        .filter(|&n| n != killed_host_name.as_str())
        .collect();
    let a_alive = surviving.contains(&"A");
    let b_alive = surviving.contains(&"B");

    let kill_wall_ms = cluster.wall_ms();
    cluster.kill_peer(&killed_host_name)?;
    cluster.mark_phase("host_killed");

    // 6. Wait for surviving 2 peers to drop old host and elect single new host.
    let mig_deadline = Instant::now() + Duration::from_secs(16);
    let mut mig_steady = 0u64;
    let mut mig_last_ticks: BTreeMap<&str, u64> = BTreeMap::new();
    let mut mig_err = String::from("waiting for host migration");
    let post_migration_host_id = loop {
        if Instant::now() >= mig_deadline {
            return Err(format!(
                "[{variant_name}] host migration timed out after killing {killed_host_name} ({}): {mig_err}",
                short_id(killed_host_id)
            ));
        }
        cluster.poll_once()?;
        apply_walk_if_enabled(&mut cluster, a_alive, b_alive)?;

        let old_gone = surviving.iter().all(|&n| {
            cluster
                .peer_view(n)
                .is_ok_and(|v| !v.players_map().contains_key(&killed_host_id))
        });
        if !old_gone {
            mig_steady = 0;
            mig_err = format!("old host {} still in roster", short_id(killed_host_id));
        } else {
            match cluster.verify_mesh_structure(&surviving, true) {
                Ok(new_host) if new_host != killed_host_id => {
                    let all_advanced = surviving.iter().all(|&n| {
                        cluster
                            .peer_view(n)
                            .is_ok_and(|v| v.tick > *mig_last_ticks.get(n).unwrap_or(&0))
                    });
                    if all_advanced {
                        for &n in &surviving {
                            if let Ok(v) = cluster.peer_view(n) {
                                mig_last_ticks.insert(n, v.tick);
                            }
                        }
                        mig_steady += 1;
                        if mig_steady >= 3 {
                            break new_host;
                        }
                    }
                }
                Ok(_) => {
                    mig_steady = 0;
                    mig_err = "elected host is still killed host".to_string();
                }
                Err(e) => {
                    mig_steady = 0;
                    mig_err = e;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(12));
    };

    let t_post_mig_ready = cluster.wall_ms();
    let host_migration_ms = t_post_mig_ready.saturating_sub(kill_wall_ms);
    cluster.mark_phase("post_migration_ready");

    // 7. Observe remaining 2 peers for 9 seconds after post-migration readiness.
    cluster.run_for_duration(Duration::from_secs(POST_MIGRATION_OBSERVE_SECS), |c, _| {
        apply_walk_if_enabled(c, a_alive, b_alive)
    })?;
    let t_end = cluster.wall_ms();
    cluster.mark_phase("end");

    // Analyze all three windows independently across all active peer pairs.
    let ab_vec = vec!["A".to_string(), "B".to_string()];
    let abc_vec = vec!["A".to_string(), "B".to_string(), "C".to_string()];
    let surv_vec: Vec<String> = surviving.iter().map(|s| s.to_string()).collect();

    let w_pre_late = cluster.observer().analyze_window(
        "pre_late_join",
        &ab_vec,
        t_ab_ready,
        t_pre_late_join_end,
        walk_ab,
        &ctx.tolerances,
    );
    let w_abc = cluster.observer().analyze_window(
        "during_3_peers",
        &abc_vec,
        t_abc_ready,
        t_pre_host_kill,
        walk_ab,
        &ctx.tolerances,
    );
    let w_post_mig = cluster.observer().analyze_window(
        "post_migration",
        &surv_vec,
        t_post_mig_ready,
        t_end,
        walk_ab,
        &ctx.tolerances,
    );

    let windows = vec![w_pre_late, w_abc, w_post_mig];
    let room_structure = evaluate_room_structure(&windows);
    let replication = evaluate_realtime_replication(&windows, &ctx.tolerances);
    let first_div = cluster
        .observer()
        .write_first_divergence_if_any(&format!("desync-repro/{variant_name}"), &windows)?;
    let hash_checks = cluster.observer().hash_reports();

    let report = VariantReport {
        variant: variant_name.to_string(),
        moving_peers: if walk_ab {
            vec!["A".to_string(), "B".to_string()]
        } else {
            Vec::new()
        },
        room_id: room,
        ab_host,
        abc_host,
        killed_host_name,
        killed_host_id,
        post_migration_host_id,
        host_migration_ms,
        surviving_peers: surv_vec,
        peer_identities,
        room_structure,
        replication,
        windows,
        hash_checks,
        determinism_control,
        first_divergence_saved: first_div.is_some(),
        artifact_dir: art_dir.as_ref().map(|p| p.display().to_string()),
    };

    cluster.observer_mut().flush();
    cluster
        .observer()
        .write_json_artifact("variant-report.json", &report)?;

    Ok(report)
}

fn summarize_variant(r: &VariantReport) -> String {
    let max_pos = r
        .windows
        .iter()
        .filter_map(|w| w.pos_err_xz_m.max)
        .fold(0.0f64, f64::max);
    let total_exact_diff_ticks: usize = r.windows.iter().map(|w| w.exact_diff_ticks).sum();
    let total_shared_ticks: usize = r.windows.iter().map(|w| w.shared_ticks_compared).sum();
    let hc_sent: u64 = r.hash_checks.values().map(|h| h.sent).sum();
    let hc_recv: u64 = r.hash_checks.values().map(|h| h.received).sum();
    let hc_matched: u64 = r.hash_checks.values().map(|h| h.matched_tick).sum();
    let hc_eq: u64 = r.hash_checks.values().map(|h| h.equal).sum();
    let hc_neq: u64 = r.hash_checks.values().map(|h| h.mismatched).sum();
    let desync_1s: u64 = r
        .hash_checks
        .values()
        .map(|h| h.one_sec_samples_desync)
        .sum();
    let total_1s: u64 = r
        .hash_checks
        .values()
        .map(|h| h.one_sec_samples_total)
        .sum();

    format!(
        "{}: killed={}({})->{} in {}ms, shared_ticks={}, exact_diff_ticks={}, max_pos_err={:.4}m, hash_checks(sent={}, recv={}, matched={}, eq={}, neq={}), 1s_desync={}/{}",
        r.variant,
        r.killed_host_name,
        short_id(r.killed_host_id),
        short_id(r.post_migration_host_id),
        r.host_migration_ms,
        total_shared_ticks,
        total_exact_diff_ticks,
        max_pos,
        hc_sent,
        hc_recv,
        hc_matched,
        hc_eq,
        hc_neq,
        desync_1s,
        total_1s,
    )
}

fn run_desync_repro(ctx: &ScenarioContext) -> ScenarioOutcome {
    let t0 = Instant::now();
    let art_dir = ctx.scenario_artifact_dir("desync-repro");

    let idle_res = run_single_variant(ctx, "idle", false);
    let walk_res = run_single_variant(ctx, "walk", true);

    let duration_secs = t0.elapsed().as_secs_f64();
    let artifact_str = art_dir.as_ref().map(|p| p.display().to_string());

    match (idle_res, walk_res) {
        (Ok(idle), Ok(walk)) => {
            let idle_sum = summarize_variant(&idle);
            let walk_sum = summarize_variant(&walk);

            let mut combined_windows = Vec::new();
            for mut w in idle.windows.clone() {
                w.window_name = format!("idle/{}", w.window_name);
                combined_windows.push(w);
            }
            for mut w in walk.windows.clone() {
                w.window_name = format!("walk/{}", w.window_name);
                combined_windows.push(w);
            }

            let mut combined_hc = BTreeMap::new();
            for (k, v) in &idle.hash_checks {
                combined_hc.insert(format!("idle/{k}"), v.clone());
            }
            for (k, v) in &walk.hash_checks {
                combined_hc.insert(format!("walk/{k}"), v.clone());
            }

            // Evaluate all three verdict layers independently (no false PASS).
            let room_structure = evaluate_room_structure(&combined_windows);
            let replication = evaluate_realtime_replication(&combined_windows, &ctx.tolerances);

            let det_idle_ok = idle
                .determinism_control
                .as_ref()
                .is_some_and(|d| d.evaluated && d.passed == Some(true));
            let det_walk_ok = walk
                .determinism_control
                .as_ref()
                .is_some_and(|d| d.evaluated && d.passed == Some(true));
            let det_ok = det_idle_ok && det_walk_ok;
            let total_det_ticks = idle
                .determinism_control
                .as_ref()
                .map_or(0, |d| d.ticks_checked)
                + walk
                    .determinism_control
                    .as_ref()
                    .map_or(0, |d| d.ticks_checked);
            let det_first_diff = idle
                .determinism_control
                .as_ref()
                .and_then(|d| d.first_diff.clone())
                .or_else(|| {
                    walk.determinism_control
                        .as_ref()
                        .and_then(|d| d.first_diff.clone())
                });
            let determinism = DeterminismVerdict {
                evaluated: idle.determinism_control.is_some() && walk.determinism_control.is_some(),
                passed: Some(det_ok),
                ticks_checked: total_det_ticks,
                first_diff: det_first_diff,
                details: format!("idle_det_ok={det_idle_ok}, walk_det_ok={det_walk_ok}"),
            };

            let mut failure_reasons = Vec::new();
            if !room_structure.passed {
                failure_reasons.push(format!("room_structure: {}", room_structure.details));
            }
            if !replication.passed {
                failure_reasons.push(format!("replication: {}", replication.details));
            }
            if !det_ok {
                failure_reasons.push(format!("determinism: {}", determinism.details));
            }

            let passed = failure_reasons.is_empty();
            let error = if passed {
                None
            } else {
                Some(failure_reasons.join(" | "))
            };

            ScenarioOutcome {
                id: "REPRO-01".to_string(),
                name: "desync-repro".to_string(),
                suite: ScenarioSuite::Repro,
                mode: ctx.mode,
                iteration: ctx.iteration,
                seed: ctx.seed,
                peers_expected: 3,
                status: if passed {
                    ScenarioStatus::Pass
                } else {
                    ScenarioStatus::Fail
                },
                duration_secs,
                summary: format!("{idle_sum} || {walk_sum}"),
                error,
                artifact_dir: artifact_str,
                room_structure: Some(room_structure),
                replication: Some(replication),
                determinism: Some(determinism),
                windows: combined_windows,
                hash_checks: combined_hc,
                extra: serde_json::json!({
                    "idle": idle,
                    "walk": walk,
                }),
            }
        }
        (Err(e), _) | (_, Err(e)) => ScenarioOutcome {
            id: "REPRO-01".to_string(),
            name: "desync-repro".to_string(),
            suite: ScenarioSuite::Repro,
            mode: ctx.mode,
            iteration: ctx.iteration,
            seed: ctx.seed,
            peers_expected: 3,
            status: ScenarioStatus::Fail,
            duration_secs,
            summary: String::new(),
            error: Some(e),
            artifact_dir: artifact_str,
            room_structure: None,
            replication: None,
            determinism: None,
            windows: Vec::new(),
            hash_checks: BTreeMap::new(),
            extra: serde_json::Value::Null,
        },
    }
}
