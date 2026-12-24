use bevy::prelude::*;
use sr2_protocol::{PlatformConfig, SmokeStatus};
use sr2_simulation::{DEFAULT_TICK_RATE_HZ, SimWorld};

/// Runs a headless deterministic physics smoke check and returns a platform-tagged summary.
pub fn run_smoke_check(target: &str, ticks: u32) -> SmokeStatus {
    let mut sim = SimWorld::new(DEFAULT_TICK_RATE_HZ);
    for _ in 0..ticks {
        sim.step();
    }

    SmokeStatus {
        target: target.to_string(),
        engine: "Bevy 0.20 + Rapier3D 0.36".to_string(),
        tick_rate_hz: DEFAULT_TICK_RATE_HZ,
        ticks_executed: sim.tick,
        body_count: sim.body_count(),
        state_hash: sim.state_hash_hex(),
    }
}

/// Builds the shared Bevy `App` configured for the active target platform.
/// Full 300-cube scene, fixed-step accumulator, interpolation, and `UiCommand`/`HudSnapshot` bridge
/// will be wired in Task 0.2.
pub fn build_app(config: PlatformConfig) -> App {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins.set(WindowPlugin {
        primary_window: Some(Window {
            title: config.title,
            canvas: config.canvas_selector,
            fit_canvas_to_parent: true,
            prevent_default_event_handling: false,
            ..default()
        }),
        ..default()
    }));
    app
}
