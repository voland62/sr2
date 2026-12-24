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
    /// Number of dynamic cubes spawned in the Phase 0 scene.
    pub cube_count: u32,
    /// Fixed simulation tick rate (Hz), e.g. 60 or 15.
    pub tick_rate_hz: u32,
    /// Whether Rapier3D physics stepping is active (disable with `--no-physics` to isolate render).
    pub enable_physics: bool,
    /// Whether directional light shadow maps are enabled.
    pub enable_shadows: bool,
    /// Whether 4x MSAA is enabled on the 3D camera.
    pub enable_msaa: bool,
    /// Whether VSync (`AutoVsync`) is enabled (`false` requests `AutoNoVsync`).
    pub enable_vsync: bool,
    /// When `Some(n)`, run for `bench_warmup_frames + n` frames, emit a JSON `BenchReport`, and exit.
    pub bench_frames: Option<u32>,
    /// Number of initial warmup frames discarded before recording benchmark metrics.
    pub bench_warmup_frames: u32,
}

impl Default for PlatformConfig {
    fn default() -> Self {
        Self {
            title: "SR2 Clone".to_string(),
            canvas_selector: None,
            render_backend: RenderBackend::Auto,
            cube_count: 300,
            tick_rate_hz: 15,
            enable_physics: true,
            enable_shadows: true,
            enable_msaa: true,
            enable_vsync: true,
            bench_frames: None,
            bench_warmup_frames: 30,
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
            tick_rate_hz: 15,
            fps: 0.0,
            sim_tick_ms: 0.0,
            body_count: 0,
            paused: false,
            ui_captures_input: false,
            camera_distance: 28.0,
            camera_yaw_deg: 37.0,
            seed: 0x5EED_0001,
            state_hash: String::new(),
        }
    }
}

/// Deterministic headless benchmark & cross-platform hash report (Phase 0.3.2 / 0.3.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeterminismBenchReport {
    pub target: String,
    pub engine: String,
    pub tick_rate_hz: u32,
    pub ticks_executed: u64,
    pub body_count: usize,
    pub total_sim_ms: f32,
    pub avg_tick_ms: f32,
    pub state_hash: String,
}

/// Native/graphical pipeline benchmark report emitted when `--bench-frames <N>` finishes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchReport {
    pub backend: String,
    pub cube_count: u32,
    pub tick_rate_hz: u32,
    pub physics: bool,
    pub shadows: bool,
    pub msaa: bool,
    pub vsync: bool,
    pub ttff_ms: f32,
    pub warmup_frames: u32,
    pub frames_measured: u32,
    pub avg_fps: f32,
    pub one_percent_low_fps: f32,
    pub frame_ms_avg: f32,
    pub frame_ms_p50: f32,
    pub frame_ms_p95: f32,
    pub frame_ms_p99: f32,
    pub frame_ms_max: f32,
    pub sim_ticks_executed: u64,
    pub sim_tick_ms_avg: f32,
    pub sim_tick_ms_p99: f32,
    pub sim_tick_ms_max: f32,
}

/// Legacy Phase 0.1 smoke status alias kept for compatibility.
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
    fn bench_reports_json_roundtrip() {
        let det = DeterminismBenchReport {
            target: "x86_64-linux-native".to_string(),
            engine: "Bevy 0.20 + Rapier3D 0.36".to_string(),
            tick_rate_hz: 60,
            ticks_executed: 1000,
            body_count: 300,
            total_sim_ms: 420.5,
            avg_tick_ms: 0.4205,
            state_hash: "abcdef01".to_string(),
        };
        let json = serde_json::to_string(&det).expect("serialize DeterminismBenchReport");
        let decoded: DeterminismBenchReport =
            serde_json::from_str(&json).expect("deserialize DeterminismBenchReport");
        assert_eq!(decoded, det);

        let bench = BenchReport {
            backend: "GL".to_string(),
            cube_count: 300,
            tick_rate_hz: 60,
            physics: true,
            shadows: false,
            msaa: false,
            vsync: true,
            ttff_ms: 412.0,
            warmup_frames: 30,
            frames_measured: 180,
            avg_fps: 59.8,
            one_percent_low_fps: 55.2,
            frame_ms_avg: 16.7,
            frame_ms_p50: 16.6,
            frame_ms_p95: 17.4,
            frame_ms_p99: 18.1,
            frame_ms_max: 21.0,
            sim_ticks_executed: 180,
            sim_tick_ms_avg: 0.85,
            sim_tick_ms_p99: 1.4,
            sim_tick_ms_max: 1.9,
        };
        let bench_json = serde_json::to_string(&bench).expect("serialize BenchReport");
        let bench_decoded: BenchReport =
            serde_json::from_str(&bench_json).expect("deserialize BenchReport");
        assert_eq!(bench_decoded, bench);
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
