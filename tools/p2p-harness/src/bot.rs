use std::process::ExitCode;
use std::time::{Duration, Instant};

use sr2_networking::ArenaNetSession;
use sr2_protocol::{DEFAULT_ROOM_ID, DEFAULT_SIGNALING_URL, MoveInput, PlayerId};

pub const DEFAULT_TICK_RATE_HZ: u32 = 15;
const POLL_INTERVAL: Duration = Duration::from_millis(15);
const MAX_FRAME_DT: f32 = 0.1;

/// Deterministic 2-second-per-side square walk pattern shared by `bot --walk` and `desync-repro`.
pub fn walk_pattern_input(elapsed_secs: f32) -> MoveInput {
    let phase = ((elapsed_secs.max(0.0) / 2.0) as usize) % 4;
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
        aim_yaw_q: None,
    }
}

pub fn run_bot(args: &[String]) -> ExitCode {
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
                print_bot_usage();
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("Unknown bot argument: {other}");
                print_bot_usage();
                return ExitCode::FAILURE;
            }
        }
        i += 1;
    }

    println!(
        "Starting headless SR2 bot: room={room}, signaling={signaling}, walk={walk}, tick={DEFAULT_TICK_RATE_HZ}Hz"
    );

    let mut session = ArenaNetSession::new_solo(DEFAULT_TICK_RATE_HZ, &room, &signaling);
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
            walk_pattern_input(start.elapsed().as_secs_f32())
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
                session.sync_status().label(),
                roster.join(", "),
            );

            if let Some(err) = session.net_error() {
                eprintln!("  net_error: {err}");
            }
        }

        std::thread::sleep(POLL_INTERVAL);
    }
}

pub fn print_bot_usage() {
    println!("  sr2-p2p-harness bot --room <id> [--signaling <url>] [--walk]");
    println!("      Connects a headless bot peer to a live room at 15 Hz.");
    println!("      Defaults: --room {DEFAULT_ROOM_ID}, --signaling {DEFAULT_SIGNALING_URL}");
}

pub fn short_id(id: PlayerId) -> String {
    format!("{:04x}", id & 0xffff)
}
