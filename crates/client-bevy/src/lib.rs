mod arena_scene;
#[cfg(not(target_arch = "wasm32"))]
mod chassis_asset;
mod bench_scene;
pub mod camera;
pub mod input;
pub mod session_adapter;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use bevy::platform::time::Instant;
use bevy::prelude::*;
use bevy::render::RenderPlugin;
#[cfg(not(target_arch = "wasm32"))]
use bevy::render::settings::Backends;
use bevy::render::settings::{RenderCreation, WgpuSettings};
use bevy::window::PresentMode;
#[cfg(not(target_arch = "wasm32"))]
use sr2_protocol::RenderBackend;
use sr2_protocol::{
    AppSceneMode, DeterminismBenchReport, HudSnapshot, PlatformConfig, SmokeStatus, UiCommand,
};
pub use sr2_simulation::{DEFAULT_CUBE_COUNT, DEFAULT_SEED, DEFAULT_TICK_RATE_HZ};
use sr2_simulation::SimWorld;

use arena_scene::ArenaScenePlugin;
use bench_scene::BenchCubesPlugin;
pub use input::{ActiveControls, ControlsProfile, EdgeScrollMode};
pub use session_adapter::ArenaSessionAdapter;

/// Default for interactive clients only. Benchmark and stand-alone reference
/// configurations keep their own tick rates and settings.
pub const DEFAULT_ARENA_PROVIDER: sr2_protocol::NetProvider = if cfg!(feature = "net-lightyear") {
    sr2_protocol::NetProvider::Lightyear
} else {
    sr2_protocol::NetProvider::Reference
};

pub(crate) const TELEMETRY_INTERVAL_SECS: f32 = 0.1; // 10 Hz HUD snapshot rate
pub(crate) const MAX_FRAME_DT_SECS: f32 = 0.1; // Spiral-of-death cap
const TELEMETRY_RING_CAP: usize = 8192;

#[derive(Default)]
struct BridgeInner {
    pending_commands: VecDeque<UiCommand>,
    latest_snapshot: HudSnapshot,
    snapshot_seq: u64,
    telemetry_events: VecDeque<serde_json::Value>,
    telemetry_dropped: u64,
    web_fullscreen: bool,
    web_pointer_locked: bool,
    pending_controls_json: Option<String>,
    active_controls_json: String,
}

/// Platform-agnostic, thread-safe command/telemetry bridge between any UI layer and Bevy.
#[derive(Clone, Default, Resource)]
pub struct BridgeHandle {
    inner: Arc<Mutex<BridgeInner>>,
}

impl BridgeHandle {
    pub fn new() -> Self {
        let handle = Self::default();
        handle.set_active_controls_json(ControlsProfile::classic().to_pretty_json());
        handle
    }

    pub fn push_command(&self, cmd: UiCommand) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.pending_commands.push_back(cmd);
        }
    }

    pub fn drain_commands(&self) -> Vec<UiCommand> {
        if let Ok(mut guard) = self.inner.lock() {
            guard.pending_commands.drain(..).collect()
        } else {
            Vec::new()
        }
    }

    pub fn publish_snapshot(&self, snapshot: HudSnapshot) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.latest_snapshot = snapshot;
            guard.snapshot_seq = guard.snapshot_seq.wrapping_add(1);
        }
    }

    pub fn poll_snapshot_if_changed(&self, last_seq: &mut u64) -> Option<HudSnapshot> {
        let guard = self.inner.lock().ok()?;
        if guard.snapshot_seq == *last_seq {
            return None;
        }
        *last_seq = guard.snapshot_seq;
        Some(guard.latest_snapshot.clone())
    }

    /// Appends an opt-in diagnostic telemetry record (bounded FIFO ring; zero cost when unused).
    pub fn push_telemetry(&self, record: serde_json::Value) {
        if let Ok(mut guard) = self.inner.lock() {
            if guard.telemetry_events.len() >= TELEMETRY_RING_CAP {
                guard.telemetry_events.pop_front();
                guard.telemetry_dropped = guard.telemetry_dropped.saturating_add(1);
            }
            guard.telemetry_events.push_back(record);
        }
    }

    /// Drains all buffered opt-in telemetry records and returns `(records, dropped_count)`.
    pub fn drain_telemetry(&self) -> (Vec<serde_json::Value>, u64) {
        if let Ok(mut guard) = self.inner.lock() {
            let events = guard.telemetry_events.drain(..).collect();
            let dropped = guard.telemetry_dropped;
            (events, dropped)
        } else {
            (Vec::new(), 0)
        }
    }

    /// Updates real browser fullscreen state (`document.fullscreenElement` contains the game canvas).
    pub fn set_web_fullscreen(&self, fullscreen: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.web_fullscreen = fullscreen;
        }
    }

    pub fn web_fullscreen(&self) -> bool {
        self.inner
            .lock()
            .map(|g| g.web_fullscreen)
            .unwrap_or(false)
    }

    /// Updates real browser pointer-lock state (`document.pointerLockElement === canvas`).
    pub fn set_web_pointer_locked(&self, locked: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.web_pointer_locked = locked;
        }
    }

    pub fn web_pointer_locked(&self) -> bool {
        self.inner
            .lock()
            .map(|g| g.web_pointer_locked)
            .unwrap_or(false)
    }

    /// Queues a JSON controls profile update to be validated and hot-applied by the Bevy loop.
    pub fn queue_controls_json(&self, json: String) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.pending_controls_json = Some(json);
        }
    }

    pub fn take_pending_controls_json(&self) -> Option<String> {
        self.inner
            .lock()
            .ok()
            .and_then(|mut g| g.pending_controls_json.take())
    }

    pub fn set_active_controls_json(&self, json: String) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.active_controls_json = json;
        }
    }

    pub fn active_controls_json(&self) -> String {
        self.inner
            .lock()
            .map(|g| g.active_controls_json.clone())
            .unwrap_or_else(|_| ControlsProfile::classic().to_pretty_json())
    }
}

/// Validates platform network provider/sync configuration and compile-time feature availability
/// BEFORE creating any graphical window or Bevy `App`.
pub fn validate_platform_config(config: &PlatformConfig) -> Result<(), String> {
    if config.scene_mode == AppSceneMode::Arena {
        ArenaSessionAdapter::validate_config(config)?;
    }
    Ok(())
}

/// Runs a headless deterministic physics smoke check and returns a platform-tagged summary.
pub fn run_smoke_check(target: &str, ticks: u32, cube_count: u32) -> SmokeStatus {
    let report = run_determinism_bench(target, ticks, cube_count, DEFAULT_TICK_RATE_HZ);
    SmokeStatus {
        target: report.target,
        engine: report.engine,
        tick_rate_hz: report.tick_rate_hz,
        ticks_executed: report.ticks_executed,
        body_count: report.body_count,
        state_hash: report.state_hash,
    }
}

/// Runs a timed headless deterministic benchmark (`ticks` fixed steps) and returns SHA-256 + timing.
pub fn run_determinism_bench(
    target: &str,
    ticks: u32,
    cube_count: u32,
    tick_rate_hz: u32,
) -> DeterminismBenchReport {
    let mut sim = SimWorld::new_with_config(tick_rate_hz, DEFAULT_SEED, cube_count);
    let start = Instant::now();
    for _ in 0..ticks {
        sim.step();
    }
    let total_sim_ms = start.elapsed().as_secs_f32() * 1000.0;
    let avg_tick_ms = if ticks > 0 {
        total_sim_ms / ticks as f32
    } else {
        0.0
    };

    DeterminismBenchReport {
        target: target.to_string(),
        engine: "Bevy 0.20 + Rapier3D 0.36".to_string(),
        tick_rate_hz: sim.tick_rate_hz,
        ticks_executed: sim.tick,
        body_count: sim.body_count(),
        total_sim_ms,
        avg_tick_ms,
        state_hash: sim.state_hash_hex(),
    }
}

#[derive(Resource)]
pub(crate) struct SceneOptions {
    pub enable_shadows: bool,
    pub enable_msaa: bool,
}

#[derive(Resource)]
pub(crate) struct WindowTitleMeta {
    pub base_title: String,
    pub backend_label: &'static str,
    pub update_window_title: bool,
    pub timer: f32,
}

/// Native OpenGL/GLES initializer for Bevy 0.20 + wgpu 30.
///
/// Bevy 0.20.1's `RenderCreation::Automatic` passes `display: None` into `wgpu::InstanceDescriptor`,
/// which causes `wgpu-hal::gles` on Linux Wayland/X11 to fall back to `EGL_MESA_platform_surfaceless`
/// (`present_modes: []`). This plugin runs right after `WinitPlugin`, reads `DisplayHandleWrapper`
/// from the winit `EventLoop`, and constructs `RenderCreation::manual(...)` with the real display handle.
#[cfg(not(target_arch = "wasm32"))]
struct GlManualRenderPlugin;

#[cfg(not(target_arch = "wasm32"))]
impl Plugin for GlManualRenderPlugin {
    fn build(&self, app: &mut App) {
        use bevy::render::renderer::{
            RenderAdapter, RenderAdapterInfo, RenderDevice, RenderInstance, RenderQueue,
        };
        use bevy::winit::DisplayHandleWrapper;

        let display_handle = app
            .world()
            .get_resource::<DisplayHandleWrapper>()
            .map(|wrapper| wrapper.0.clone())
            .expect(
                "WinitPlugin must run before GlManualRenderPlugin to provide DisplayHandleWrapper",
            );

        let mut instance_descriptor =
            wgpu::InstanceDescriptor::new_with_display_handle(Box::new(display_handle));
        instance_descriptor.backends = Backends::GL;

        let instance = wgpu::Instance::new(instance_descriptor);

        let (adapter, device, queue) = bevy::tasks::block_on(async {
            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: None,
                    force_fallback_adapter: false,
                    apply_limit_buckets: false,
                })
                .await
                .expect("Failed to find an OpenGL/GLES GPU adapter");

            let adapter_info = adapter.get_info();
            info!("Initialized native GL adapter: {:?}", adapter_info);

            let mut features = adapter.features();
            if adapter_info.device_type == wgpu::DeviceType::DiscreteGpu {
                features.remove(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS);
            }
            let mut limits = adapter.limits();
            // Cap storage textures to 4 on GL/GLES so Bevy's SSAO compute pipeline (which hits a
            // naga GLSL `textureGatherOffset(sampler2DShadow, ...)` bug on OpenGL 4.3) cleanly skips.
            limits.max_storage_textures_per_shader_stage =
                limits.max_storage_textures_per_shader_stage.min(4);

            let (device, queue) = adapter
                .request_device(&wgpu::DeviceDescriptor {
                    label: Some("sr2-gl-device"),
                    required_features: features,
                    required_limits: limits,
                    // SAFETY: mirrors bevy_render::renderer::initialize_renderer
                    experimental_features: unsafe { wgpu::ExperimentalFeatures::enabled() },
                    memory_hints: wgpu::MemoryHints::default(),
                    trace: wgpu::Trace::Off,
                })
                .await
                .expect("Failed to create OpenGL/GLES wgpu device");

            (adapter, device, queue)
        });

        let adapter_info = adapter.get_info();
        // Software GL can hold the shared context past wgpu’s lock timeout while
        // compiling shaders. Serialize pipeline creation only on CPU adapters.
        let synchronous_pipeline_compilation = adapter_info.device_type == wgpu::DeviceType::Cpu;
        let render_creation = RenderCreation::manual(
            RenderDevice::from(device),
            RenderQueue::new(queue),
            RenderAdapterInfo::new(adapter_info),
            RenderAdapter::new(adapter),
            RenderInstance::new(instance),
        );

        app.add_plugins(RenderPlugin {
            render_creation,
            synchronous_pipeline_compilation,
            ..default()
        });
    }
}

/// Builds the shared Bevy `App` configured for the active target platform (Web WASM / Linux / Android)
/// using the built-in `"classic"` SR2 controls profile.
pub fn build_app(config: PlatformConfig, bridge: BridgeHandle) -> App {
    build_app_with_controls(config, bridge, ActiveControls::default())
}

/// Builds the shared Bevy `App` with an explicit user-loaded [`ActiveControls`] profile.
pub fn build_app_with_controls(
    config: PlatformConfig,
    bridge: BridgeHandle,
    active_controls: ActiveControls,
) -> App {
    let is_native = config.canvas_selector.is_none();
    let backend_label = config.render_backend.short_label();
    let base_title = config.title.clone();
    let present_mode = if config.enable_vsync {
        PresentMode::AutoVsync
    } else {
        PresentMode::AutoNoVsync
    };
    let scene_options = SceneOptions {
        enable_shadows: config.enable_shadows,
        enable_msaa: config.enable_msaa,
    };

    bridge.set_active_controls_json(active_controls.profile.to_pretty_json());

    let mut app = App::new();
    app.insert_resource(ClearColor(Color::srgb(0.043, 0.063, 0.098)))
        .insert_resource(GlobalAmbientLight {
            color: Color::srgb(0.75, 0.85, 1.0),
            brightness: 260.0,
            affects_lightmapped_meshes: true,
        })
        .insert_resource(bridge)
        .insert_resource(active_controls)
        .insert_resource(scene_options)
        .insert_resource(WindowTitleMeta {
            base_title,
            backend_label,
            update_window_title: is_native && config.bench_frames.is_none(),
            timer: 0.0,
        });

    let window_plugin = WindowPlugin {
        primary_window: Some(Window {
            title: config.title.clone(),
            canvas: config.canvas_selector.clone(),
            present_mode,
            fit_canvas_to_parent: true,
            prevent_default_event_handling: false,
            ..default()
        }),
        ..default()
    };

    #[cfg(not(target_arch = "wasm32"))]
    let asset_plugin = crate::chassis_asset::asset_plugin();

    #[cfg(not(target_arch = "wasm32"))]
    if config.render_backend == RenderBackend::Gl {
        use bevy::log::LogPlugin;
        use bevy::winit::WinitPlugin;

        let filter = if config.bench_frames.is_some() {
            "wgpu_hal::gles=off,wgpu=error,naga=error,bevy_pbr::ssao=error,sctk_adwaita=error,bevy_render=warn,bevy_winit=warn".to_string()
        } else {
            "wgpu_hal::gles=off,wgpu=error,naga=warn".to_string()
        };

        app.add_plugins(
            DefaultPlugins
                .set(asset_plugin)
                .set(window_plugin)
                .set(LogPlugin {
                    filter,
                    ..default()
                })
                .disable::<RenderPlugin>()
                .add_after::<WinitPlugin>(GlManualRenderPlugin),
        );
    } else {
        use bevy::log::LogPlugin;

        let wgpu_settings = match config.render_backend {
            RenderBackend::Auto => WgpuSettings::default(),
            RenderBackend::Vulkan => WgpuSettings {
                backends: Some(Backends::VULKAN),
                ..default()
            },
            RenderBackend::Gl => unreachable!(),
        };

        let plugins = DefaultPlugins
            .set(asset_plugin)
            .set(window_plugin)
            .set(RenderPlugin {
                render_creation: RenderCreation::Automatic(Box::new(wgpu_settings)),
                ..default()
            });

        if config.bench_frames.is_some() {
            app.add_plugins(plugins.set(LogPlugin {
                filter: "wgpu=error,naga=error,sctk_adwaita=error,bevy_render=warn,bevy_winit=warn"
                    .to_string(),
                ..default()
            }));
        } else {
            app.add_plugins(plugins);
        }
    }

    #[cfg(target_arch = "wasm32")]
    {
        let wgpu_settings = WgpuSettings::default();
        app.add_plugins(
            DefaultPlugins
                .set(window_plugin)
                .set(RenderPlugin {
                    render_creation: RenderCreation::Automatic(Box::new(wgpu_settings)),
                    ..default()
                }),
        );
    }

    match config.scene_mode {
        AppSceneMode::Arena => {
            app.add_plugins(ArenaScenePlugin { config });
        }
        AppSceneMode::BenchCubes => {
            app.add_plugins(BenchCubesPlugin { config });
        }
    }

    app
}
