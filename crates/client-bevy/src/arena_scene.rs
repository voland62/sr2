use std::collections::BTreeMap;
use std::f32::consts::PI;
use std::time::Duration;

use bevy::input::mouse::{MouseMotion, MouseScrollUnit, MouseWheel};
use bevy::platform::time::Instant;
use bevy::prelude::*;
use serde_json::json;
use sr2_protocol::session::{Command, GameEvent, GameSession, SessionState};
use sr2_protocol::{
    AppSceneMode, ArenaSnapshot, CameraMode, DEFAULT_ROOM_ID, HudSnapshot, MoveInput,
    PLAYER_COLOR_PALETTE, PlatformConfig, PlayerCubeState, PlayerHudInfo, PlayerId, UiCommand,
    player_color_rgb,
};
use sr2_ui_bevy::{HudInputCapture, HudUiCommands, HudUiConfig, HudUiState, Sr2HudPlugin};

use crate::session_adapter::ArenaSessionAdapter;
use crate::{
    BridgeHandle, MAX_FRAME_DT_SECS, SceneOptions, TELEMETRY_INTERVAL_SECS, WindowTitleMeta,
};

const ARENA_HALF_EXTENT: f32 = 24.0;
const PLAYER_CUBE_HALF_EXTENT: f32 = 0.6;
const VISUAL_CORRECTION_DECAY_RATE: f32 = 18.0;
const VISUAL_CORRECTION_MIN_DELTA_M: f32 = 0.05;
const VISUAL_CORRECTION_MAX_DELTA_M: f32 = 3.0;

fn wrap_angle(mut rad: f32) -> f32 {
    while rad > PI {
        rad -= 2.0 * PI;
    }
    while rad < -PI {
        rad += 2.0 * PI;
    }
    rad
}

pub struct ArenaScenePlugin {
    pub config: PlatformConfig,
}

impl Plugin for ArenaScenePlugin {
    fn build(&self, app: &mut App) {
        let initial_room = self
            .config
            .initial_room_id
            .clone()
            .unwrap_or_else(|| DEFAULT_ROOM_ID.to_string());

        let mut runner = ArenaRunner::new(&self.config).unwrap_or_else(|err| {
            panic!("Invalid SR2 Arena network configuration: {err}");
        });
        if let Some(auto_room) = self.config.initial_room_id.clone() {
            runner.join_room(auto_room, self.config.signaling_url.clone());
        }

        app.insert_resource(HudUiConfig {
            initial_room_id: initial_room,
            signaling_url: self.config.signaling_url.clone(),
            enabled: true,
        })
        .add_plugins(Sr2HudPlugin)
        // Store the session runner as a NonSend resource so nested headless Bevy `App`
        // (Avian 3D + Lightyear) and `!Send` WebRTC JS handles on wasm32 stay strictly
        // on the main thread with zero `unsafe` Send/Sync shims.
        .insert_non_send(runner)
        .add_systems(Startup, setup_arena_scene)
        .add_systems(Last, leave_room_on_exit.in_set(bevy::app::OnAppExitSystems))
        .add_systems(
            Update,
            (
                poll_native_control_file,
                process_ui_commands,
                poll_network_events,
                gather_local_input_and_hotkeys,
                step_arena_and_sync_visuals,
                update_arena_camera,
                publish_arena_telemetry,
                update_arena_window_title,
            )
                .chain(),
        );
    }
}

// WindowPlugin decides whether closing a window actually exits the app.
// Notify peers while the transport is still alive, without starting a Solo world.
fn leave_room_on_exit(mut exit: MessageReader<AppExit>, mut runner: NonSendMut<ArenaRunner>) {
    if exit.read().next().is_some() {
        runner.session.leave();
    }
}

struct PendingVisualLatencyProbe {
    command_kind: &'static str,
    order_id: Option<u64>,
    submitted_at: Instant,
    submit_calc_tick: u64,
    submit_pos: Option<Vec3>,
    submit_camera: CameraMode,
}

struct ArenaRunner {
    session: ArenaSessionAdapter,
    camera_mode: CameraMode,
    last_sim_tick_ms: f32,
    fps_ema: f32,
    telemetry_timer: f32,
    external_ui_capture: bool,
    enable_telemetry_capture: bool,
    started_at: Instant,
    frame_count: u64,
    ttff_ms: Option<f32>,
    next_order_id: u64,
    orders_applied_count: u64,
    last_submitted_input: Option<MoveInput>,
    input_override: Option<MoveInput>,
    last_observed_epoch: u64,
    last_observed_calc_tick: u64,
    prev_players: BTreeMap<PlayerId, PlayerCubeState>,
    curr_players: BTreeMap<PlayerId, PlayerCubeState>,
    last_visual_positions: BTreeMap<PlayerId, Vec3>,
    visual_correction_offsets: BTreeMap<PlayerId, Vec3>,
    pending_visual_probes: Vec<PendingVisualLatencyProbe>,
    #[cfg(not(target_arch = "wasm32"))]
    telemetry_file: Option<std::io::BufWriter<std::fs::File>>,
    #[cfg(not(target_arch = "wasm32"))]
    control_file_path: Option<String>,
    #[cfg(not(target_arch = "wasm32"))]
    control_file_offset: u64,
}

impl ArenaRunner {
    fn new(config: &PlatformConfig) -> Result<Self, String> {
        let session = ArenaSessionAdapter::from_config(config)?;
        let init_players = snapshot_player_map(session.snapshot());
        let enable_telemetry_capture =
            config.enable_telemetry_capture || config.telemetry_jsonl_path.is_some();

        #[cfg(not(target_arch = "wasm32"))]
        let telemetry_file = if let Some(path) = &config.telemetry_jsonl_path {
            if let Some(parent) = std::path::Path::new(path).parent()
                && !parent.as_os_str().is_empty()
            {
                let _ = std::fs::create_dir_all(parent);
            }
            let file = std::fs::File::create(path)
                .map_err(|err| format!("failed to create telemetry JSONL '{path}': {err}"))?;
            Some(std::io::BufWriter::new(file))
        } else {
            None
        };

        Ok(Self {
            session,
            camera_mode: CameraMode::Strategic,
            last_sim_tick_ms: 0.0,
            fps_ema: 60.0,
            telemetry_timer: TELEMETRY_INTERVAL_SECS,
            external_ui_capture: false,
            enable_telemetry_capture,
            started_at: Instant::now(),
            frame_count: 0,
            ttff_ms: None,
            next_order_id: 1,
            orders_applied_count: 0,
            last_submitted_input: None,
            input_override: None,
            last_observed_epoch: 0,
            last_observed_calc_tick: 0,
            prev_players: init_players.clone(),
            curr_players: init_players,
            last_visual_positions: BTreeMap::new(),
            visual_correction_offsets: BTreeMap::new(),
            pending_visual_probes: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            telemetry_file,
            #[cfg(not(target_arch = "wasm32"))]
            control_file_path: config.control_jsonl_path.clone(),
            #[cfg(not(target_arch = "wasm32"))]
            control_file_offset: 0,
        })
    }

    fn reset_visual_and_command_state(&mut self) {
        self.last_submitted_input = None;
        self.last_observed_epoch = 0;
        self.last_observed_calc_tick = 0;
        let fresh = snapshot_player_map(self.session.snapshot());
        self.prev_players = fresh.clone();
        self.curr_players = fresh;
        self.last_visual_positions.clear();
        self.visual_correction_offsets.clear();
        self.pending_visual_probes.clear();
    }

    fn join_room(&mut self, room_id: String, signaling_url: String) {
        self.session.join_room(room_id, signaling_url);
        self.next_order_id = 1;
        self.orders_applied_count = 0;
        self.reset_visual_and_command_state();
        self.telemetry_timer = TELEMETRY_INTERVAL_SECS;
    }

    fn leave_to_solo(&mut self) {
        self.session.leave_to_solo();
        self.next_order_id = 1;
        self.orders_applied_count = 0;
        self.reset_visual_and_command_state();
        self.telemetry_timer = TELEMETRY_INTERVAL_SECS;
    }

    fn issue_move_order(&mut self, raw_target: [f32; 2]) {
        if self.session.state() != SessionState::Ready {
            return;
        }
        let max_coord = ARENA_HALF_EXTENT - PLAYER_CUBE_HALF_EXTENT;
        let target = [
            raw_target[0].clamp(-max_coord, max_coord),
            raw_target[1].clamp(-max_coord, max_coord),
        ];
        if !target[0].is_finite() || !target[1].is_finite() {
            return;
        }
        let order_id = self.next_order_id;
        self.next_order_id = self.next_order_id.saturating_add(1);
        let submit_calc_tick = self.session.progress().map_or(0, |p| p.calculated);
        let submit_pos = self
            .session
            .local_player_id()
            .and_then(|id| self.last_visual_positions.get(&id).copied());

        // Clear any stuck manual input before issuing RTS MoveOrder so held WASD doesn't cancel it.
        let zero = MoveInput {
            world_relative: self.camera_mode == CameraMode::Strategic,
            ..MoveInput::default()
        };
        if self.last_submitted_input != Some(zero) {
            let _ = self.session.submit(Command::Input(zero));
            self.last_submitted_input = Some(zero);
        }

        if self
            .session
            .submit(Command::MoveOrder {
                id: order_id,
                target,
            })
            .is_ok()
            && self.enable_telemetry_capture
        {
            self.pending_visual_probes.push(PendingVisualLatencyProbe {
                command_kind: "rts_order",
                order_id: Some(order_id),
                submitted_at: Instant::now(),
                submit_calc_tick,
                submit_pos,
                submit_camera: self.camera_mode,
            });
        }
        self.telemetry_timer = TELEMETRY_INTERVAL_SECS;
    }

    fn emit_telemetry(&mut self, bridge: &BridgeHandle, record: serde_json::Value) {
        if !self.enable_telemetry_capture {
            return;
        }
        #[cfg(target_arch = "wasm32")]
        bridge.push_telemetry(record);
        #[cfg(not(target_arch = "wasm32"))]
        let _ = bridge;
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(writer) = self.telemetry_file.as_mut() {
            use std::io::Write;
            let _ = serde_json::to_writer(&mut *writer, &record);
            let _ = writeln!(writer);
            let _ = writer.flush();
        }
    }
}

fn snapshot_player_map(snapshot: Option<&ArenaSnapshot>) -> BTreeMap<PlayerId, PlayerCubeState> {
    snapshot
        .map(|s| s.players.iter().map(|p| (p.id, p.clone())).collect())
        .unwrap_or_default()
}

#[derive(Resource)]
struct ArenaAssets {
    cube_mesh: Handle<Mesh>,
    visor_mesh: Handle<Mesh>,
    ring_mesh: Handle<Mesh>,
    palette_materials: Vec<Handle<StandardMaterial>>,
    visor_material: Handle<StandardMaterial>,
    local_ring_material: Handle<StandardMaterial>,
}

#[derive(Component)]
struct PlayerCubeVisual {
    player_id: PlayerId,
    color_index: u8,
    is_local: bool,
}

#[derive(Component)]
struct RtsTargetMarkerVisual;

#[derive(Component)]
struct ArenaCameraRig {
    yaw: f32,
    pitch: f32,
    distance: f32,
    target: Vec3,
}

impl ArenaCameraRig {
    fn compute_strategic_transform(&self) -> Transform {
        let cos_pitch = self.pitch.cos();
        let offset = Vec3::new(
            self.distance * cos_pitch * self.yaw.sin(),
            self.distance * self.pitch.sin(),
            self.distance * cos_pitch * self.yaw.cos(),
        );
        Transform::from_translation(self.target + offset).looking_at(self.target, Vec3::Y)
    }
}

fn setup_arena_scene(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    scene_options: Res<SceneOptions>,
) {
    let arena_size = ARENA_HALF_EXTENT * 2.0;

    // Main square arena floor
    commands.spawn((
        Mesh3d(meshes.add(Plane3d::default().mesh().size(arena_size, arena_size))),
        MeshMaterial3d(materials.add(StandardMaterial {
            base_color: Color::srgb(0.08, 0.11, 0.17),
            perceptual_roughness: 0.88,
            metallic: 0.08,
            ..default()
        })),
        Transform::from_xyz(0.0, 0.0, 0.0),
    ));

    // Subtle grid lines across the square arena so movement speed is immediately readable
    let grid_mat = materials.add(StandardMaterial {
        base_color: Color::srgba(0.24, 0.36, 0.54, 0.45),
        perceptual_roughness: 0.9,
        unlit: true,
        ..default()
    });
    let line_x_mesh = meshes.add(Cuboid::new(arena_size, 0.02, 0.06));
    let line_z_mesh = meshes.add(Cuboid::new(0.06, 0.02, arena_size));
    let step = 6.0;
    let mut coord = -ARENA_HALF_EXTENT + step;
    while coord < ARENA_HALF_EXTENT - 0.1 {
        commands.spawn((
            Mesh3d(line_x_mesh.clone()),
            MeshMaterial3d(grid_mat.clone()),
            Transform::from_xyz(0.0, 0.01, coord),
        ));
        commands.spawn((
            Mesh3d(line_z_mesh.clone()),
            MeshMaterial3d(grid_mat.clone()),
            Transform::from_xyz(coord, 0.01, 0.0),
        ));
        coord += step;
    }

    // Perimeter boundary rails framing the square test field
    let border_mat = materials.add(StandardMaterial {
        base_color: Color::srgb(0.20, 0.66, 0.94),
        emissive: LinearRgba::rgb(0.12, 0.42, 0.65),
        perceptual_roughness: 0.35,
        metallic: 0.3,
        ..default()
    });
    let wall_thickness = 0.45;
    let wall_height = 0.65;
    let north_south_mesh = meshes.add(Cuboid::new(
        arena_size + wall_thickness * 2.0,
        wall_height,
        wall_thickness,
    ));
    let east_west_mesh = meshes.add(Cuboid::new(wall_thickness, wall_height, arena_size));
    let border_offset = ARENA_HALF_EXTENT + wall_thickness * 0.5;

    for z in [-border_offset, border_offset] {
        commands.spawn((
            Mesh3d(north_south_mesh.clone()),
            MeshMaterial3d(border_mat.clone()),
            Transform::from_xyz(0.0, wall_height * 0.5, z),
        ));
    }
    for x in [-border_offset, border_offset] {
        commands.spawn((
            Mesh3d(east_west_mesh.clone()),
            MeshMaterial3d(border_mat.clone()),
            Transform::from_xyz(x, wall_height * 0.5, 0.0),
        ));
    }

    // Key directional light
    commands.spawn((
        DirectionalLight {
            illuminance: 14_500.0,
            shadow_maps_enabled: scene_options.enable_shadows,
            ..default()
        },
        Transform::from_xyz(20.0, 38.0, 22.0).looking_at(Vec3::ZERO, Vec3::Y),
    ));

    // Strategic RTS camera (looks at arena center; Space toggles to First-Person)
    let rig = ArenaCameraRig {
        yaw: 0.0,
        pitch: 0.92,
        distance: 42.0,
        target: Vec3::ZERO,
    };
    let cam_transform = rig.compute_strategic_transform();
    let msaa = if scene_options.enable_msaa {
        Msaa::Sample4
    } else {
        Msaa::Off
    };
    commands.spawn((Camera3d::default(), msaa, cam_transform, rig));

    // Purely local visual destination pad for the local player's active RTS MoveTo target.
    let target_marker_mesh = meshes.add(Cuboid::new(1.3, 0.05, 1.3));
    let target_marker_mat = materials.add(StandardMaterial {
        base_color: Color::srgb(0.24, 0.95, 0.62),
        emissive: LinearRgba::rgb(0.10, 0.55, 0.34),
        unlit: true,
        ..default()
    });
    commands.spawn((
        Mesh3d(target_marker_mesh),
        MeshMaterial3d(target_marker_mat),
        Transform::from_xyz(0.0, 0.04, 0.0),
        Visibility::Hidden,
        RtsTargetMarkerVisual,
    ));

    // Shared player cube meshes & color palette materials
    let cube_side = PLAYER_CUBE_HALF_EXTENT * 2.0;
    let cube_mesh = meshes.add(Cuboid::new(cube_side, cube_side, cube_side));
    let visor_mesh = meshes.add(Cuboid::new(cube_side * 0.62, cube_side * 0.22, 0.16));
    let ring_mesh = meshes.add(Cuboid::new(cube_side * 1.38, 0.05, cube_side * 1.38));

    let palette_materials = (0..PLAYER_COLOR_PALETTE.len())
        .map(|idx| {
            let rgb = player_color_rgb(idx as u8);
            materials.add(StandardMaterial {
                base_color: Color::srgb(rgb[0], rgb[1], rgb[2]),
                perceptual_roughness: 0.42,
                metallic: 0.18,
                ..default()
            })
        })
        .collect();

    let visor_material = materials.add(StandardMaterial {
        base_color: Color::srgb(0.95, 0.98, 1.0),
        emissive: LinearRgba::rgb(0.45, 0.65, 0.85),
        perceptual_roughness: 0.2,
        ..default()
    });

    let local_ring_material = materials.add(StandardMaterial {
        base_color: Color::srgb(0.96, 0.88, 0.32),
        emissive: LinearRgba::rgb(0.35, 0.30, 0.08),
        perceptual_roughness: 0.3,
        unlit: true,
        ..default()
    });

    commands.insert_resource(ArenaAssets {
        cube_mesh,
        visor_mesh,
        ring_mesh,
        palette_materials,
        visor_material,
        local_ring_material,
    });
}

/// Optional native non-blocking JSONL command reader (`--control-jsonl`) for scripted real-client verification.
#[allow(unused_mut)]
fn poll_native_control_file(bridge: Res<BridgeHandle>, mut runner: NonSendMut<ArenaRunner>) {
    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::io::{Read, Seek, SeekFrom};
        let Some(path) = runner.control_file_path.clone() else {
            return;
        };
        let Ok(mut file) = std::fs::File::open(&path) else {
            return;
        };
        let Ok(meta) = file.metadata() else {
            return;
        };
        if meta.len() <= runner.control_file_offset {
            return;
        }
        if file.seek(SeekFrom::Start(runner.control_file_offset)).is_err() {
            return;
        }
        let mut buf = String::new();
        if file.read_to_string(&mut buf).is_err() {
            return;
        }
        if let Some(last_nl) = buf.rfind('\n') {
            let complete = &buf[..=last_nl];
            runner.control_file_offset += complete.len() as u64;
            for line in complete.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(cmd) = serde_json::from_str::<UiCommand>(trimmed) {
                    bridge.push_command(cmd);
                }
            }
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (bridge, runner);
    }
}

fn process_ui_commands(
    bridge: Res<BridgeHandle>,
    mut hud_cmds: ResMut<HudUiCommands>,
    mut runner: NonSendMut<ArenaRunner>,
) {
    let mut all_cmds = bridge.drain_commands();
    all_cmds.append(&mut hud_cmds.pending);

    for cmd in all_cmds {
        match cmd {
            UiCommand::JoinRoom {
                room_id,
                signaling_url,
            } => {
                runner.join_room(room_id, signaling_url);
            }
            UiCommand::LeaveRoom => {
                runner.leave_to_solo();
            }
            UiCommand::ToggleCameraMode => {
                let prev_cam = runner.camera_mode;
                runner.camera_mode = runner.camera_mode.toggled();
                if runner.enable_telemetry_capture {
                    let submit_calc_tick = runner.session.progress().map_or(0, |p| p.calculated);
                    runner.pending_visual_probes.push(PendingVisualLatencyProbe {
                        command_kind: "camera_toggle",
                        order_id: None,
                        submitted_at: Instant::now(),
                        submit_calc_tick,
                        submit_pos: None,
                        submit_camera: prev_cam,
                    });
                }
                runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
            }
            UiCommand::SetCameraMode { mode } => {
                let prev_cam = runner.camera_mode;
                runner.camera_mode = mode;
                if runner.enable_telemetry_capture && prev_cam != mode {
                    let submit_calc_tick = runner.session.progress().map_or(0, |p| p.calculated);
                    runner.pending_visual_probes.push(PendingVisualLatencyProbe {
                        command_kind: "camera_toggle",
                        order_id: None,
                        submitted_at: Instant::now(),
                        submit_calc_tick,
                        submit_pos: None,
                        submit_camera: prev_cam,
                    });
                }
                runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
            }
            UiCommand::SetTickRate { tick_rate_hz } => {
                runner.session.set_tick_rate_hz(tick_rate_hz);
                runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
            }
            UiCommand::SetUiCapturesInput { captured } => {
                runner.external_ui_capture = captured;
            }
            UiCommand::IssueMoveOrder { target } => {
                runner.input_override = None;
                runner.issue_move_order(target);
            }
            UiCommand::SetInputOverride { input } => {
                runner.input_override = input;
            }
            UiCommand::SetPaused { .. } | UiCommand::RespawnCubes { .. } => {}
        }
    }
}

fn poll_network_events(bridge: Res<BridgeHandle>, mut runner: NonSendMut<ArenaRunner>) {
    let prev_state = runner.session.state();
    let prev_peers = runner.session.peer_count();
    let _ = runner.session.poll();
    if runner.session.state() != prev_state || runner.session.peer_count() != prev_peers {
        runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
    }

    // Drain any epoch transitions & rollback corrections from the session cleanly.
    let capture = runner.enable_telemetry_capture;
    let transitions = runner.session.drain_epoch_transitions_json(capture);
    for rec in transitions {
        runner.emit_telemetry(&bridge, json!({ "kind": "epoch_transition", "record": rec }));
    }
}

fn gather_local_input_and_hotkeys(
    keys: Res<ButtonInput<KeyCode>>,
    mouse_buttons: Res<ButtonInput<MouseButton>>,
    windows: Query<&Window>,
    camera_q: Query<(&Camera, &GlobalTransform), With<ArenaCameraRig>>,
    hud_capture: Res<HudInputCapture>,
    mut runner: NonSendMut<ArenaRunner>,
) {
    let keyboard_blocked = hud_capture.keyboard_captured || runner.external_ui_capture;
    let pointer_blocked = hud_capture.pointer_captured || runner.external_ui_capture;

    // Local-only camera toggle via Space (never transmitted over network, never mutates sim).
    if !keyboard_blocked && keys.just_pressed(KeyCode::Space) {
        let prev_cam = runner.camera_mode;
        runner.camera_mode = runner.camera_mode.toggled();
        if runner.enable_telemetry_capture {
            let submit_calc_tick = runner.session.progress().map_or(0, |p| p.calculated);
            runner.pending_visual_probes.push(PendingVisualLatencyProbe {
                command_kind: "camera_toggle",
                order_id: None,
                submitted_at: Instant::now(),
                submit_calc_tick,
                submit_pos: None,
                submit_camera: prev_cam,
            });
        }
        runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
    }

    // Strategic RTS MoveTo gesture: Left-Click on arena floor (no conflict with Right/Middle camera drag,
    // strictly blocked while hovering HUD or typing in Room input!).
    if !pointer_blocked
        && runner.camera_mode == CameraMode::Strategic
        && mouse_buttons.just_pressed(MouseButton::Left)
        && let Ok(window) = windows.single()
        && let Some(cursor_pos) = window.cursor_position()
        && let Ok((camera, cam_gt)) = camera_q.single()
        && let Ok(ray) = camera.viewport_to_world(cam_gt, cursor_pos)
        && ray.direction.y.abs() > 1e-4
    {
        let t = -ray.origin.y / ray.direction.y;
        if t > 0.0 {
            let hit = ray.origin + *ray.direction * t;
            if hit.x.abs() <= ARENA_HALF_EXTENT + 1.0 && hit.z.abs() <= ARENA_HALF_EXTENT + 1.0 {
                runner.input_override = None;
                runner.issue_move_order([hit.x, hit.z]);
            }
        }
    }

    if runner.session.state() != SessionState::Ready {
        return;
    }

    let input = if let Some(forced) = runner.input_override {
        forced
    } else if keyboard_blocked {
        MoveInput {
            world_relative: runner.camera_mode == CameraMode::Strategic,
            ..MoveInput::default()
        }
    } else {
        let mut forward: i8 = 0;
        let mut strafe: i8 = 0;
        let mut turn: i8 = 0;

        if keys.pressed(KeyCode::KeyW) || keys.pressed(KeyCode::ArrowUp) {
            forward += 1;
        }
        if keys.pressed(KeyCode::KeyS) || keys.pressed(KeyCode::ArrowDown) {
            forward -= 1;
        }

        match runner.camera_mode {
            CameraMode::Strategic => {
                if keys.pressed(KeyCode::KeyD) || keys.pressed(KeyCode::ArrowRight) {
                    strafe += 1;
                }
                if keys.pressed(KeyCode::KeyA) || keys.pressed(KeyCode::ArrowLeft) {
                    strafe -= 1;
                }
                MoveInput {
                    forward,
                    strafe,
                    turn: 0,
                    world_relative: true,
                }
            }
            CameraMode::FirstPerson => {
                if keys.pressed(KeyCode::KeyA) || keys.pressed(KeyCode::ArrowLeft) {
                    turn += 1;
                }
                if keys.pressed(KeyCode::KeyD) || keys.pressed(KeyCode::ArrowRight) {
                    turn -= 1;
                }
                if keys.pressed(KeyCode::KeyE) {
                    strafe += 1;
                }
                if keys.pressed(KeyCode::KeyQ) {
                    strafe -= 1;
                }
                MoveInput {
                    forward,
                    strafe,
                    turn,
                    world_relative: false,
                }
            }
        }
    };

    if runner.last_submitted_input != Some(input) {
        let submit_calc_tick = runner.session.progress().map_or(0, |p| p.calculated);
        let submit_pos = runner
            .session
            .local_player_id()
            .and_then(|id| runner.last_visual_positions.get(&id).copied());
        if runner.session.submit(Command::Input(input)).is_ok() {
            runner.last_submitted_input = Some(input);
            if runner.enable_telemetry_capture && !input.is_zero() {
                let submit_camera = runner.camera_mode;
                runner.pending_visual_probes.push(PendingVisualLatencyProbe {
                    command_kind: "direct",
                    order_id: None,
                    submitted_at: Instant::now(),
                    submit_calc_tick,
                    submit_pos,
                    submit_camera,
                });
            }
        }
    }
}

fn step_arena_and_sync_visuals(
    mut commands: Commands,
    time: Res<Time>,
    assets: Res<ArenaAssets>,
    bridge: Res<BridgeHandle>,
    mut runner: NonSendMut<ArenaRunner>,
    mut visuals_q: Query<(Entity, &PlayerCubeVisual, &mut Transform, &mut Visibility)>,
    mut target_marker_q: Query<
        (&mut Transform, &mut Visibility),
        (With<RtsTargetMarkerVisual>, Without<PlayerCubeVisual>),
    >,
) {
    let raw_dt = time.delta_secs();
    if raw_dt > 0.0001 {
        let inst_fps = 1.0 / raw_dt;
        runner.fps_ema = runner.fps_ema * 0.9 + inst_fps * 0.1;
    }

    runner.frame_count = runner.frame_count.saturating_add(1);
    if runner.ttff_ms.is_none() {
        runner.ttff_ms = Some(runner.started_at.elapsed().as_secs_f32() * 1000.0);
    }

    let clamped_dt = raw_dt.clamp(0.0, MAX_FRAME_DT_SECS);
    if runner.session.state() == SessionState::Ready {
        let prev_epoch = runner.last_observed_epoch;
        let prev_calc = runner.last_observed_calc_tick;

        let _ = runner.session.advance(Duration::from_secs_f32(clamped_dt));
        runner.last_sim_tick_ms = runner.session.last_step_ms();

        // Drain finalized GameEvent::OrderApplied events cleanly (exact-once per order).
        let events = runner.session.drain_events();
        for ev in events {
            match ev {
                GameEvent::OrderApplied {
                    epoch,
                    tick,
                    player,
                    id,
                } => {
                    runner.orders_applied_count = runner.orders_applied_count.saturating_add(1);
                    runner.emit_telemetry(
                        &bridge,
                        json!({
                            "kind": "order_applied",
                            "epoch": epoch,
                            "tick": tick,
                            "player_id": player.to_string(),
                            "id": id,
                        }),
                    );
                }
            }
        }

        // Drain finalized tick records & rollback corrections (bounded ring always drained!).
        let capture = runner.enable_telemetry_capture;
        let tick_records = runner.session.drain_tick_records_json(capture);
        for rec in tick_records {
            runner.emit_telemetry(&bridge, json!({ "kind": "tick", "record": rec }));
        }
        let (had_rollback, corrections) = runner.session.drain_rollback_corrections_json(capture);
        for corr in corrections {
            runner.emit_telemetry(
                &bridge,
                json!({ "kind": "rollback_correction", "record": corr }),
            );
        }

        if let Some(prog) = runner.session.progress() {
            let new_players = snapshot_player_map(runner.session.snapshot());
            if prev_epoch != 0 && prog.epoch != prev_epoch {
                // Clean visual reset on epoch transition (join/leave/migration).
                runner.prev_players = new_players.clone();
                runner.curr_players = new_players;
                runner.visual_correction_offsets.clear();
                runner.last_submitted_input = None;
            } else if prog.calculated != prev_calc || had_rollback {
                // Capture purely visual smoothing offsets if rollback corrected a cube's position
                // discontinuously — NEVER feeds back into simulation state!
                if had_rollback {
                    let alpha_before = runner.session.render_alpha();
                    for (pid, next_state) in &new_players {
                        if let Some(old_curr) = runner.curr_players.get(pid) {
                            let (vis_before, _) =
                                interpolated_player_pose(&runner.prev_players, old_curr, alpha_before);
                            let existing_offset = runner
                                .visual_correction_offsets
                                .get(pid)
                                .copied()
                                .unwrap_or(Vec3::ZERO);
                            let old_rendered = vis_before + existing_offset;
                            let new_target = Vec3::from_array(next_state.position);
                            let delta = old_rendered - new_target;
                            let dist = delta.length();
                            if (VISUAL_CORRECTION_MIN_DELTA_M..=VISUAL_CORRECTION_MAX_DELTA_M)
                                .contains(&dist)
                            {
                                runner.visual_correction_offsets.insert(*pid, delta);
                            }
                        }
                    }
                }
                runner.prev_players = std::mem::replace(&mut runner.curr_players, new_players);
            } else if runner.curr_players.is_empty() && !new_players.is_empty() {
                runner.prev_players = new_players.clone();
                runner.curr_players = new_players;
            }
            runner.last_observed_epoch = prog.epoch;
            runner.last_observed_calc_tick = prog.calculated;
        }
    } else if !runner.curr_players.is_empty() {
        runner.prev_players.clear();
        runner.curr_players.clear();
        runner.visual_correction_offsets.clear();
    }

    // Exponentially decay purely visual rollback smoothing offsets.
    let decay = (-VISUAL_CORRECTION_DECAY_RATE * clamped_dt).exp();
    runner.visual_correction_offsets.retain(|_, offset| {
        *offset *= decay;
        offset.length_squared() > 1e-6
    });

    let alpha = runner.session.render_alpha();
    let local_id = runner.session.local_player_id();
    let first_person = runner.camera_mode == CameraMode::FirstPerson;
    let mut rendered_visuals: Vec<serde_json::Value> = Vec::new();

    // Update or despawn existing cube visuals.
    let mut existing: BTreeMap<PlayerId, Entity> = BTreeMap::new();
    for (entity, vis, mut transform, mut visibility) in &mut visuals_q {
        let Some(curr) = runner.curr_players.get(&vis.player_id) else {
            commands.entity(entity).despawn();
            continue;
        };

        let is_local = Some(vis.player_id) == local_id;
        if vis.color_index != curr.color_index || vis.is_local != is_local {
            commands.entity(entity).despawn();
            continue;
        }

        existing.insert(vis.player_id, entity);
        let (base_pos, yaw) = interpolated_player_pose(&runner.prev_players, curr, alpha);
        let smooth_offset = runner
            .visual_correction_offsets
            .get(&vis.player_id)
            .copied()
            .unwrap_or(Vec3::ZERO);
        let final_pos = base_pos + smooth_offset;
        transform.translation = final_pos;
        transform.rotation = Quat::from_rotation_y(yaw);

        let visible = !(first_person && is_local);
        *visibility = if visible {
            Visibility::Inherited
        } else {
            Visibility::Hidden
        };
        runner.last_visual_positions.insert(vis.player_id, final_pos);

        if runner.enable_telemetry_capture {
            rendered_visuals.push(json!({
                "id": vis.player_id.to_string(),
                "pos": [final_pos.x, final_pos.y, final_pos.z],
                "yaw": yaw,
                "visible": visible,
            }));
        }
    }

    // Spawn visuals for newly joined players.
    let curr_snapshot_players: Vec<(PlayerId, PlayerCubeState)> = runner
        .curr_players
        .iter()
        .map(|(&id, st)| (id, st.clone()))
        .collect();
    for (player_id, curr) in curr_snapshot_players {
        if existing.contains_key(&player_id) {
            continue;
        }

        let is_local = Some(player_id) == local_id;
        let mat_idx = (curr.color_index as usize) % assets.palette_materials.len();
        let (base_pos, yaw) = interpolated_player_pose(&runner.prev_players, &curr, alpha);
        let visible = !(first_person && is_local);
        let initial_vis = if visible {
            Visibility::Inherited
        } else {
            Visibility::Hidden
        };
        runner.last_visual_positions.insert(player_id, base_pos);

        commands
            .spawn((
                Mesh3d(assets.cube_mesh.clone()),
                MeshMaterial3d(assets.palette_materials[mat_idx].clone()),
                Transform {
                    translation: base_pos,
                    rotation: Quat::from_rotation_y(yaw),
                    scale: Vec3::ONE,
                },
                initial_vis,
                PlayerCubeVisual {
                    player_id,
                    color_index: curr.color_index,
                    is_local,
                },
            ))
            .with_children(|cube| {
                cube.spawn((
                    Mesh3d(assets.visor_mesh.clone()),
                    MeshMaterial3d(assets.visor_material.clone()),
                    Transform::from_xyz(0.0, 0.22, -(PLAYER_CUBE_HALF_EXTENT + 0.04)),
                ));

                if is_local {
                    cube.spawn((
                        Mesh3d(assets.ring_mesh.clone()),
                        MeshMaterial3d(assets.local_ring_material.clone()),
                        Transform::from_xyz(0.0, -(PLAYER_CUBE_HALF_EXTENT - 0.03), 0.0),
                    ));
                }
            });

        if runner.enable_telemetry_capture {
            rendered_visuals.push(json!({
                "id": player_id.to_string(),
                "pos": [base_pos.x, base_pos.y, base_pos.z],
                "yaw": yaw,
                "visible": visible,
            }));
        }
    }

    // Update purely local RTS destination floor marker from the local cube's active move_target.
    if let Ok((mut marker_tf, mut marker_vis)) = target_marker_q.single_mut() {
        let active_target = local_id
            .and_then(|id| runner.curr_players.get(&id))
            .and_then(|p| p.move_target);
        if let Some([tx, tz]) = active_target {
            marker_tf.translation = Vec3::new(tx, 0.04, tz);
            *marker_vis = Visibility::Inherited;
        } else {
            *marker_vis = Visibility::Hidden;
        }
    }

    // Record the scene update. The external test measures presented pixels separately.
    if runner.enable_telemetry_capture && !runner.pending_visual_probes.is_empty() {
        let curr_calc = runner.session.progress().map_or(0, |p| p.calculated);
        let curr_cam = runner.camera_mode;
        let curr_local_pos = local_id.and_then(|id| runner.last_visual_positions.get(&id).copied());
        let curr_local_target = local_id
            .and_then(|id| runner.curr_players.get(&id))
            .and_then(|p| p.move_target);
        let frame_now = runner.frame_count;

        let mut remaining = Vec::new();
        let mut resolved_records = Vec::new();
        for probe in runner.pending_visual_probes.drain(..) {
            let triggered = match probe.command_kind {
                "camera_toggle" => curr_cam != probe.submit_camera,
                "rts_order" => {
                    curr_calc > probe.submit_calc_tick
                        && (curr_local_target.is_some()
                            || match (probe.submit_pos, curr_local_pos) {
                                (Some(a), Some(b)) => a.distance(b) > 0.01,
                                _ => false,
                            })
                }
                _ => {
                    curr_calc > probe.submit_calc_tick
                        && match (probe.submit_pos, curr_local_pos) {
                            (Some(a), Some(b)) => a.distance(b) > 0.005,
                            _ => curr_calc >= probe.submit_calc_tick + 2,
                        }
                }
            };
            let expired = probe.submitted_at.elapsed() > Duration::from_secs(2);
            if triggered {
                resolved_records.push(json!({
                    "kind": "input_to_scene_update",
                    "command_kind": probe.command_kind,
                    "order_id": probe.order_id,
                    "latency_ms": probe.submitted_at.elapsed().as_secs_f32() * 1000.0,
                    "sim_tick": curr_calc,
                    "frame": frame_now,
                }));
            } else if !expired {
                remaining.push(probe);
            }
        }
        runner.pending_visual_probes = remaining;
        for rec in resolved_records {
            runner.emit_telemetry(&bridge, rec);
        }
    }

    if runner.enable_telemetry_capture && (runner.frame_count == 1 || runner.frame_count % 6 == 0) {
        let prog = runner.session.progress();
        let wall_ms = runner.started_at.elapsed().as_secs_f32() * 1000.0;
        let frame_now = runner.frame_count;
        let cam_label = runner.camera_mode;
        runner.emit_telemetry(
            &bridge,
            json!({
                "kind": "scene_update",
                "frame": frame_now,
                "wall_ms": wall_ms,
                "epoch": prog.map_or(0, |p| p.epoch),
                "calculated": prog.map_or(0, |p| p.calculated),
                "confirmed": prog.and_then(|p| p.confirmed),
                "camera_mode": cam_label,
                "visual_players": rendered_visuals,
            }),
        );
    }
}

fn update_arena_camera(
    mouse_buttons: Res<ButtonInput<MouseButton>>,
    mut mouse_motion: MessageReader<MouseMotion>,
    mut mouse_wheel: MessageReader<MouseWheel>,
    hud_capture: Res<HudInputCapture>,
    runner: NonSend<ArenaRunner>,
    mut query: Query<(&mut ArenaCameraRig, &mut Transform)>,
) {
    let mut drag_delta = Vec2::ZERO;
    for ev in mouse_motion.read() {
        drag_delta += ev.delta;
    }
    let mut scroll_y = 0.0_f32;
    for ev in mouse_wheel.read() {
        let step = match ev.unit {
            MouseScrollUnit::Line => ev.y * 2.0,
            MouseScrollUnit::Pixel => ev.y * 0.03,
        };
        scroll_y += step;
    }

    let Ok((mut rig, mut transform)) = query.single_mut() else {
        return;
    };

    let alpha = runner.session.render_alpha();

    match runner.camera_mode {
        CameraMode::Strategic => {
            if !hud_capture.pointer_captured && !runner.external_ui_capture {
                if mouse_buttons.pressed(MouseButton::Right)
                    || mouse_buttons.pressed(MouseButton::Middle)
                {
                    rig.yaw -= drag_delta.x * 0.006;
                    rig.pitch = (rig.pitch + drag_delta.y * 0.006).clamp(0.35, 1.48);
                }
                if scroll_y.abs() > f32::EPSILON {
                    rig.distance = (rig.distance - scroll_y).clamp(14.0, 75.0);
                }
            }
            *transform = rig.compute_strategic_transform();
        }
        CameraMode::FirstPerson => {
            if let Some(local_id) = runner.session.local_player_id()
                && let Some(curr) = runner.curr_players.get(&local_id)
            {
                let (base_pos, yaw) = interpolated_player_pose(&runner.prev_players, curr, alpha);
                let smooth_offset = runner
                    .visual_correction_offsets
                    .get(&local_id)
                    .copied()
                    .unwrap_or(Vec3::ZERO);
                let pos = base_pos + smooth_offset;
                let eye = Vec3::new(pos.x, pos.y + 0.55, pos.z);
                let forward = Vec3::new(-yaw.sin(), -0.08, -yaw.cos()).normalize();
                *transform =
                    Transform::from_translation(eye).looking_at(eye + forward * 10.0, Vec3::Y);
            }
        }
    }
}

fn publish_arena_telemetry(
    time: Res<Time>,
    bridge: Res<BridgeHandle>,
    hud_capture: Res<HudInputCapture>,
    mut hud_state: ResMut<HudUiState>,
    mut runner: NonSendMut<ArenaRunner>,
    camera_query: Query<&ArenaCameraRig>,
) {
    runner.telemetry_timer += time.delta_secs();
    if runner.telemetry_timer < TELEMETRY_INTERVAL_SECS {
        return;
    }
    runner.telemetry_timer = 0.0;

    let (camera_distance, camera_yaw_deg) = camera_query
        .single()
        .map(|rig| (rig.distance, rig.yaw.to_degrees().rem_euclid(360.0)))
        .unwrap_or((0.0, 0.0));

    let local_player_id = runner.session.local_player_id();
    let host_player_id = runner.session.host_player_id();
    let progress = runner.session.progress();
    let calculated_tick = progress.map_or(0, |p| p.calculated);
    let confirmed_tick = progress.and_then(|p| p.confirmed);
    let session_epoch = progress.map_or(0, |p| p.epoch);

    let players: Vec<PlayerHudInfo> = runner
        .curr_players
        .values()
        .map(|p| PlayerHudInfo {
            id: p.id,
            color_index: p.color_index,
            is_local: Some(p.id) == local_player_id,
            is_host: Some(p.id) == host_player_id,
        })
        .collect();

    let snapshot = HudSnapshot {
        tick: calculated_tick,
        tick_rate_hz: runner.session.tick_rate_hz(),
        fps: runner.fps_ema,
        sim_tick_ms: runner.last_sim_tick_ms,
        body_count: runner.curr_players.len(),
        paused: false,
        ui_captures_input: hud_capture.any() || runner.external_ui_capture,
        camera_distance,
        camera_yaw_deg,
        seed: runner.session.seed(),
        state_hash: runner.session.state_hash(),
        scene_mode: AppSceneMode::Arena,
        camera_mode: runner.camera_mode,
        room_id: runner.session.room_id().to_string(),
        signaling_url: runner.session.signaling_url().to_string(),
        net_state: runner.session.net_state(),
        net_error: runner.session.net_error(),
        signaling_status: runner.session.signaling_status(),
        signaling_error: runner.session.signaling_error(),
        local_player_id,
        host_player_id,
        is_host: runner.session.is_host(),
        peer_count: runner.session.peer_count(),
        sync_ok: runner.session.sync_ok(),
        sync_status: runner.session.sync_status(),
        sync_last_checked_tick: runner.session.sync_last_checked_tick(),
        players,
        net_provider: runner.session.provider(),
        net_sync_mode: runner.session.sync_mode(),
        input_delay_ticks: runner.session.input_delay_ticks(),
        prediction_window_ticks: runner.session.prediction_window_ticks(),
        history_window_ticks: runner.session.history_window_ticks(),
        session_epoch,
        calculated_tick,
        confirmed_tick,
        extended_state_hash: runner.session.extended_state_hash(),
        rollback_count: runner.session.rollback_count(),
        orders_applied_count: runner.orders_applied_count,
        frame_count: runner.frame_count,
        ttff_ms: runner.ttff_ms,
        local_player_id_str: local_player_id.map(|id| id.to_string()),
        host_player_id_str: host_player_id.map(|id| id.to_string()),
    };

    hud_state.snapshot = snapshot.clone();
    if runner.enable_telemetry_capture {
        runner.emit_telemetry(
            &bridge,
            json!({
                "kind": "hud",
                "snapshot": &snapshot,
            }),
        );
    }
    bridge.publish_snapshot(snapshot);
}

fn update_arena_window_title(
    time: Res<Time>,
    runner: NonSend<ArenaRunner>,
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
        let prog = runner.session.progress();
        let calc = prog.map_or(0, |p| p.calculated);
        let conf_str = prog
            .and_then(|p| p.confirmed)
            .map_or_else(|| "--".to_string(), |c| c.to_string());
        window.title = format!(
            "{} [{} | {}/{} | {:.0} FPS | {} | Room: {} | Peers: {} | C:{}/{} | {}] — WASD | LClick: Move | Space: Cam",
            meta.base_title,
            meta.backend_label,
            runner.session.provider().label(),
            runner.session.sync_mode().label(),
            runner.fps_ema,
            runner.session.net_state().label(),
            runner.session.room_id(),
            runner.session.peer_count(),
            calc,
            conf_str,
            runner.camera_mode.label(),
        );
    }
}

fn interpolated_player_pose(
    prev_players: &BTreeMap<PlayerId, PlayerCubeState>,
    curr: &PlayerCubeState,
    alpha: f32,
) -> (Vec3, f32) {
    let p1 = Vec3::from_array(curr.position);
    let Some(prev) = prev_players.get(&curr.id) else {
        return (p1, curr.yaw);
    };
    let p0 = Vec3::from_array(prev.position);
    let pos = p0.lerp(p1, alpha);
    let dyaw = wrap_angle(curr.yaw - prev.yaw);
    let yaw = wrap_angle(prev.yaw + dyaw * alpha);
    (pos, yaw)
}

#[cfg(all(test, feature = "net-lightyear", not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use bevy::window::{WindowCloseRequested, WindowPlugin};

    #[test]
    fn arena_leaves_only_when_the_last_window_closes() {
        let mut config = PlatformConfig::default();
        config.apply_lightyear_rollback_defaults();
        let mut app = App::new();
        app.add_plugins(WindowPlugin {
            primary_window: None,
            ..default()
        })
        .insert_non_send(ArenaRunner::new(&config).unwrap())
        .add_systems(Last, leave_room_on_exit.in_set(bevy::app::OnAppExitSystems));
        let first = app.world_mut().spawn(Window::default()).id();
        let last = app.world_mut().spawn(Window::default()).id();
        for (window, expected) in [(first, SessionState::Ready), (last, SessionState::Idle)] {
            app.world_mut()
                .write_message(WindowCloseRequested { window });
            // Bevy marks the window on the first update and despawns it on the next.
            app.update();
            app.update();
            assert_eq!(
                app.world().non_send::<ArenaRunner>().session.state(),
                expected
            );
        }
    }
}
