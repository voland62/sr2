use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Deserialize;
use sr2_client_bevy::{
    ActiveControls, BridgeHandle, ControlsProfile, DEFAULT_CUBE_COUNT, DEFAULT_TICK_RATE_HZ,
    EdgeScrollMode,
};
use sr2_protocol::{
    AppSceneMode, DEFAULT_SIGNALING_URL, LIGHTYEAR_DEFAULT_HISTORY_WINDOW_TICKS,
    LIGHTYEAR_DEFAULT_INPUT_DELAY_TICKS, LIGHTYEAR_DEFAULT_PREDICTION_WINDOW_TICKS,
    LIGHTYEAR_DEFAULT_TICK_RATE_HZ, NetProvider, NetSyncMode, PlatformConfig, RenderBackend,
    UiCommand,
};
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

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WebAppLaunchConfig {
    canvas_selector: Option<String>,
    room: Option<String>,
    signaling_url: Option<String>,
    provider: Option<String>,
    sync: Option<String>,
    tick_rate_hz: Option<u32>,
    input_delay_ticks: Option<u16>,
    prediction_window_ticks: Option<u16>,
    history_window_ticks: Option<u16>,
    room_seed_override: Option<u64>,
    enable_telemetry: Option<bool>,
    enable_shadows: Option<bool>,
    enable_msaa: Option<bool>,
    controls_json: Option<String>,
    edge_scroll_mode: Option<String>,
}

fn parse_provider(raw: &str) -> Result<NetProvider, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "reference" | "ref" => Ok(NetProvider::Reference),
        "lightyear" | "ly" => Ok(NetProvider::Lightyear),
        other => Err(format!(
            "Unknown provider '{other}'. Expected 'reference' or 'lightyear'."
        )),
    }
}

fn parse_sync_mode(raw: &str) -> Result<NetSyncMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "state-sync" | "state_sync" | "statesync" => Ok(NetSyncMode::StateSync),
        "lockstep" => Ok(NetSyncMode::Lockstep),
        "rollback" => Ok(NetSyncMode::Rollback),
        other => Err(format!(
            "Unknown sync mode '{other}'. Expected 'state-sync', 'lockstep', or 'rollback'."
        )),
    }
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

/// Starts the Bevy 3D application (Walking Cube Arena + unified `bevy_ui` HUD) bound to `<canvas>`
/// using the default network configuration.
#[wasm_bindgen]
pub fn start_web_app(
    canvas_selector: String,
    initial_room: Option<String>,
    signaling_url: Option<String>,
) {
    let bridge = web_bridge().clone();
    let mut config = PlatformConfig {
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
    if sr2_client_bevy::DEFAULT_ARENA_PROVIDER == NetProvider::Lightyear {
        config.apply_lightyear_rollback_defaults();
    }
    sr2_client_bevy::build_app(config, bridge).run();
}

/// Starts the Bevy 3D application with an explicit JSON configuration (provider, sync mode,
/// tick rate, input delay, prediction/history windows, opt-in telemetry).
///
/// Validates the configuration and compiled backend features up front and returns an explicit
/// `Err(JsValue)` instead of silently falling back to a different backend.
#[wasm_bindgen]
pub fn start_web_app_with_config(config_json: String) -> Result<(), JsValue> {
    let launch: WebAppLaunchConfig = serde_json::from_str(&config_json)
        .map_err(|err| JsValue::from_str(&format!("Invalid launch config JSON: {err}")))?;

    let mut config = PlatformConfig {
        title: "SR2 Clone (Web)".to_string(),
        canvas_selector: Some(
            launch
                .canvas_selector
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "#game-canvas".to_string()),
        ),
        render_backend: RenderBackend::Auto,
        scene_mode: AppSceneMode::Arena,
        initial_room_id: launch.room.filter(|s| !s.trim().is_empty()),
        signaling_url: launch
            .signaling_url
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_SIGNALING_URL.to_string()),
        net_provider: sr2_client_bevy::DEFAULT_ARENA_PROVIDER,
        room_seed_override: launch.room_seed_override,
        enable_telemetry_capture: launch.enable_telemetry.unwrap_or(false),
        enable_shadows: launch.enable_shadows.unwrap_or(true),
        enable_msaa: launch.enable_msaa.unwrap_or(true),
        ..PlatformConfig::default()
    };

    if let Some(raw_provider) = launch.provider.as_deref().filter(|s| !s.trim().is_empty()) {
        config.net_provider =
            parse_provider(raw_provider).map_err(|e| JsValue::from_str(&e))?;
    }

    let sync_explicit = launch
        .sync
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if let Some(raw_sync) = launch.sync.as_deref().filter(|s| !s.trim().is_empty()) {
        config.net_sync_mode = parse_sync_mode(raw_sync).map_err(|e| JsValue::from_str(&e))?;
    }

    if config.net_provider == NetProvider::Lightyear {
        if !sync_explicit {
            config.net_sync_mode = NetSyncMode::Rollback;
        }
        config.tick_rate_hz = launch
            .tick_rate_hz
            .unwrap_or(LIGHTYEAR_DEFAULT_TICK_RATE_HZ)
            .clamp(1, 240);
        config.input_delay_ticks = launch
            .input_delay_ticks
            .unwrap_or(LIGHTYEAR_DEFAULT_INPUT_DELAY_TICKS);
        config.prediction_window_ticks = launch.prediction_window_ticks.unwrap_or(
            if config.net_sync_mode == NetSyncMode::Lockstep {
                0
            } else {
                LIGHTYEAR_DEFAULT_PREDICTION_WINDOW_TICKS
            },
        );
        config.history_window_ticks = launch
            .history_window_ticks
            .unwrap_or(LIGHTYEAR_DEFAULT_HISTORY_WINDOW_TICKS);
    } else {
        if let Some(hz) = launch.tick_rate_hz {
            config.tick_rate_hz = hz.clamp(1, 240);
        }
        if let Some(d) = launch.input_delay_ticks {
            config.input_delay_ticks = d;
        }
        if let Some(w) = launch.prediction_window_ticks {
            config.prediction_window_ticks = w;
        }
        if let Some(h) = launch.history_window_ticks {
            config.history_window_ticks = h;
        }
    }

    sr2_client_bevy::validate_platform_config(&config).map_err(|err| JsValue::from_str(&err))?;

    let (mut profile, mut warnings) = match launch.controls_json.as_deref() {
        Some(raw) if !raw.trim().is_empty() => ControlsProfile::from_json_with_fallback(raw),
        _ => (ControlsProfile::classic(), Vec::new()),
    };
    if let Some(raw_edge) = launch
        .edge_scroll_mode
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        if let Some(mode) = EdgeScrollMode::parse(raw_edge) {
            profile.edge_scroll.mode = mode;
        } else {
            warnings.push(format!(
                "Unknown edge_scroll_mode '{raw_edge}'; kept {:?}",
                profile.edge_scroll.mode
            ));
        }
    }

    let source = if launch.controls_json.is_some() {
        "web:localStorage".to_string()
    } else {
        "built-in:classic".to_string()
    };
    let active_controls = ActiveControls::new(profile, source, warnings);

    let bridge = web_bridge().clone();
    sr2_client_bevy::build_app_with_controls(config, bridge, active_controls).run();
    Ok(())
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

/// Drains opt-in structured client telemetry records (tick records, rollback corrections,
/// epoch transitions, visible frame latency, HUD samples) as a JSON object `{ events, dropped }`.
#[wasm_bindgen]
pub fn drain_client_telemetry_json() -> String {
    let (events, dropped) = web_bridge().drain_telemetry();
    serde_json::json!({
        "events": events,
        "dropped": dropped,
    })
    .to_string()
}

/// Reports real browser fullscreen state for the game canvas (`document.fullscreenElement`).
#[wasm_bindgen]
pub fn set_web_fullscreen(fullscreen: bool) {
    web_bridge().set_web_fullscreen(fullscreen);
}

/// Reports real browser pointer-lock state (`document.pointerLockElement === canvas`).
#[wasm_bindgen]
pub fn set_web_pointer_locked(locked: bool) {
    web_bridge().set_web_pointer_locked(locked);
}

/// Returns the built-in default `"classic"` controls profile as pretty-printed JSON.
#[wasm_bindgen]
pub fn get_default_controls_json() -> String {
    ControlsProfile::classic().to_pretty_json()
}

/// Returns the currently active sanitized controls profile as JSON.
#[wasm_bindgen]
pub fn get_active_controls_json() -> String {
    web_bridge().active_controls_json()
}

/// Validates and queues a new JSON controls profile to be hot-applied without reload/recompilation.
#[wasm_bindgen]
pub fn set_controls_profile_json(profile_json: String) -> String {
    let (profile, warnings) = ControlsProfile::from_json_with_fallback(&profile_json);
    let sanitized_json = profile.to_pretty_json();
    web_bridge().queue_controls_json(sanitized_json.clone());
    serde_json::json!({
        "profile": profile,
        "warnings": warnings,
    })
    .to_string()
}
