use sr2_client_bevy::{BridgeHandle, DEFAULT_CUBE_COUNT};
use sr2_protocol::PlatformConfig;

fn main() {
    let args: Vec<String> = std::env::args().collect();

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

    let config = PlatformConfig {
        title: "SR2 Clone (Linux Native) — Space: Pause | R: Respawn | WASD/Wheel: Camera"
            .to_string(),
        canvas_selector: None,
    };
    sr2_client_bevy::build_app(config, BridgeHandle::new()).run();
}
