use bevy_render as _;
use sr2_client_bevy::{BridgeHandle, DEFAULT_CUBE_COUNT};
use sr2_protocol::{PlatformConfig, RenderBackend};

fn print_usage() {
    println!(
        "SR2 Clone (Linux Native)\n\
         Usage: sr2-app-desktop [OPTIONS]\n\n\
         Options:\n\
         \x20 -vk, --vk, --vulkan       Use Vulkan backend (default)\n\
         \x20 -gl, --gl, --opengl       Use OpenGL / GLES backend\n\
         \x20 --auto                    Let wgpu choose backend automatically\n\
         \x20 --smoke-check             Run headless deterministic physics check and exit\n\
         \x20 --ticks <N>               Number of ticks for --smoke-check (default: 120)\n\
         \x20 --cubes <N>               Number of cubes for --smoke-check (default: {DEFAULT_CUBE_COUNT})\n\
         \x20 -h, --help                Show this help"
    );
}

fn main() {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        print_usage();
        return;
    }

    if args.iter().any(|arg| arg == "--smoke-check") {
        let ticks = args
            .windows(2)
            .find(|w| w[0] == "--ticks")
            .and_then(|w| w[1].parse::<u32>().ok())
            .unwrap_or(120);
        let cubes = args
            .windows(2)
            .find(|w| w[0] == "--cubes")
            .and_then(|w| w[1].parse::<u32>().ok())
            .unwrap_or(DEFAULT_CUBE_COUNT);

        let status = sr2_client_bevy::run_smoke_check("x86_64-linux-native", ticks, cubes);
        println!(
            "{}",
            serde_json::to_string_pretty(&status).unwrap_or_else(|_| "{}".to_string())
        );
        return;
    }

    let mut render_backend = RenderBackend::Vulkan;
    for arg in args.iter().skip(1) {
        match arg.as_str() {
            "-gl" | "--gl" | "--opengl" => render_backend = RenderBackend::Gl,
            "-vk" | "--vk" | "--vulkan" => render_backend = RenderBackend::Vulkan,
            "--auto" => render_backend = RenderBackend::Auto,
            other => {
                eprintln!("Unknown option: {other}\n");
                print_usage();
                std::process::exit(2);
            }
        }
    }

    let config = PlatformConfig {
        title: "SR2 Clone (Linux Native)".to_string(),
        canvas_selector: None,
        render_backend,
    };
    sr2_client_bevy::build_app(config, BridgeHandle::new()).run();
}
