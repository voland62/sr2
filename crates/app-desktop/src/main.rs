use bevy_render as _;
use sr2_client_bevy::{
    ActiveControls, BridgeHandle, ControlsProfile, DEFAULT_CUBE_COUNT, DEFAULT_TICK_RATE_HZ,
};
use sr2_protocol::{
    AppSceneMode, DEFAULT_SIGNALING_URL, LIGHTYEAR_DEFAULT_HISTORY_WINDOW_TICKS,
    LIGHTYEAR_DEFAULT_INPUT_DELAY_TICKS, LIGHTYEAR_DEFAULT_PREDICTION_WINDOW_TICKS,
    LIGHTYEAR_DEFAULT_TICK_RATE_HZ, NetProvider, NetSyncMode, PlatformConfig, RenderBackend,
};

fn print_usage() {
    let default_provider = sr2_client_bevy::DEFAULT_ARENA_PROVIDER.as_str();
    println!(
        "SR2 Clone (Linux Native)\n\
         Usage: sr2-app-desktop [OPTIONS]\n\n\
         Arena & P2P Multiplayer Options:\n\
         \x20 --room <ID>               Auto-join WebRTC P2P room on startup\n\
         \x20 --signaling <URL>         Matchbox signaling server URL (default: {DEFAULT_SIGNALING_URL})\n\
         \x20 --provider <NAME>         Network backend: reference | lightyear (default {default_provider})\n\
         \x20 --sync <MODE>             Sync mode: state-sync | lockstep | rollback\n\
         \x20                           (lightyear defaults: rollback, {LIGHTYEAR_DEFAULT_TICK_RATE_HZ}Hz, d={LIGHTYEAR_DEFAULT_INPUT_DELAY_TICKS}, W={LIGHTYEAR_DEFAULT_PREDICTION_WINDOW_TICKS}, H={LIGHTYEAR_DEFAULT_HISTORY_WINDOW_TICKS})\n\
         \x20 --input-delay <T>         Input delay ticks for lightyear (default: {LIGHTYEAR_DEFAULT_INPUT_DELAY_TICKS})\n\
         \x20 --prediction-window <W>   Prediction window ticks (rollback default: {LIGHTYEAR_DEFAULT_PREDICTION_WINDOW_TICKS}, lockstep: 0)\n\
         \x20 --history-window <H>      Bounded history depth in ticks (default: {LIGHTYEAR_DEFAULT_HISTORY_WINDOW_TICKS})\n\
         \x20 --room-seed <SEED>        Explicit arena seed override for deterministic sessions\n\
         \x20 --controls <PATH>         Path to user controls/sensitivity JSON profile\n\
         \x20 --dump-default-controls   Print default 'classic' controls JSON profile and exit\n\
         \x20 --bench-cubes             Launch legacy Phase 0 300 falling cubes scene\n\n\
         Graphics & Scene Options:\n\
         \x20 -vk, --vk, --vulkan       Use Vulkan backend (default)\n\
         \x20 -gl, --gl, --opengl       Use OpenGL / GLES backend\n\
         \x20 --auto                    Let wgpu choose backend automatically\n\
         \x20 --cubes <N>               Number of cubes for --bench-cubes (default: {DEFAULT_CUBE_COUNT})\n\
         \x20 --tick-rate <HZ>          Fixed simulation tick rate (default: {DEFAULT_TICK_RATE_HZ}, lightyear: {LIGHTYEAR_DEFAULT_TICK_RATE_HZ})\n\
         \x20 --no-physics              Disable Rapier3D stepping in bench mode\n\
         \x20 --no-shadows              Disable directional light shadow maps\n\
         \x20 --no-msaa                 Disable 4x MSAA on the 3D camera\n\
         \x20 --no-vsync                Request AutoNoVsync present mode\n\n\
         Telemetry, Benchmark & Verification Options:\n\
         \x20 --telemetry-jsonl <PATH>  Opt-in JSONL telemetry output (ticks, frames, latency, HUD)\n\
         \x20 --control-jsonl <PATH>    Opt-in non-blocking JSONL UiCommand input file\n\
         \x20 --bench-frames <N>        Measure N frames in bench-cubes mode, print JSON report, and exit\n\
         \x20 --warmup-frames <N>       Warmup frames before measuring (default: 30)\n\
         \x20 --smoke-check             Run headless deterministic simulation bench and exit\n\
         \x20 --ticks <N>               Number of ticks for --smoke-check (default: 120)\n\
         \x20 -h, --help                Show this help"
    );
}

fn parse_u32_arg(args: &[String], idx: &mut usize, flag: &str) -> u32 {
    *idx += 1;
    let Some(val) = args.get(*idx) else {
        eprintln!("Missing value for {flag}");
        std::process::exit(2);
    };
    val.parse::<u32>().unwrap_or_else(|_| {
        eprintln!("Invalid integer for {flag}: {val}");
        std::process::exit(2);
    })
}

fn parse_u16_arg(args: &[String], idx: &mut usize, flag: &str) -> u16 {
    *idx += 1;
    let Some(val) = args.get(*idx) else {
        eprintln!("Missing value for {flag}");
        std::process::exit(2);
    };
    val.parse::<u16>().unwrap_or_else(|_| {
        eprintln!("Invalid integer for {flag}: {val}");
        std::process::exit(2);
    })
}

fn parse_u64_arg(args: &[String], idx: &mut usize, flag: &str) -> u64 {
    *idx += 1;
    let Some(val) = args.get(*idx) else {
        eprintln!("Missing value for {flag}");
        std::process::exit(2);
    };
    val.parse::<u64>().unwrap_or_else(|_| {
        eprintln!("Invalid integer for {flag}: {val}");
        std::process::exit(2);
    })
}

fn parse_string_arg(args: &[String], idx: &mut usize, flag: &str) -> String {
    *idx += 1;
    let Some(val) = args.get(*idx) else {
        eprintln!("Missing value for {flag}");
        std::process::exit(2);
    };
    val.clone()
}

fn parse_provider(raw: &str) -> NetProvider {
    match raw.trim().to_ascii_lowercase().as_str() {
        "reference" | "ref" => NetProvider::Reference,
        "lightyear" | "ly" => NetProvider::Lightyear,
        other => {
            eprintln!("Unknown --provider '{other}'. Expected 'reference' or 'lightyear'.");
            std::process::exit(2);
        }
    }
}

fn parse_sync_mode(raw: &str) -> NetSyncMode {
    match raw.trim().to_ascii_lowercase().as_str() {
        "state-sync" | "state_sync" | "statesync" => NetSyncMode::StateSync,
        "lockstep" => NetSyncMode::Lockstep,
        "rollback" => NetSyncMode::Rollback,
        other => {
            eprintln!(
                "Unknown --sync '{other}'. Expected 'state-sync', 'lockstep', or 'rollback'."
            );
            std::process::exit(2);
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        print_usage();
        return;
    }

    let mut smoke_check = false;
    let mut dump_default_controls = false;
    let mut controls_path: Option<String> = None;
    let mut smoke_ticks: u32 = 120;
    let mut provider_explicit = false;
    let mut sync_explicit = false;
    let mut tick_rate_explicit = false;
    let mut delay_explicit = false;
    let mut window_explicit = false;
    let mut history_explicit = false;

    let mut config = PlatformConfig {
        title: "SR2 Clone (Linux Native)".to_string(),
        canvas_selector: None,
        render_backend: RenderBackend::Vulkan,
        scene_mode: AppSceneMode::Arena,
        cube_count: DEFAULT_CUBE_COUNT,
        tick_rate_hz: DEFAULT_TICK_RATE_HZ,
        ..PlatformConfig::default()
    };

    let mut idx = 1;
    while idx < args.len() {
        match args[idx].as_str() {
            "-gl" | "--gl" | "--opengl" => config.render_backend = RenderBackend::Gl,
            "-vk" | "--vk" | "--vulkan" => config.render_backend = RenderBackend::Vulkan,
            "--auto" => config.render_backend = RenderBackend::Auto,
            "--room" => config.initial_room_id = Some(parse_string_arg(&args, &mut idx, "--room")),
            "--signaling" => config.signaling_url = parse_string_arg(&args, &mut idx, "--signaling"),
            "--provider" => {
                let raw = parse_string_arg(&args, &mut idx, "--provider");
                config.net_provider = parse_provider(&raw);
                provider_explicit = true;
            }
            "--sync" => {
                let raw = parse_string_arg(&args, &mut idx, "--sync");
                config.net_sync_mode = parse_sync_mode(&raw);
                sync_explicit = true;
            }
            "--input-delay" => {
                config.input_delay_ticks = parse_u16_arg(&args, &mut idx, "--input-delay");
                delay_explicit = true;
            }
            "--prediction-window" => {
                config.prediction_window_ticks =
                    parse_u16_arg(&args, &mut idx, "--prediction-window");
                window_explicit = true;
            }
            "--history-window" => {
                config.history_window_ticks = parse_u16_arg(&args, &mut idx, "--history-window");
                history_explicit = true;
            }
            "--room-seed" => {
                config.room_seed_override = Some(parse_u64_arg(&args, &mut idx, "--room-seed"));
            }
            "--controls" => {
                controls_path = Some(parse_string_arg(&args, &mut idx, "--controls"));
            }
            "--dump-default-controls" => dump_default_controls = true,
            "--telemetry-jsonl" => {
                config.telemetry_jsonl_path =
                    Some(parse_string_arg(&args, &mut idx, "--telemetry-jsonl"));
                config.enable_telemetry_capture = true;
            }
            "--control-jsonl" => {
                config.control_jsonl_path =
                    Some(parse_string_arg(&args, &mut idx, "--control-jsonl"));
            }
            "--bench-cubes" => config.scene_mode = AppSceneMode::BenchCubes,
            "--cubes" => {
                config.scene_mode = AppSceneMode::BenchCubes;
                config.cube_count = parse_u32_arg(&args, &mut idx, "--cubes").max(1);
            }
            "--tick-rate" => {
                config.tick_rate_hz = parse_u32_arg(&args, &mut idx, "--tick-rate").clamp(1, 240);
                tick_rate_explicit = true;
            }
            "--no-physics" => config.enable_physics = false,
            "--no-shadows" => config.enable_shadows = false,
            "--no-msaa" => config.enable_msaa = false,
            "--no-vsync" => config.enable_vsync = false,
            "--bench-frames" => {
                config.scene_mode = AppSceneMode::BenchCubes;
                config.bench_frames = Some(parse_u32_arg(&args, &mut idx, "--bench-frames").max(1));
            }
            "--warmup-frames" => {
                config.bench_warmup_frames = parse_u32_arg(&args, &mut idx, "--warmup-frames");
            }
            "--smoke-check" => smoke_check = true,
            "--ticks" => smoke_ticks = parse_u32_arg(&args, &mut idx, "--ticks"),
            other => {
                eprintln!("Unknown option: {other}\n");
                print_usage();
                std::process::exit(2);
            }
        }
        idx += 1;
    }

    if !provider_explicit && !smoke_check && config.scene_mode == AppSceneMode::Arena {
        config.net_provider = sr2_client_bevy::DEFAULT_ARENA_PROVIDER;
    }
    // Apply the arena defaults for the selected backend
    // without overriding individual sync parameters.
    if config.net_provider == NetProvider::Lightyear {
        if !sync_explicit {
            config.net_sync_mode = NetSyncMode::Rollback;
        }
        if !tick_rate_explicit {
            config.tick_rate_hz = LIGHTYEAR_DEFAULT_TICK_RATE_HZ;
        }
        if !delay_explicit {
            config.input_delay_ticks = LIGHTYEAR_DEFAULT_INPUT_DELAY_TICKS;
        }
        if !window_explicit {
            config.prediction_window_ticks = if config.net_sync_mode == NetSyncMode::Lockstep {
                0
            } else {
                LIGHTYEAR_DEFAULT_PREDICTION_WINDOW_TICKS
            };
        }
        if !history_explicit {
            config.history_window_ticks = LIGHTYEAR_DEFAULT_HISTORY_WINDOW_TICKS;
        }
    }

    if dump_default_controls {
        println!("{}", ControlsProfile::classic().to_pretty_json());
        return;
    }

    if smoke_check {
        let report = sr2_client_bevy::run_determinism_bench(
            "x86_64-linux-native",
            smoke_ticks,
            config.cube_count,
            config.tick_rate_hz,
        );
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".to_string())
        );
        return;
    }

    if config.scene_mode == AppSceneMode::Arena {
        if let Err(err) = sr2_client_bevy::validate_platform_config(&config) {
            eprintln!("Invalid client network configuration: {err}");
            std::process::exit(2);
        }
    }

    let (profile, source_label, warnings) = ControlsProfile::load_native(controls_path.as_deref());
    let active_controls = ActiveControls::new(profile, source_label, warnings);
    sr2_client_bevy::build_app_with_controls(config, BridgeHandle::new(), active_controls).run();
}
