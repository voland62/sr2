use serde::{Deserialize, Serialize};

/// Requested graphics backend for the Bevy renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RenderBackend {
    #[default]
    Auto,
    Vulkan,
    Gl,
}

impl RenderBackend {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Auto => "AUTO",
            Self::Vulkan => "VK",
            Self::Gl => "GL",
        }
    }
}

/// Platform-agnostic configuration passed into `sr2_client_bevy::build_app`.
#[derive(Debug, Clone)]
pub struct PlatformConfig {
    pub title: String,
    /// Optional HTML canvas selector (used on Web WASM, `None` on Desktop/Android).
    pub canvas_selector: Option<String>,
    /// Graphics backend preference (Vulkan / OpenGL-GLES / Auto).
    pub render_backend: RenderBackend,
}

impl Default for PlatformConfig {
    fn default() -> Self {
        Self {
            title: "SR2 Clone".to_string(),
            canvas_selector: None,
            render_backend: RenderBackend::Auto,
        }
    }
}

/// Commands sent from any UI layer (React in Web, Bevy UI on Native/Android) into the game.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiCommand {
    SetPaused { paused: bool },
    RespawnCubes { seed: u64, count: u32 },
    SetUiCapturesInput { captured: bool },
    SetTickRate { tick_rate_hz: u32 },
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
    pub ui_captures_input: bool,
    pub camera_distance: f32,
    pub camera_yaw_deg: f32,
    pub seed: u64,
    pub state_hash: String,
}

impl Default for HudSnapshot {
    fn default() -> Self {
        Self {
            tick: 0,
            tick_rate_hz: 60,
            fps: 0.0,
            sim_tick_ms: 0.0,
            body_count: 0,
            paused: false,
            ui_captures_input: false,
            camera_distance: 32.0,
            camera_yaw_deg: 35.0,
            seed: 0x5EED_0001,
            state_hash: String::new(),
        }
    }
}

/// Deterministic smoke check payload returned by both Web (WASM) and Native Linux (`--smoke-check`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmokeStatus {
    pub target: String,
    pub engine: String,
    pub tick_rate_hz: u32,
    pub ticks_executed: u64,
    pub body_count: usize,
    pub state_hash: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_command_json_roundtrip() {
        let commands = [
            UiCommand::SetPaused { paused: true },
            UiCommand::RespawnCubes {
                seed: 42,
                count: 300,
            },
            UiCommand::SetUiCapturesInput { captured: true },
            UiCommand::SetTickRate { tick_rate_hz: 15 },
        ];

        for cmd in commands {
            let json = serde_json::to_string(&cmd).expect("serialize UiCommand");
            let decoded: UiCommand = serde_json::from_str(&json).expect("deserialize UiCommand");
            assert_eq!(decoded, cmd);
        }
    }

    #[test]
    fn hud_snapshot_json_roundtrip() {
        let snap = HudSnapshot {
            tick: 1000,
            tick_rate_hz: 60,
            fps: 59.9,
            sim_tick_ms: 2.35,
            body_count: 300,
            paused: false,
            ui_captures_input: true,
            camera_distance: 28.5,
            camera_yaw_deg: 45.0,
            seed: 12345,
            state_hash: "deadbeef".to_string(),
        };
        let json = serde_json::to_string(&snap).expect("serialize HudSnapshot");
        let decoded: HudSnapshot = serde_json::from_str(&json).expect("deserialize HudSnapshot");
        assert_eq!(decoded.tick, 1000);
        assert_eq!(decoded.body_count, 300);
        assert!(decoded.ui_captures_input);
        assert_eq!(decoded.seed, 12345);
        assert_eq!(decoded.state_hash, "deadbeef");
    }

    #[test]
    fn smoke_status_json_roundtrip() {
        let status = SmokeStatus {
            target: "x86_64-linux-native".to_string(),
            engine: "Bevy 0.20 + Rapier3D 0.36".to_string(),
            tick_rate_hz: 60,
            ticks_executed: 120,
            body_count: 300,
            state_hash: "001e9894".to_string(),
        };
        let json = serde_json::to_string(&status).expect("serialize SmokeStatus");
        let decoded: SmokeStatus = serde_json::from_str(&json).expect("deserialize SmokeStatus");
        assert_eq!(decoded, status);
    }
}
