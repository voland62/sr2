use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use bevy::app::AppExit;
use bevy::input::mouse::{MouseMotion, MouseScrollUnit, MouseWheel};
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
    BenchReport, DeterminismBenchReport, HudSnapshot, PlatformConfig, SmokeStatus, UiCommand,
};
pub use sr2_simulation::{DEFAULT_CUBE_COUNT, DEFAULT_SEED, DEFAULT_TICK_RATE_HZ};
use sr2_simulation::{BodyTransform, CUBE_HALF_EXTENT, SimWorld};

const TELEMETRY_INTERVAL_SECS: f32 = 0.1; // 10 Hz HUD snapshot rate
const MAX_FRAME_DT_SECS: f32 = 0.1; // Spiral-of-death cap

#[derive(Default)]
struct BridgeInner {
    pending_commands: VecDeque<UiCommand>,
    latest_snapshot: HudSnapshot,
    snapshot_seq: u64,
}

/// Platform-agnostic, thread-safe command/telemetry bridge between any UI layer and Bevy.
#[derive(Clone, Default, Resource)]
pub struct BridgeHandle {
    inner: Arc<Mutex<BridgeInner>>,
}

impl BridgeHandle {
    pub fn new() -> Self {
        Self::default()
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
struct SceneOptions {
    enable_shadows: bool,
    enable_msaa: bool,
}

#[derive(Resource)]
struct SimRunner {
    sim: SimWorld,
    prev_transforms: Vec<BodyTransform>,
    curr_transforms: Vec<BodyTransform>,
    accumulator: f32,
    enable_physics: bool,
    paused: bool,
    ui_captures_input: bool,
    last_sim_tick_ms: f32,
    frame_sim_samples_ms: Vec<f32>,
    fps_ema: f32,
    telemetry_timer: f32,
}

impl SimRunner {
    fn from_config(config: &PlatformConfig) -> Self {
        let sim = SimWorld::new_with_config(config.tick_rate_hz, DEFAULT_SEED, config.cube_count);
        let mut curr = Vec::with_capacity(sim.body_count());
        sim.snapshot_transforms(&mut curr);
        let prev = curr.clone();

        Self {
            sim,
            prev_transforms: prev,
            curr_transforms: curr,
            accumulator: 0.0,
            enable_physics: config.enable_physics,
            paused: false,
            ui_captures_input: false,
            last_sim_tick_ms: 0.0,
            frame_sim_samples_ms: Vec::with_capacity(8),
            fps_ema: 60.0,
            telemetry_timer: TELEMETRY_INTERVAL_SECS,
        }
    }

    fn respawn(&mut self, seed: u64, count: u32) {
        self.sim.respawn(seed, count);
        self.accumulator = 0.0;
        self.sim.snapshot_transforms(&mut self.curr_transforms);
        self.prev_transforms.clone_from(&self.curr_transforms);
        self.telemetry_timer = TELEMETRY_INTERVAL_SECS;
    }
}

#[derive(Resource)]
struct BenchTracker {
    config: PlatformConfig,
    start_instant: Instant,
    last_frame_instant: Option<Instant>,
    total_frames: u32,
    ttff_ms: Option<f32>,
    frame_times_ms: Vec<f32>,
    sim_tick_times_ms: Vec<f32>,
    sim_ticks_start: u64,
    finished: bool,
}

impl BenchTracker {
    fn new(config: PlatformConfig) -> Self {
        let cap = config.bench_frames.unwrap_or(0) as usize;
        Self {
            config,
            start_instant: Instant::now(),
            last_frame_instant: None,
            total_frames: 0,
            ttff_ms: None,
            frame_times_ms: Vec::with_capacity(cap),
            sim_tick_times_ms: Vec::with_capacity(cap * 2),
            sim_ticks_start: 0,
            finished: false,
        }
    }
}

#[derive(Resource)]
struct CubeAssets {
    mesh: Handle<Mesh>,
    materials: Vec<Handle<StandardMaterial>>,
}

#[derive(Component)]
struct CubeVisual {
    index: usize,
}

#[derive(Component)]
struct CameraRig {
    yaw: f32,
    pitch: f32,
    distance: f32,
    target: Vec3,
}

impl CameraRig {
    fn compute_transform(&self) -> Transform {
        let cos_pitch = self.pitch.cos();
        let offset = Vec3::new(
            self.distance * cos_pitch * self.yaw.sin(),
            self.distance * self.pitch.sin(),
            self.distance * cos_pitch * self.yaw.cos(),
        );
        Transform::from_translation(self.target + offset).looking_at(self.target, Vec3::Y)
    }
}

#[derive(Resource)]
struct WindowTitleMeta {
    base_title: String,
    backend_label: &'static str,
    update_window_title: bool,
    timer: f32,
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
        let render_creation = RenderCreation::manual(
            RenderDevice::from(device),
            RenderQueue::new(queue),
            RenderAdapterInfo::new(adapter_info),
            RenderAdapter::new(adapter),
            RenderInstance::new(instance),
        );

        app.add_plugins(RenderPlugin {
            render_creation,
            ..default()
        });
    }
}

/// Builds the shared Bevy `App` configured for the active target platform (Web WASM / Linux / Android).
pub fn build_app(config: PlatformConfig, bridge: BridgeHandle) -> App {
    let is_native = config.canvas_selector.is_none();
    let backend_label = config.render_backend.short_label();
    let base_title = config.title.clone();
    let present_mode = if config.enable_vsync {
        PresentMode::AutoVsync
    } else {
        PresentMode::AutoNoVsync
    };
    let sim_runner = SimRunner::from_config(&config);
    let scene_options = SceneOptions {
        enable_shadows: config.enable_shadows,
        enable_msaa: config.enable_msaa,
    };
    let bench_tracker = config.bench_frames.map(|_| BenchTracker::new(config.clone()));

    let mut app = App::new();
    app.insert_resource(ClearColor(Color::srgb(0.043, 0.063, 0.098)))
        .insert_resource(GlobalAmbientLight {
            color: Color::srgb(0.75, 0.85, 1.0),
            brightness: 260.0,
            affects_lightmapped_meshes: true,
        })
        .insert_resource(bridge)
        .insert_resource(scene_options)
        .insert_resource(sim_runner)
        .insert_resource(WindowTitleMeta {
            base_title,
            backend_label,
            update_window_title: is_native && config.bench_frames.is_none(),
            timer: 0.0,
        });

    if let Some(tracker) = bench_tracker {
        app.insert_resource(tracker);
    }

    let window_plugin = WindowPlugin {
        primary_window: Some(Window {
            title: config.title,
            canvas: config.canvas_selector,
            present_mode,
            fit_canvas_to_parent: true,
            prevent_default_event_handling: false,
            ..default()
        }),
        ..default()
    };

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

        let plugins = DefaultPlugins.set(window_plugin).set(RenderPlugin {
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

    app.add_systems(Startup, setup_scene).add_systems(
        Update,
        (
            handle_ui_commands,
            handle_direct_hotkeys,
            update_camera_rig,
            step_simulation_and_interpolate,
            publish_hud_telemetry,
            update_native_window_title,
            update_benchmark_tracker,
        )
            .chain(),
    );
    app
}

fn setup_scene(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    scene_options: Res<SceneOptions>,
    sim_runner: Res<SimRunner>,
) {
    // Ground plane (matches Rapier3D 100 x 100 static ground top at y = 0.0)
    commands.spawn((
        Mesh3d(meshes.add(Plane3d::default().mesh().size(100.0, 100.0))),
        MeshMaterial3d(materials.add(StandardMaterial {
            base_color: Color::srgb(0.09, 0.13, 0.19),
            perceptual_roughness: 0.85,
            metallic: 0.1,
            ..default()
        })),
        Transform::from_xyz(0.0, 0.0, 0.0),
    ));

    // Directional key light
    commands.spawn((
        DirectionalLight {
            illuminance: 14_000.0,
            shadow_maps_enabled: scene_options.enable_shadows,
            ..default()
        },
        Transform::from_xyz(18.0, 32.0, 18.0).looking_at(Vec3::ZERO, Vec3::Y),
    ));

    // Orbit RTS-like camera
    let rig = CameraRig {
        yaw: 0.65,
        pitch: 0.58,
        distance: 28.0,
        target: Vec3::new(0.0, 3.0, 0.0),
    };
    let cam_transform = rig.compute_transform();
    let msaa = if scene_options.enable_msaa {
        Msaa::Sample4
    } else {
        Msaa::Off
    };
    commands.spawn((Camera3d::default(), msaa, cam_transform, rig));

    // Shared mesh + small color palette for the physical cubes
    let cube_size = CUBE_HALF_EXTENT * 2.0;
    let cube_mesh = meshes.add(Cuboid::new(cube_size, cube_size, cube_size));
    let palette = [
        Color::srgb(0.24, 0.58, 0.96),
        Color::srgb(0.20, 0.78, 0.82),
        Color::srgb(0.36, 0.82, 0.55),
        Color::srgb(0.95, 0.72, 0.25),
        Color::srgb(0.94, 0.45, 0.34),
        Color::srgb(0.68, 0.48, 0.96),
    ];
    let cube_materials: Vec<Handle<StandardMaterial>> = palette
        .into_iter()
        .map(|color| {
            materials.add(StandardMaterial {
                base_color: color,
                perceptual_roughness: 0.45,
                metallic: 0.15,
                ..default()
            })
        })
        .collect();

    spawn_cube_visuals(
        &mut commands,
        &cube_mesh,
        &cube_materials,
        &sim_runner.curr_transforms,
    );

    commands.insert_resource(CubeAssets {
        mesh: cube_mesh,
        materials: cube_materials,
    });
}

fn spawn_cube_visuals(
    commands: &mut Commands,
    mesh: &Handle<Mesh>,
    materials: &[Handle<StandardMaterial>],
    transforms: &[BodyTransform],
) {
    for (idx, body) in transforms.iter().enumerate() {
        let mat = materials[idx % materials.len()].clone();
        commands.spawn((
            Mesh3d(mesh.clone()),
            MeshMaterial3d(mat),
            Transform {
                translation: Vec3::from_array(body.translation),
                rotation: Quat::from_xyzw(
                    body.rotation[0],
                    body.rotation[1],
                    body.rotation[2],
                    body.rotation[3],
                ),
                scale: Vec3::ONE,
            },
            CubeVisual { index: idx },
        ));
    }
}

fn handle_ui_commands(
    mut commands: Commands,
    bridge: Res<BridgeHandle>,
    mut sim_runner: ResMut<SimRunner>,
    cube_assets: Res<CubeAssets>,
    existing_cubes: Query<Entity, With<CubeVisual>>,
) {
    for cmd in bridge.drain_commands() {
        match cmd {
            UiCommand::SetPaused { paused } => {
                sim_runner.paused = paused;
                sim_runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
            }
            UiCommand::RespawnCubes { seed, count } => {
                let clamped_count = count.clamp(1, 2000);
                for entity in &existing_cubes {
                    commands.entity(entity).despawn();
                }
                sim_runner.respawn(seed, clamped_count);
                spawn_cube_visuals(
                    &mut commands,
                    &cube_assets.mesh,
                    &cube_assets.materials,
                    &sim_runner.curr_transforms,
                );
            }
            UiCommand::SetUiCapturesInput { captured } => {
                sim_runner.ui_captures_input = captured;
                sim_runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
            }
            UiCommand::SetTickRate { tick_rate_hz } => {
                sim_runner.sim.set_tick_rate(tick_rate_hz);
                sim_runner.accumulator = 0.0;
                sim_runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
            }
            UiCommand::JoinRoom { .. }
            | UiCommand::LeaveRoom
            | UiCommand::ToggleCameraMode
            | UiCommand::SetCameraMode { .. } => {}
        }
    }
}

fn handle_direct_hotkeys(
    mut commands: Commands,
    keys: Res<ButtonInput<KeyCode>>,
    mut sim_runner: ResMut<SimRunner>,
    cube_assets: Res<CubeAssets>,
    existing_cubes: Query<Entity, With<CubeVisual>>,
) {
    if sim_runner.ui_captures_input {
        return;
    }

    if keys.just_pressed(KeyCode::Space) {
        sim_runner.paused = !sim_runner.paused;
        sim_runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
    }

    if keys.just_pressed(KeyCode::KeyR) {
        let next_seed = sim_runner.sim.seed.wrapping_add(1);
        let count = sim_runner.sim.body_count() as u32;
        for entity in &existing_cubes {
            commands.entity(entity).despawn();
        }
        sim_runner.respawn(next_seed, count.max(1));
        spawn_cube_visuals(
            &mut commands,
            &cube_assets.mesh,
            &cube_assets.materials,
            &sim_runner.curr_transforms,
        );
    }
}

fn update_camera_rig(
    time: Res<Time>,
    keys: Res<ButtonInput<KeyCode>>,
    mouse_buttons: Res<ButtonInput<MouseButton>>,
    mut mouse_motion: MessageReader<MouseMotion>,
    mut mouse_wheel: MessageReader<MouseWheel>,
    sim_runner: Res<SimRunner>,
    mut query: Query<(&mut CameraRig, &mut Transform)>,
) {
    let mut drag_delta = Vec2::ZERO;
    for ev in mouse_motion.read() {
        drag_delta += ev.delta;
    }
    let mut scroll_y = 0.0_f32;
    for ev in mouse_wheel.read() {
        let step = match ev.unit {
            MouseScrollUnit::Line => ev.y * 1.6,
            MouseScrollUnit::Pixel => ev.y * 0.025,
        };
        scroll_y += step;
    }

    if sim_runner.ui_captures_input {
        return;
    }

    let Ok((mut rig, mut transform)) = query.single_mut() else {
        return;
    };

    let dt = time.delta_secs();
    let mut yaw_input = 0.0_f32;
    let mut pitch_input = 0.0_f32;

    if keys.pressed(KeyCode::KeyA) || keys.pressed(KeyCode::ArrowLeft) {
        yaw_input -= 1.0;
    }
    if keys.pressed(KeyCode::KeyD) || keys.pressed(KeyCode::ArrowRight) {
        yaw_input += 1.0;
    }
    if keys.pressed(KeyCode::KeyW) || keys.pressed(KeyCode::ArrowUp) {
        pitch_input += 1.0;
    }
    if keys.pressed(KeyCode::KeyS) || keys.pressed(KeyCode::ArrowDown) {
        pitch_input -= 1.0;
    }

    rig.yaw += yaw_input * 1.4 * dt;
    rig.pitch = (rig.pitch + pitch_input * 1.1 * dt).clamp(0.15, 1.42);

    if mouse_buttons.pressed(MouseButton::Left) || mouse_buttons.pressed(MouseButton::Right) {
        rig.yaw -= drag_delta.x * 0.006;
        rig.pitch = (rig.pitch + drag_delta.y * 0.006).clamp(0.15, 1.42);
    }

    if scroll_y.abs() > f32::EPSILON {
        rig.distance = (rig.distance - scroll_y).clamp(6.0, 90.0);
    }

    *transform = rig.compute_transform();
}

fn step_simulation_and_interpolate(
    time: Res<Time>,
    mut sim_runner: ResMut<SimRunner>,
    mut cubes: Query<(&CubeVisual, &mut Transform)>,
) {
    let runner = &mut *sim_runner;
    runner.frame_sim_samples_ms.clear();

    let raw_dt = time.delta_secs();
    if raw_dt > 0.0001 {
        let inst_fps = 1.0 / raw_dt;
        runner.fps_ema = runner.fps_ema * 0.9 + inst_fps * 0.1;
    }

    let fixed_dt = runner.sim.dt;
    if runner.enable_physics && !runner.paused {
        runner.accumulator += raw_dt.min(MAX_FRAME_DT_SECS);
        while runner.accumulator >= fixed_dt {
            runner.prev_transforms.clone_from(&runner.curr_transforms);

            let t0 = Instant::now();
            runner.sim.step();
            let tick_ms = t0.elapsed().as_secs_f32() * 1000.0;
            runner.last_sim_tick_ms = tick_ms;
            runner.frame_sim_samples_ms.push(tick_ms);

            runner.sim.snapshot_transforms(&mut runner.curr_transforms);
            runner.accumulator -= fixed_dt;
        }
    }

    let alpha = if !runner.enable_physics || runner.paused {
        1.0
    } else {
        (runner.accumulator / fixed_dt).clamp(0.0, 1.0)
    };

    for (cube, mut transform) in &mut cubes {
        let idx = cube.index;
        if let (Some(prev), Some(curr)) = (
            runner.prev_transforms.get(idx),
            runner.curr_transforms.get(idx),
        ) {
            let p0 = Vec3::from_array(prev.translation);
            let p1 = Vec3::from_array(curr.translation);
            let r0 = Quat::from_xyzw(
                prev.rotation[0],
                prev.rotation[1],
                prev.rotation[2],
                prev.rotation[3],
            );
            let r1 = Quat::from_xyzw(
                curr.rotation[0],
                curr.rotation[1],
                curr.rotation[2],
                curr.rotation[3],
            );

            transform.translation = p0.lerp(p1, alpha);
            transform.rotation = r0.slerp(r1, alpha);
        }
    }
}

fn publish_hud_telemetry(
    time: Res<Time>,
    bridge: Res<BridgeHandle>,
    mut sim_runner: ResMut<SimRunner>,
    camera_query: Query<&CameraRig>,
) {
    sim_runner.telemetry_timer += time.delta_secs();
    if sim_runner.telemetry_timer < TELEMETRY_INTERVAL_SECS {
        return;
    }
    sim_runner.telemetry_timer = 0.0;

    let (camera_distance, camera_yaw_deg) = camera_query
        .single()
        .map(|rig| (rig.distance, rig.yaw.to_degrees().rem_euclid(360.0)))
        .unwrap_or((0.0, 0.0));

    let snapshot = HudSnapshot {
        tick: sim_runner.sim.tick,
        tick_rate_hz: sim_runner.sim.tick_rate_hz,
        fps: sim_runner.fps_ema,
        sim_tick_ms: sim_runner.last_sim_tick_ms,
        body_count: sim_runner.sim.body_count(),
        paused: sim_runner.paused,
        ui_captures_input: sim_runner.ui_captures_input,
        camera_distance,
        camera_yaw_deg,
        seed: sim_runner.sim.seed,
        state_hash: sim_runner.sim.state_hash_hex(),
        ..HudSnapshot::default()
    };

    bridge.publish_snapshot(snapshot);
}

fn update_native_window_title(
    time: Res<Time>,
    sim_runner: Res<SimRunner>,
    mut meta: ResMut<WindowTitleMeta>,
    mut windows: Query<&mut Window>,
) {
    if !meta.update_window_title {
        return;
    }

    meta.timer += time.delta_secs();
    if meta.timer < 0.5 {
        return;
    }
    meta.timer = 0.0;

    if let Ok(mut window) = windows.single_mut() {
        let state = if sim_runner.paused { "PAUSED" } else { "RUN" };
        window.title = format!(
            "{} [{} | {:.1} FPS | {:.2} ms | {} bodies | {}] — Space: Pause | R: Respawn | WASD/Wheel",
            meta.base_title,
            meta.backend_label,
            sim_runner.fps_ema,
            sim_runner.last_sim_tick_ms,
            sim_runner.sim.body_count(),
            state,
        );
    }
}

fn percentile_sorted(sorted: &[f32], p: f32) -> f32 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f32 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn update_benchmark_tracker(
    tracker: Option<ResMut<BenchTracker>>,
    sim_runner: Res<SimRunner>,
    mut app_exit: MessageWriter<AppExit>,
) {
    let Some(mut tracker) = tracker else {
        return;
    };
    let Some(target_frames) = tracker.config.bench_frames else {
        return;
    };
    if tracker.finished {
        return;
    }

    let now = Instant::now();
    tracker.total_frames += 1;

    // Frame 2 marks completion of the first real rendered frame (including shader/pipeline compile).
    if tracker.total_frames == 2 && tracker.ttff_ms.is_none() {
        tracker.ttff_ms = Some(now.duration_since(tracker.start_instant).as_secs_f32() * 1000.0);
    }

    let warmup = tracker.config.bench_warmup_frames;
    if tracker.total_frames == warmup + 1 {
        tracker.sim_ticks_start = sim_runner.sim.tick;
        tracker.last_frame_instant = Some(now);
        return;
    }

    if tracker.total_frames > warmup + 1 {
        if let Some(prev) = tracker.last_frame_instant {
            let dt_ms = now.duration_since(prev).as_secs_f32() * 1000.0;
            tracker.frame_times_ms.push(dt_ms);
        }
        tracker.last_frame_instant = Some(now);
        tracker
            .sim_tick_times_ms
            .extend_from_slice(&sim_runner.frame_sim_samples_ms);
    }

    if tracker.frame_times_ms.len() >= target_frames as usize {
        tracker.finished = true;

        let mut sorted_frames = tracker.frame_times_ms.clone();
        sorted_frames.sort_by(|a, b| a.total_cmp(b));
        let frame_sum: f32 = sorted_frames.iter().sum();
        let frame_avg = frame_sum / sorted_frames.len().max(1) as f32;
        let frame_p50 = percentile_sorted(&sorted_frames, 0.50);
        let frame_p95 = percentile_sorted(&sorted_frames, 0.95);
        let frame_p99 = percentile_sorted(&sorted_frames, 0.99);
        let frame_max = sorted_frames.last().copied().unwrap_or(0.0);

        let avg_fps = if frame_avg > 0.0 {
            1000.0 / frame_avg
        } else {
            0.0
        };
        let one_percent_low_fps = if frame_p99 > 0.0 {
            1000.0 / frame_p99
        } else {
            0.0
        };

        let mut sorted_sim = tracker.sim_tick_times_ms.clone();
        sorted_sim.sort_by(|a, b| a.total_cmp(b));
        let sim_avg = if sorted_sim.is_empty() {
            0.0
        } else {
            sorted_sim.iter().sum::<f32>() / sorted_sim.len() as f32
        };
        let sim_p99 = percentile_sorted(&sorted_sim, 0.99);
        let sim_max = sorted_sim.last().copied().unwrap_or(0.0);

        let report = BenchReport {
            backend: tracker.config.render_backend.short_label().to_string(),
            cube_count: tracker.config.cube_count,
            tick_rate_hz: tracker.config.tick_rate_hz,
            physics: tracker.config.enable_physics,
            shadows: tracker.config.enable_shadows,
            msaa: tracker.config.enable_msaa,
            vsync: tracker.config.enable_vsync,
            ttff_ms: tracker.ttff_ms.unwrap_or(0.0),
            warmup_frames: warmup,
            frames_measured: sorted_frames.len() as u32,
            avg_fps,
            one_percent_low_fps,
            frame_ms_avg: frame_avg,
            frame_ms_p50: frame_p50,
            frame_ms_p95: frame_p95,
            frame_ms_p99: frame_p99,
            frame_ms_max: frame_max,
            sim_ticks_executed: sim_runner.sim.tick.saturating_sub(tracker.sim_ticks_start),
            sim_tick_ms_avg: sim_avg,
            sim_tick_ms_p99: sim_p99,
            sim_tick_ms_max: sim_max,
        };

        println!(
            "BENCH_REPORT_JSON:{}",
            serde_json::to_string(&report).unwrap_or_else(|_| "{}".to_string())
        );
        app_exit.write(AppExit::Success);
    }
}
