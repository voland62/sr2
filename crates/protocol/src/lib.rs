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
        let cmd = UiCommand::RespawnCubes {
            seed: 42,
            count: 300,
        };
        let json = serde_json::to_string(&cmd).expect("serialize UiCommand");
        assert!(json.contains(r#""type":"respawn_cubes""#));

        let decoded: UiCommand = serde_json::from_str(&json).expect("deserialize UiCommand");
        match decoded {
            UiCommand::RespawnCubes { seed, count } => {
                assert_eq!(seed, 42);
                assert_eq!(count, 300);
            }
            other => panic!("unexpected variant: {other:?}"),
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
            state_hash: "deadbeef".to_string(),
        };
        let json = serde_json::to_string(&snap).expect("serialize HudSnapshot");
        let decoded: HudSnapshot = serde_json::from_str(&json).expect("deserialize HudSnapshot");
        assert_eq!(decoded.tick, 1000);
        assert_eq!(decoded.body_count, 300);
        assert_eq!(decoded.state_hash, "deadbeef");
    }

    #[test]
    fn smoke_status_json_roundtrip() {
        let status = SmokeStatus {
            target: "x86_64-linux-native".to_string(),
            engine: "Bevy 0.20 + Rapier3D 0.36".to_string(),
            tick_rate_hz: 60,
            ticks_executed: 120,
            body_count: 1,
            state_hash: "001e9894".to_string(),
        };
        let json = serde_json::to_string(&status).expect("serialize SmokeStatus");
        let decoded: SmokeStatus = serde_json::from_str(&json).expect("deserialize SmokeStatus");
        assert_eq!(decoded, status);
    }
}
