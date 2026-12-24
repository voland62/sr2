use serde::{Deserialize, Serialize};

/// Platform-agnostic configuration passed into `sr2_client_bevy::build_app`.
#[derive(Debug, Clone)]
pub struct PlatformConfig {
    pub title: String,
    /// Optional HTML canvas selector (used on Web WASM, `None` on Desktop/Android).
    pub canvas_selector: Option<String>,
}

impl Default for PlatformConfig {
    fn default() -> Self {
        Self {
            title: "SR2 Clone".to_string(),
            canvas_selector: None,
        }
    }
}

/// Commands sent from any UI layer (React in Web, Bevy UI on Native/Android) into the game.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiCommand {
    SetPaused { paused: bool },
    RespawnCubes { seed: u64, count: u32 },
    SetUiCapturesInput { captured: bool },
}

/// Compact HUD telemetry snapshot emitted from the game at 5-10 Hz.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HudSnapshot {
    pub tick: u64,
    pub tick_rate_hz: u32,
    pub fps: f32,
    pub sim_tick_ms: f32,
    pub body_count: usize,
    pub paused: bool,
    pub state_hash: String,
}

/// Phase 0.1 smoke check payload returned by both Web (WASM) and Native Linux (`--smoke-check`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmokeStatus {
    pub target: String,
    pub engine: String,
    pub tick_rate_hz: u32,
    pub ticks_executed: u64,
    pub body_count: usize,
    pub state_hash: String,
}
