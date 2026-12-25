use std::collections::BTreeSet;
use std::env;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use sr2_networking::ArenaNetSession;
use sr2_networking::signaling::spawn_signaling_server;
use sr2_protocol::{
    DEFAULT_ROOM_ID, DEFAULT_SIGNALING_URL, MoveInput, NetConnectionState, PlayerId,
};
use sr2_simulation::wrap_angle;

const TICK_RATE_HZ: u32 = 15;
const POLL_INTERVAL: Duration = Duration::from_millis(15);
const MAX_FRAME_DT: f32 = 0.1;

type ScenarioFn = fn(&str) -> Result<String, String>;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();

    if args.is_empty() {
        return run_suite(None);
    }

    match args[0].as_str() {
        "-h" | "--help" | "help" => {
            print_usage();
            ExitCode::SUCCESS
        }
        "suite" => {
            let filter = args.get(1).map(String::as_str).filter(|s| !s.is_empty());
            run_suite(filter)
        }
        "bot" => run_bot(&args[1..]),
        other => {
            // Allow `sr2-p2p-harness <filter>` shorthand for suite mode
            if other.starts_with('-') {
                eprintln!("Unknown option: {other}");
                print_usage();
                ExitCode::FAILURE
            } else {
                run_suite(Some(other))
            }
        }
    }
}

fn print_usage() {
    println!("sr2-p2p-harness — Dedicated headless WebRTC P2P E2E harness (zero-Bevy)");
    println!();
    println!("Usage:");
    println!("  sr2-p2p-harness [suite [filter]]");
    println!("      Spawns a local signaling server and runs all 6 WebRTC E2E scenarios.");
    println!();
    println!("  sr2-p2p-harness bot --room <id> [--signaling <url>] [--walk]");
    println!("      Connects a headless bot peer to a live room at 15 Hz.");
    println!("      Defaults: --room {DEFAULT_ROOM_ID}, --signaling {DEFAULT_SIGNALING_URL}");
}

fn run_suite(filter: Option<&str>) -> ExitCode {
    let addr = match spawn_signaling_server("127.0.0.1:0") {
        Ok(addr) => addr,
        Err(err) => {
            eprintln!("[FAIL] Failed to spawn local signaling server: {err}");
            return ExitCode::FAILURE;
        }
    };
    let sig_url = format!("ws://{addr}");
    println!("=== SR2 P2P WebRTC E2E Harness ===");
    println!("Local signaling server: {sig_url} | tick_rate={TICK_RATE_HZ} Hz");
    if let Some(f) = filter {
        println!("Filter: {f}");
    }

    let scenarios: &[(&str, ScenarioFn)] = &[
        (
            "simultaneous_join_2_peers_colors_and_host",
            scenario_simultaneous_join_2_peers,
        ),
        (
            "wasd_movement_and_convergence",
            scenario_wasd_movement_and_convergence,
        ),
        ("rts_move_order_sync", scenario_rts_move_order_sync),
        (
            "late_join_in_progress_3_peers",
            scenario_late_join_in_progress_3_peers,
        ),
        ("six_peers_full_mesh", scenario_six_peers_full_mesh),
        (
            "peer_disconnect_and_host_migration",
            scenario_peer_disconnect_and_host_migration,
        ),
    ];

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let suite_start = Instant::now();

    for &(name, func) in scenarios {
        if let Some(f) = filter
            && !name.contains(f)
        {
            skipped += 1;
            continue;
        }

        let t0 = Instant::now();
        match func(&sig_url) {
            Ok(detail) => {
                passed += 1;
                println!(
                    "[PASS] {name} ({:.2}s) — {detail}",
                    t0.elapsed().as_secs_f32()
                );
            }
            Err(err) => {
                failed += 1;
                eprintln!(
                    "[FAIL] {name} ({:.2}s) — {err}",
                    t0.elapsed().as_secs_f32()
                );
            }
        }
    }

    println!(
        "=== Summary: {passed} passed, {failed} failed, {skipped} skipped ({:.2}s total) ===",
        suite_start.elapsed().as_secs_f32()
    );

    if failed > 0 || (passed == 0 && filter.is_some()) {
        if passed == 0 && failed == 0 {
            eprintln!("[FAIL] No scenarios matched filter {:?}", filter.unwrap_or(""));
        }
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn run_bot(args: &[String]) -> ExitCode {
    let mut room = DEFAULT_ROOM_ID.to_string();
    let mut signaling = DEFAULT_SIGNALING_URL.to_string();
    let mut walk = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--room" | "-r" => {
                i += 1;
                if let Some(val) = args.get(i) {
                    room = val.clone();
                } else {
                    eprintln!("Missing value for --room");
                    return ExitCode::FAILURE;
                }
            }
            "--signaling" | "-s" => {
                i += 1;
                if let Some(val) = args.get(i) {
                    signaling = val.clone();
                } else {
                    eprintln!("Missing value for --signaling");
                    return ExitCode::FAILURE;
                }
            }
            "--walk" | "-w" => {
                walk = true;
            }
            "-h" | "--help" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("Unknown bot argument: {other}");
                print_usage();
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    println!(
        "Starting headless SR2 bot: room={room}, signaling={signaling}, walk={walk}, tick={TICK_RATE_HZ}Hz"
    );

    let mut session = ArenaNetSession::new_solo(TICK_RATE_HZ, &room, &signaling);
    session.join_room(&room, &signaling);

    let start = Instant::now();
    let mut last_step = Instant::now();
    let mut last_log = Instant::now() - Duration::from_secs(1);

    loop {
        let now = Instant::now();
        let dt = now.duration_since(last_step).as_secs_f32().min(MAX_FRAME_DT);
        last_step = now;

        session.poll_network();

        let input = if walk {
            let phase = ((start.elapsed().as_secs_f32() / 2.0) as usize) % 4;
            let (forward, strafe) = match phase {
                0 => (1, 0),
                1 => (0, 1),
                2 => (-1, 0),
                _ => (0, -1),
            };
            MoveInput {
                forward,
                strafe,
                turn: 0,
                world_relative: true,
            }
        } else {
            MoveInput {
                world_relative: true,
                ..MoveInput::default()
            }
        };

        session.set_local_input(input, dt);
        session.step_fixed(dt, MAX_FRAME_DT);

        if last_log.elapsed() >= Duration::from_secs(1) {
            last_log = Instant::now();
            let host_str = session
                .host_player_id()
                .map(short_id)
                .unwrap_or_else(|| "----".to_string());
            let local_id = session.local_player_id();
            let host_id = session.host_player_id();

            let roster: Vec<String> = session
                .players()
                .values()
                .map(|p| {
                    let mut tags = String::new();
                    if Some(p.id) == local_id {
                        tags.push_str("[ME]");
                    }
                    if Some(p.id) == host_id {
                        tags.push_str("[HOST]");
                    }
                    format!(
                        "{}{}:c{}({:.1},{:.1})",
                        short_id(p.id),
                        tags,
                        p.color_index,
                        p.position[0],
                        p.position[2]
                    )
                })
                .collect();

            println!(
                "room={} state={} tick={} peers={} host={} sync={} | players=[{}]",
                session.room_id(),
                session.net_state().label(),
                session.sim().tick,
                session.peer_count(),
                host_str,
                if session.sync_ok() { "OK" } else { "DESYNC" },
                roster.join(", "),
            );

            if let Some(err) = session.net_error() {
                eprintln!("  net_error: {err}");
            }
        }

        std::thread::sleep(POLL_INTERVAL);
    }
}

// ============================================================================
// E2E Scenarios
// ============================================================================

fn scenario_simultaneous_join_2_peers(sig_url: &str) -> Result<String, String> {
    let room = "e2e-simul-2";
    let mut sessions = spawn_joined_peers(2, room, sig_url);

    let host = wait_for_convergence(&mut sessions, 2, Duration::from_secs(12))?;

    // Verify positions match closely as well
    let max_pos_err = max_pairwise_position_error(&sessions)?;
    if max_pos_err > 0.25 {
        return Err(format!("position mismatch on simultaneous join: {max_pos_err:.3}m"));
    }

    let colors = describe_colors(&sessions[0]);
    Ok(format!(
        "host={}, colors=[{colors}], max_pos_err={max_pos_err:.3}m",
        short_id(host)
    ))
}

fn scenario_wasd_movement_and_convergence(sig_url: &str) -> Result<String, String> {
    let room = "e2e-wasd-conv";
    let mut sessions = spawn_joined_peers(2, room, sig_url);
    let _host = wait_for_convergence(&mut sessions, 2, Duration::from_secs(12))?;

    let id_a = sessions[0].local_player_id().unwrap();
    let id_b = sessions[1].local_player_id().unwrap();
    let start_a = sessions[0].players()[&id_a].position;
    let start_b = sessions[1].players()[&id_b].position;

    // Move A with world-relative WASD and B in First-Person (turn + forward) for ~25 ticks
    let input_a = MoveInput {
        forward: 1,
        strafe: 1,
        turn: 0,
        world_relative: true,
    };
    let input_b = MoveInput {
        forward: 1,
        strafe: 0,
        turn: 1,
        world_relative: false,
    };
    run_ticks(&mut sessions, &[input_a, input_b], 25);

    // Stop both peers and let deceleration + pose heartbeats converge
    let stop_a = MoveInput {
        world_relative: true,
        ..MoveInput::default()
    };
    let stop_b = MoveInput {
        world_relative: false,
        ..MoveInput::default()
    };
    run_ticks(&mut sessions, &[stop_a, stop_b], 18);

    let end_a = sessions[0].players()[&id_a].position;
    let end_b = sessions[1].players()[&id_b].position;
    let moved_a = dist_xz(start_a, end_a);
    let moved_b = dist_xz(start_b, end_b);
    if moved_a < 2.0 || moved_b < 2.0 {
        return Err(format!(
            "expected both peers to move >2m (moved_a={moved_a:.2}m, moved_b={moved_b:.2}m)"
        ));
    }

    verify_roster_and_colors(&sessions, 2, true)?;

    let mut max_pos_err = 0.0f32;
    let mut max_yaw_err = 0.0f32;
    for id in [id_a, id_b] {
        let pa = &sessions[0].players()[&id];
        let pb = &sessions[1].players()[&id];
        max_pos_err = max_pos_err.max(dist_xz(pa.position, pb.position));
        max_yaw_err = max_yaw_err.max(wrap_angle(pa.yaw - pb.yaw).abs());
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
}

fn scenario_rts_move_order_sync(sig_url: &str) -> Result<String, String> {
    let room = "e2e-rts-order";
    let mut sessions = spawn_joined_peers(2, room, sig_url);
    let _host = wait_for_convergence(&mut sessions, 2, Duration::from_secs(12))?;

    let id_a = sessions[0].local_player_id().unwrap();
    let id_b = sessions[1].local_player_id().unwrap();
    let target = [8.0f32, -6.0f32];

    // If peer B happened to spawn right on top of A's target, move B out of the way so
    // cube-to-cube separation cannot physically block A from reaching the target point.
    let pos_b = sessions[1].players()[&id_b].position;
    if dist_xz(pos_b, [target[0], 0.0, target[1]]) < 2.8 {
        sessions[1].issue_local_move_order(-8.0, 6.0);
    }

    sessions[0].issue_local_move_order(target[0], target[1]);

    // Step until A arrives at target and both peers settle (up to 9 seconds)
    let deadline = Instant::now() + Duration::from_secs(9);
    let mut last = Instant::now();
    let zero_inputs = [
        MoveInput {
            world_relative: true,
            ..MoveInput::default()
        },
        MoveInput {
            world_relative: true,
            ..MoveInput::default()
        },
    ];
    let mut arrived_ticks = 0u32;

    while Instant::now() < deadline {
        let now = Instant::now();
        let dt = now.duration_since(last).as_secs_f32().clamp(0.005, MAX_FRAME_DT);
        last = now;

        poll_and_step(&mut sessions, &zero_inputs, dt);

        let da = dist_xz(sessions[0].players()[&id_a].position, [target[0], 0.0, target[1]]);
        let db = dist_xz(sessions[1].players()[&id_a].position, [target[0], 0.0, target[1]]);
        if da < 0.6 && db < 0.6 && sessions[0].players()[&id_a].move_target.is_none() {
            arrived_ticks += 1;
            if arrived_ticks >= 8 {
                break;
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    let da = dist_xz(sessions[0].players()[&id_a].position, [target[0], 0.0, target[1]]);
    let db = dist_xz(sessions[1].players()[&id_a].position, [target[0], 0.0, target[1]]);
    if da >= 0.6 || db >= 0.6 {
        return Err(format!(
            "move order did not reach ({:.1},{:.1}): dist_a={da:.3}m, dist_b={db:.3}m",
            target[0], target[1]
        ));
    }
    verify_roster_and_colors(&sessions, 2, true)?;

    Ok(format!(
        "target=({:.1},{:.1}), dist_a={da:.3}m, dist_b={db:.3}m",
        target[0], target[1]
    ))
}

fn scenario_late_join_in_progress_3_peers(sig_url: &str) -> Result<String, String> {
    let room = "e2e-late-join-3";
    let mut sessions = spawn_joined_peers(2, room, sig_url);
    let _host_ab = wait_for_convergence(&mut sessions, 2, Duration::from_secs(12))?;

    let id_a = sessions[0].local_player_id().unwrap();
    let id_b = sessions[1].local_player_id().unwrap();
    let spawn_a = sessions[0].players()[&id_a].position;
    let spawn_b = sessions[1].players()[&id_b].position;

    // Play ~30 ticks with movement so both A and B advance well past spawn and build room age
    let move_a = MoveInput {
        forward: 1,
        strafe: -1,
        turn: 0,
        world_relative: true,
    };
    let move_b = MoveInput {
        forward: -1,
        strafe: 1,
        turn: 0,
        world_relative: true,
    };
    run_ticks(&mut sessions, &[move_a, move_b], 30);

    // Let A and B stop and settle cleanly before C joins
    let stop = MoveInput {
        world_relative: true,
        ..MoveInput::default()
    };
    run_ticks(&mut sessions, &[stop, stop], 10);

    let moved_a = sessions[0].players()[&id_a].position;
    let moved_b = sessions[1].players()[&id_b].position;
    if dist_xz(spawn_a, moved_a) < 2.5 || dist_xz(spawn_b, moved_b) < 2.5 {
        return Err("A and B did not displace enough before late join".to_string());
    }

    // Now Peer C joins in progress!
    let mut peer_c = ArenaNetSession::new_solo(TICK_RATE_HZ, room, sig_url);
    peer_c.join_room(room, sig_url);
    sessions.push(peer_c);

    let host_abc = wait_for_convergence(&mut sessions, 3, Duration::from_secs(14))?;
    verify_roster_and_colors(&sessions, 3, true)?;

    // Check C sees A's and B's moved positions within 0.35m
    let c_view_a = sessions[2].players()[&id_a].position;
    let c_view_b = sessions[2].players()[&id_b].position;
    let err_a = dist_xz(c_view_a, moved_a);
    let err_b = dist_xz(c_view_b, moved_b);

    if err_a >= 0.35 || err_b >= 0.35 {
        return Err(format!(
            "late joiner C position mismatch: err_a={err_a:.3}m, err_b={err_b:.3}m (limit 0.35m)"
        ));
    }

    let colors = describe_colors(&sessions[2]);
    Ok(format!(
        "host={}, colors=[{colors}], c_err=({err_a:.3}m, {err_b:.3}m), c_tick={}",
        short_id(host_abc),
        sessions[2].sim().tick
    ))
}

fn scenario_six_peers_full_mesh(sig_url: &str) -> Result<String, String> {
    let room = "e2e-mesh-6";
    let mut sessions = spawn_joined_peers(6, room, sig_url);

    let host = wait_for_convergence(&mut sessions, 6, Duration::from_secs(20))?;
    verify_roster_and_colors(&sessions, 6, true)?;

    // Pick one peer (index 3) and move it with WASD; verify all 5 other peers observe the movement
    let mover_idx = 3usize;
    let mover_id = sessions[mover_idx].local_player_id().unwrap();
    let start_pos = sessions[mover_idx].players()[&mover_id].position;

    let mut move_inputs = vec![
        MoveInput {
            world_relative: true,
            ..MoveInput::default()
        };
        6
    ];
    move_inputs[mover_idx] = MoveInput {
        forward: 1,
        strafe: -1,
        turn: 0,
        world_relative: true,
    };
    run_ticks(&mut sessions, &move_inputs, 20);

    let stop_inputs = vec![
        MoveInput {
            world_relative: true,
            ..MoveInput::default()
        };
        6
    ];
    run_ticks(&mut sessions, &stop_inputs, 16);

    verify_roster_and_colors(&sessions, 6, true)?;

    let final_pos = sessions[mover_idx].players()[&mover_id].position;
    let moved = dist_xz(start_pos, final_pos);
    if moved < 2.0 {
        return Err(format!("mover peer only displaced {moved:.2}m"));
    }

    let mut max_remote_err = 0.0f32;
    for (idx, s) in sessions.iter().enumerate() {
        if idx == mover_idx {
            continue;
        }
        let remote_pos = s.players()[&mover_id].position;
        max_remote_err = max_remote_err.max(dist_xz(final_pos, remote_pos));
    }

    if max_remote_err >= 0.35 {
        return Err(format!(
            "6-peer movement replication error too large: {max_remote_err:.3}m >= 0.35m"
        ));
    }

    let colors = describe_colors(&sessions[0]);
    Ok(format!(
        "host={}, colors=[{colors}], mover={} displaced={moved:.2}m, max_err={max_remote_err:.3}m",
        short_id(host),
        short_id(mover_id)
    ))
}

fn scenario_peer_disconnect_and_host_migration(sig_url: &str) -> Result<String, String> {
    let room = "e2e-host-mig";
    let mut sessions = spawn_joined_peers(3, room, sig_url);
    let old_host = wait_for_convergence(&mut sessions, 3, Duration::from_secs(14))?;

    let host_idx = sessions
        .iter()
        .position(ArenaNetSession::is_host)
        .ok_or_else(|| "no peer reported is_host() == true".to_string())?;
    assert_eq!(sessions[host_idx].local_player_id(), Some(old_host));

    // Disconnect the current host
    let mut departing_host = sessions.remove(host_idx);
    departing_host.leave_room();
    drop(departing_host);

    // Wait for remaining 2 peers to remove old_host and elect the new host
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut last = Instant::now();
    let stop_inputs = [
        MoveInput {
            world_relative: true,
            ..MoveInput::default()
        },
        MoveInput {
            world_relative: true,
            ..MoveInput::default()
        },
    ];
    let mut new_host = None;

    while Instant::now() < deadline {
        let now = Instant::now();
        let dt = now.duration_since(last).as_secs_f32().clamp(0.005, MAX_FRAME_DT);
        last = now;

        poll_and_step(&mut sessions, &stop_inputs, dt);

        let host_gone = sessions
            .iter()
            .all(|s| !s.players().contains_key(&old_host));
        if host_gone && let Ok(elected) = verify_roster_and_colors(&sessions, 2, true) {
            if elected != old_host {
                new_host = Some(elected);
                break;
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    let new_host = new_host.ok_or_else(|| {
        format!(
            "host migration timed out (old_host={}, p0_players={}, p1_players={}, hosts=({:?},{:?}))",
            short_id(old_host),
            sessions[0].players().len(),
            sessions[1].players().len(),
            sessions[0].host_player_id(),
            sessions[1].host_player_id(),
        )
    })?;

    // Move one of the remaining peers and verify the other sees it
    let mover_id = sessions[0].local_player_id().unwrap();
    let start_pos = sessions[0].players()[&mover_id].position;
    let move_inputs = [
        MoveInput {
            forward: -1,
            strafe: 1,
            turn: 0,
            world_relative: true,
        },
        MoveInput {
            world_relative: true,
            ..MoveInput::default()
        },
    ];
    run_ticks(&mut sessions, &move_inputs, 20);
    run_ticks(&mut sessions, &stop_inputs, 16);

    let end_pos = sessions[0].players()[&mover_id].position;
    let moved = dist_xz(start_pos, end_pos);
    if moved < 2.0 {
        return Err(format!("post-migration mover only displaced {moved:.2}m"));
    }

    let remote_pos = sessions[1].players()[&mover_id].position;
    let err = dist_xz(end_pos, remote_pos);
    if err >= 0.35 {
        return Err(format!(
            "post-migration movement sync failed: err={err:.3}m >= 0.35m"
        ));
    }

    Ok(format!(
        "migrated {} -> {}, post_move={moved:.2}m, sync_err={err:.3}m",
        short_id(old_host),
        short_id(new_host)
    ))
}

// ============================================================================
// Harness Helpers
// ============================================================================

fn spawn_joined_peers(count: usize, room: &str, sig_url: &str) -> Vec<ArenaNetSession> {
    (0..count)
        .map(|_| {
            let mut s = ArenaNetSession::new_solo(TICK_RATE_HZ, room, sig_url);
            s.join_room(room, sig_url);
            s
        })
        .collect()
}

fn poll_and_step(sessions: &mut [ArenaNetSession], inputs: &[MoveInput], dt: f32) {
    for (s, &inp) in sessions.iter_mut().zip(inputs.iter()) {
        s.poll_network();
        s.set_local_input(inp, dt);
        s.step_fixed(dt, MAX_FRAME_DT);
    }
}

fn run_ticks(sessions: &mut [ArenaNetSession], inputs: &[MoveInput], ticks: u64) {
    let target_tick = sessions[0].sim().tick + ticks;
    let mut last = Instant::now();
    // Safety timeout prevents infinite loops if tick rate is misconfigured
    let deadline = Instant::now() + Duration::from_secs(ticks / 5 + 10);

    while sessions[0].sim().tick < target_tick && Instant::now() < deadline {
        let now = Instant::now();
        let dt = now.duration_since(last).as_secs_f32().clamp(0.005, MAX_FRAME_DT);
        last = now;
        poll_and_step(sessions, inputs, dt);
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn wait_for_convergence(
    sessions: &mut [ArenaNetSession],
    expected_count: usize,
    timeout: Duration,
) -> Result<PlayerId, String> {
    let deadline = Instant::now() + timeout;
    let mut last = Instant::now();
    let zero_inputs = vec![
        MoveInput {
            world_relative: true,
            ..MoveInput::default()
        };
        sessions.len()
    ];

    let mut converged_frames = 0u32;
    let mut last_err = String::from("timed out waiting for peer mesh");

    while Instant::now() < deadline {
        let now = Instant::now();
        let dt = now.duration_since(last).as_secs_f32().clamp(0.005, MAX_FRAME_DT);
        last = now;

        poll_and_step(sessions, &zero_inputs, dt);

        match verify_roster_and_colors(sessions, expected_count, true) {
            Ok(host) => match max_pairwise_position_error(sessions) {
                Ok(pos_err) if pos_err < 0.35 => {
                    converged_frames += 1;
                    // Hold steady for ~20 consecutive poll cycles (~300ms) so any trailing
                    // RoomStateSync packets have landed and didn't break convergence.
                    if converged_frames >= 20 {
                        return Ok(host);
                    }
                }
                Ok(pos_err) => {
                    converged_frames = 0;
                    last_err = format!("positions still converging (max_err={pos_err:.3}m)");
                }
                Err(e) => {
                    converged_frames = 0;
                    last_err = e;
                }
            },
            Err(e) => {
                converged_frames = 0;
                last_err = e;
            }
        }

        std::thread::sleep(POLL_INTERVAL);
    }

    Err(format!("convergence timeout ({}s): {last_err}", timeout.as_secs()))
}

fn verify_roster_and_colors(
    sessions: &[ArenaNetSession],
    expected_count: usize,
    require_distinct_colors: bool,
) -> Result<PlayerId, String> {
    if sessions.len() != expected_count {
        return Err(format!(
            "session slice len {} != expected {expected_count}",
            sessions.len()
        ));
    }

    for (idx, s) in sessions.iter().enumerate() {
        if let Some(err) = s.net_error() {
            return Err(format!("peer[{idx}] network error: {err}"));
        }
        if s.net_state() != NetConnectionState::Connected {
            return Err(format!(
                "peer[{idx}] state is {:?}, expected Connected",
                s.net_state()
            ));
        }
        if s.local_player_id().is_none() {
            return Err(format!("peer[{idx}] missing local_player_id"));
        }
        if s.peer_count() != expected_count - 1 {
            return Err(format!(
                "peer[{idx}] peer_count={} != {}",
                s.peer_count(),
                expected_count - 1
            ));
        }
        if s.players().len() != expected_count {
            return Err(format!(
                "peer[{idx}] players().len()={} != {expected_count}",
                s.players().len()
            ));
        }
    }

    let host = sessions[0]
        .host_player_id()
        .ok_or_else(|| "peer[0] missing host_player_id".to_string())?;
    for (idx, s) in sessions.iter().enumerate().skip(1) {
        if s.host_player_id() != Some(host) {
            return Err(format!(
                "host mismatch: peer[0]={:?} vs peer[{idx}]={:?}",
                Some(host),
                s.host_player_id()
            ));
        }
    }

    let host_claims = sessions.iter().filter(|s| s.is_host()).count();
    if host_claims != 1 {
        return Err(format!("expected exactly 1 host, got {host_claims}"));
    }

    let ref_players = sessions[0].players();
    if require_distinct_colors && expected_count <= 8 {
        let unique_colors: BTreeSet<u8> = ref_players.values().map(|p| p.color_index).collect();
        if unique_colors.len() != expected_count {
            return Err(format!(
                "duplicate color_index on peer[0]: [{}]",
                describe_colors(&sessions[0])
            ));
        }
    }

    for (idx, s) in sessions.iter().enumerate().skip(1) {
        for (pid, ref_p) in ref_players {
            let Some(other_p) = s.players().get(pid) else {
                return Err(format!("peer[{idx}] missing player {}", short_id(*pid)));
            };
            if other_p.color_index != ref_p.color_index {
                return Err(format!(
                    "color mismatch for {}: peer[0]=c{} vs peer[{idx}]=c{} (peer[0]=[{}], peer[{idx}]=[{}])",
                    short_id(*pid),
                    ref_p.color_index,
                    other_p.color_index,
                    describe_colors(&sessions[0]),
                    describe_colors(s),
                ));
            }
        }
    }

    Ok(host)
}

fn max_pairwise_position_error(sessions: &[ArenaNetSession]) -> Result<f32, String> {
    let ref_players = sessions[0].players();
    let mut max_err = 0.0f32;
    for (idx, s) in sessions.iter().enumerate().skip(1) {
        for (pid, ref_p) in ref_players {
            let other_p = s
                .players()
                .get(pid)
                .ok_or_else(|| format!("peer[{idx}] missing player {}", short_id(*pid)))?;
            max_err = max_err.max(dist_xz(ref_p.position, other_p.position));
        }
    }
    Ok(max_err)
}

fn describe_colors(session: &ArenaNetSession) -> String {
    session
        .players()
        .values()
        .map(|p| format!("{}:c{}", short_id(p.id), p.color_index))
        .collect::<Vec<_>>()
        .join(",")
}

fn dist_xz(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dz = a[2] - b[2];
    (dx * dx + dz * dz).sqrt()
}

fn short_id(id: PlayerId) -> String {
    format!("{:04x}", id & 0xffff)
}
