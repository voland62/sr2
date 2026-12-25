use bevy_render as _;
use sr2_client_bevy::{BridgeHandle, DEFAULT_CUBE_COUNT, DEFAULT_TICK_RATE_HZ};
use sr2_protocol::{AppSceneMode, DEFAULT_SIGNALING_URL, PlatformConfig, RenderBackend};

fn print_usage() {
    println!(
        "SR2 Clone (Linux Native)\n\
         Usage: sr2-app-desktop [OPTIONS]\n\n\
         Arena & P2P Multiplayer Options:\n\
         \x20 --room <ID>               Auto-join WebRTC P2P room on startup\n\
         \x20 --signaling <URL>         Matchbox signaling server URL (default: {DEFAULT_SIGNALING_URL})\n\
         \x20 --bench-cubes             Launch legacy Phase 0 300 falling cubes scene\n\n\
         Graphics & Scene Options:\n\
         \x20 -vk, --vk, --vulkan       Use Vulkan backend (default)\n\
         \x20 -gl, --gl, --opengl       Use OpenGL / GLES backend\n\
         \x20 --auto                    Let wgpu choose backend automatically\n\
         \x20 --cubes <N>               Number of cubes for --bench-cubes (default: {DEFAULT_CUBE_COUNT})\n\
         \x20 --tick-rate <HZ>          Fixed simulation tick rate (default: {DEFAULT_TICK_RATE_HZ})\n\
         \x20 --no-physics              Disable Rapier3D stepping in bench mode\n\
         \x20 --no-shadows              Disable directional light shadow maps\n\
         \x20 --no-msaa                 Disable 4x MSAA on the 3D camera\n\
         \x20 --no-vsync                Request AutoNoVsync present mode\n\n\
         Benchmark & Verification Options:\n\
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

fn parse_string_arg(args: &[String], idx: &mut usize, flag: &str) -> String {
    *idx += 1;
    let Some(val) = args.get(*idx) else {
        eprintln!("Missing value for {flag}");
        std::process::exit(2);
    };
    val.clone()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        print_usage();
        return;
    }

    let mut smoke_check = false;
    let mut smoke_ticks: u32 = 120;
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
            "--bench-cubes" => config.scene_mode = AppSceneMode::BenchCubes,
            "--cubes" => {
                config.scene_mode = AppSceneMode::BenchCubes;
                config.cube_count = parse_u32_arg(&args, &mut idx, "--cubes").max(1);
            }
            "--tick-rate" => {
                config.tick_rate_hz = parse_u32_arg(&args, &mut idx, "--tick-rate").clamp(1, 240);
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

    sr2_client_bevy::build_app(config, BridgeHandle::new()).run();
}
