use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use sr2_client_bevy::{BridgeHandle, DEFAULT_CUBE_COUNT, DEFAULT_TICK_RATE_HZ};
use sr2_protocol::{AppSceneMode, DEFAULT_SIGNALING_URL, PlatformConfig, RenderBackend, UiCommand};
use wasm_bindgen::prelude::*;

#[cfg(feature = "net-lightyear")]
mod lightyear_web;
#[cfg(feature = "net-lightyear")]
pub use lightyear_web::*;

static WEB_BRIDGE: OnceLock<BridgeHandle> = OnceLock::new();
static LAST_POLLED_SEQ: AtomicU64 = AtomicU64::new(0);

fn web_bridge() -> &'static BridgeHandle {
    WEB_BRIDGE.get_or_init(BridgeHandle::new)
}

/// Deterministic headless smoke-test entrypoint exported to JS/Vite.
#[wasm_bindgen]
pub fn run_smoke_check(ticks: u32, cube_count: Option<u32>) -> String {
    let count = cube_count.unwrap_or(DEFAULT_CUBE_COUNT);
    let status = sr2_client_bevy::run_smoke_check("wasm32-web", ticks, count);
    serde_json::to_string(&status).unwrap_or_else(|_| "{}".to_string())
}

/// Timed headless deterministic benchmark (Phase 0.3.2/0.3.3) exported to JS/Vite.
#[wasm_bindgen]
pub fn run_determinism_bench(
    ticks: u32,
    cube_count: Option<u32>,
    tick_rate_hz: Option<u32>,
) -> String {
    let count = cube_count.unwrap_or(DEFAULT_CUBE_COUNT);
    let hz = tick_rate_hz.unwrap_or(DEFAULT_TICK_RATE_HZ);
    let report = sr2_client_bevy::run_determinism_bench("wasm32-web", ticks, count, hz);
    serde_json::to_string(&report).unwrap_or_else(|_| "{}".to_string())
}

/// Starts the Bevy 3D application (Walking Cube Arena + unified `bevy_ui` HUD) bound to `<canvas>`.
#[wasm_bindgen]
pub fn start_web_app(
    canvas_selector: String,
    initial_room: Option<String>,
    signaling_url: Option<String>,
) {
    let bridge = web_bridge().clone();
    let config = PlatformConfig {
        title: "SR2 Clone (Web)".to_string(),
        canvas_selector: Some(canvas_selector),
        render_backend: RenderBackend::Auto,
        scene_mode: AppSceneMode::Arena,
        initial_room_id: initial_room.filter(|s| !s.trim().is_empty()),
        signaling_url: signaling_url
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_SIGNALING_URL.to_string()),
        ..PlatformConfig::default()
    };
    sr2_client_bevy::build_app(config, bridge).run();
}

/// Sends a serialized `UiCommand` from JS/debug hooks into the Bevy simulation loop.
#[wasm_bindgen]
pub fn send_ui_command(command_json: String) -> Result<(), JsValue> {
    let cmd: UiCommand = serde_json::from_str(&command_json)
        .map_err(|err| JsValue::from_str(&format!("Invalid UiCommand JSON: {err}")))?;
    web_bridge().push_command(cmd);
    Ok(())
}

/// Returns the latest `HudSnapshot` as JSON only if a new 10 Hz snapshot has been published.
#[wasm_bindgen]
pub fn poll_hud_snapshot() -> Option<String> {
    let mut seq = LAST_POLLED_SEQ.load(Ordering::Relaxed);
    let snapshot = web_bridge().poll_snapshot_if_changed(&mut seq)?;
    LAST_POLLED_SEQ.store(seq, Ordering::Relaxed);
    serde_json::to_string(&snapshot).ok()
}
