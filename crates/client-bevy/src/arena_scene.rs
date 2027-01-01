use std::collections::BTreeMap;
use std::time::Duration;

use bevy::input::mouse::{AccumulatedMouseScroll, MouseScrollUnit};
use bevy::platform::time::Instant;
use bevy::prelude::*;
use bevy::window::CursorOptions;
use leafwing_input_manager::prelude::*;
use serde_json::json;
use sr2_protocol::session::{Command, GameEvent, GameSession, SessionState};
use sr2_protocol::{
    AppSceneMode, ArenaSnapshot, CameraMode, DEFAULT_ROOM_ID, HudSnapshot, MoveInput,
    PLAYER_COLOR_PALETTE, PlatformConfig, PlayerCubeState, PlayerHudInfo, PlayerId, UiCommand,
    player_color_rgb, quantize_aim_yaw,
};
use sr2_ui_bevy::{HudInputCapture, HudUiCommands, HudUiConfig, HudUiState, Sr2HudPlugin};

use crate::camera::{
    ArenaCameraController, ControlMode, LocalSelectionRingVisual, PilotDirectionMarkerVisual,
    PilotView, RtsOrderCursorVisual, RtsOrderMode, SelectionState, compute_edge_scroll_input,
    ray_intersects_cube, sync_pointer_lock, wrap_angle,
};
use crate::input::{
    ActiveControls, ArenaAction, ArenaInputController, ControlsProfile, InputContext,
    InputContextGuard, InputDebugState, build_input_map,
};
use crate::session_adapter::ArenaSessionAdapter;
use crate::{
    BridgeHandle, MAX_FRAME_DT_SECS, SceneOptions, TELEMETRY_INTERVAL_SECS, WindowTitleMeta,
};

const ARENA_HALF_EXTENT: f32 = 24.0;
const PLAYER_CUBE_HALF_EXTENT: f32 = 0.6;
const VISUAL_CORRECTION_DECAY_RATE: f32 = 18.0;
const VISUAL_CORRECTION_MIN_DELTA_M: f32 = 0.05;
const VISUAL_CORRECTION_MAX_DELTA_M: f32 = 3.0;
const PILOT_AIM_PLANE_Y: f32 = 0.80;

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

        if !app.world().contains_resource::<ActiveControls>() {
            app.init_resource::<ActiveControls>();
        }

        app.insert_resource(HudUiConfig {
            initial_room_id: initial_room,
            signaling_url: self.config.signaling_url.clone(),
            enabled: true,
        })
        .init_resource::<InputContext>()
        .init_resource::<InputContextGuard>()
        .init_resource::<InputDebugState>()
        .init_resource::<SelectionState>()
        .add_plugins((Sr2HudPlugin, InputManagerPlugin::<ArenaAction>::default()))
        // Store the session runner as a NonSend resource so nested headless Bevy `App`
        // (Avian 3D + Lightyear) and `!Send` WebRTC JS handles on wasm32 stay strictly
        // on the main thread with zero `unsafe` Send/Sync shims.
        .insert_non_send(runner)
        .add_systems(Startup, setup_arena_scene)
        .add_systems(Last, leave_room_on_exit.in_set(bevy::app::OnAppExitSystems))
        .add_systems(
            Update,
            (
                sync_runtime_controls_profile,
                poll_native_control_file,
                process_ui_commands,
                poll_network_events,
                update_input_context_and_actions,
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
    prev_body_yaws: BTreeMap<PlayerId, f32>,
    curr_body_yaws: BTreeMap<PlayerId, f32>,
    latest_pilot_aim_point: Option<Vec3>,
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
        let mut session = ArenaSessionAdapter::from_config(config)?;
        let init_players = snapshot_player_map(session.snapshot());
        let init_body_yaws: BTreeMap<PlayerId, f32> = session
            .player_body_yaws()
            .into_iter()
            .map(|(id, (body_yaw, _))| (id, body_yaw))
            .collect();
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
            prev_body_yaws: init_body_yaws.clone(),
            curr_body_yaws: init_body_yaws,
            latest_pilot_aim_point: None,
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
        let fresh_body_yaws: BTreeMap<PlayerId, f32> = self
            .session
            .player_body_yaws()
            .into_iter()
            .map(|(id, (body_yaw, _))| (id, body_yaw))
            .collect();
        self.prev_players = fresh.clone();
        self.curr_players = fresh;
        self.prev_body_yaws = fresh_body_yaws.clone();
        self.curr_body_yaws = fresh_body_yaws;
        self.latest_pilot_aim_point = None;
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
    chassis_meshes: Vec<Handle<Mesh>>,
    body_mesh: Handle<Mesh>,
    weapon_bar_mesh: Handle<Mesh>,
    ring_mesh: Handle<Mesh>,
    chassis_materials: Vec<Handle<StandardMaterial>>,
    body_materials: Vec<Handle<StandardMaterial>>,
    weapon_bar_material: Handle<StandardMaterial>,
    local_ring_material: Handle<StandardMaterial>,
}

#[derive(Component)]
struct PlayerCubeVisual {
    player_id: PlayerId,
    color_index: u8,
    is_local: bool,
}

#[derive(Component)]
struct RobotChassisVisual {
    player_id: PlayerId,
}

#[derive(Component)]
struct RobotBodyVisual {
    player_id: PlayerId,
}

#[derive(Component)]
struct RtsTargetMarkerVisual;

fn setup_arena_scene(
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    mut materials: ResMut<Assets<StandardMaterial>>,
    scene_options: Res<SceneOptions>,
    mut active_controls: ResMut<ActiveControls>,
    bridge: Res<BridgeHandle>,
) {
    let arena_size = ARENA_HALF_EXTENT * 2.0;

    // Spawn singleton semantic input controller bound from the active user profile.
    let (input_map, map_warnings) = build_input_map(&active_controls.profile);
    active_controls.warnings.extend(map_warnings);
    active_controls.dirty = false;
    bridge.set_active_controls_json(active_controls.profile.to_pretty_json());
    for warning in &active_controls.warnings {
        warn!("Controls profile ({}): {}", active_controls.source_label, warning);
    }
    info!(
        "Loaded controls profile '{}' from {} (edge_scroll={:?})",
        active_controls.profile.profile_name,
        active_controls.source_label,
        active_controls.profile.edge_scroll.mode
    );
    commands.spawn((ArenaInputController, input_map));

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

    // Separated RTS/Pilot camera controller (defaults to RTS; Space/Enter switches to Pilot 3rd-person).
    let controller = ArenaCameraController::new(&active_controls.profile);
    let cam_transform = controller.rts.compute_transform();
    let msaa = if scene_options.enable_msaa {
        Msaa::Sample4
    } else {
        Msaa::Off
    };
    commands.spawn((Camera3d::default(), msaa, cam_transform, controller));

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

    // Purely local ground cursor preview when RTS MoveOrder mode (`M`) is armed.
    let order_cursor_mesh = meshes.add(Cuboid::new(1.05, 0.04, 1.05));
    let order_cursor_mat = materials.add(StandardMaterial {
        base_color: Color::srgb(0.98, 0.84, 0.24),
        emissive: LinearRgba::rgb(0.55, 0.44, 0.08),
        unlit: true,
        ..default()
    });
    commands.spawn((
        Mesh3d(order_cursor_mesh),
        MeshMaterial3d(order_cursor_mat),
        Transform::from_xyz(0.0, 0.06, 0.0),
        Visibility::Hidden,
        RtsOrderCursorVisual,
    ));

    // Purely local aim-point reticle marker placed at the camera ray intersection in Pilot mode.
    let pilot_marker_x_mesh = meshes.add(Cuboid::new(0.85, 0.04, 0.12));
    let pilot_marker_z_mesh = meshes.add(Cuboid::new(0.12, 0.04, 0.85));
    let pilot_marker_mat = materials.add(StandardMaterial {
        base_color: Color::srgb(0.32, 0.94, 1.0),
        emissive: LinearRgba::rgb(0.18, 0.68, 0.84),
        unlit: true,
        ..default()
    });
    commands
        .spawn((
            Transform::from_xyz(0.0, 0.08, 0.0),
            Visibility::Hidden,
            PilotDirectionMarkerVisual,
        ))
        .with_children(|marker| {
            marker.spawn((
                Mesh3d(pilot_marker_x_mesh),
                MeshMaterial3d(pilot_marker_mat.clone()),
                Transform::IDENTITY,
            ));
            marker.spawn((
                Mesh3d(pilot_marker_z_mesh),
                MeshMaterial3d(pilot_marker_mat),
                Transform::IDENTITY,
            ));
        });

    // Only the chassis is asset-backed. Hull and weapons remain procedural.
    #[cfg(not(target_arch = "wasm32"))]
    let model = crate::chassis_asset::load()
        .map_err(|err| warn!("Lynx: {err}, using box"))
        .ok();
    #[cfg(target_arch = "wasm32")]
    let model: Option<Vec<Mesh>> = None;
    let use_model = model.is_some();
    let chassis_meshes = match model {
        Some(variants) => variants.into_iter().map(|mesh| meshes.add(mesh)).collect(),
        None => vec![meshes.add(Cuboid::new(1.20, 0.60, 1.20)); PLAYER_COLOR_PALETTE.len()],
    };
    let body_mesh = meshes.add(Cuboid::new(0.90, 0.40, 0.80));
    let weapon_bar_mesh = meshes.add(Cuboid::new(0.18, 0.18, 0.85));
    let ring_mesh = meshes.add(Cuboid::new(1.62, 0.04, 1.62));

    let chassis_materials = (0..PLAYER_COLOR_PALETTE.len())
        .map(|idx| {
            let rgb = player_color_rgb(idx as u8);
            materials.add(StandardMaterial {
                base_color: if use_model {
                    Color::WHITE
                } else {
                    Color::srgb(rgb[0] * 0.52, rgb[1] * 0.52, rgb[2] * 0.52)
                },
                perceptual_roughness: 0.58,
                metallic: 0.28,
                ..default()
            })
        })
        .collect();

    let body_materials = (0..PLAYER_COLOR_PALETTE.len())
        .map(|idx| {
            let rgb = player_color_rgb(idx as u8);
            materials.add(StandardMaterial {
                base_color: Color::srgb(rgb[0], rgb[1], rgb[2]),
                perceptual_roughness: 0.40,
                metallic: 0.18,
                ..default()
            })
        })
        .collect();

    let weapon_bar_material = materials.add(StandardMaterial {
        base_color: Color::srgb(0.18, 0.20, 0.24),
        perceptual_roughness: 0.45,
        metallic: 0.48,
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
        chassis_meshes,
        body_mesh,
        weapon_bar_mesh,
        ring_mesh,
        chassis_materials,
        body_materials,
        weapon_bar_material,
        local_ring_material,
    });
}

/// Hot-applies runtime JSON control profile updates queued from Web JS/debug hooks without restart.
fn sync_runtime_controls_profile(
    bridge: Res<BridgeHandle>,
    mut active_controls: ResMut<ActiveControls>,
    mut input_q: Query<&mut InputMap<ArenaAction>, With<ArenaInputController>>,
    mut cam_q: Query<&mut ArenaCameraController>,
) {
    if let Some(raw_json) = bridge.take_pending_controls_json() {
        let (profile, mut warnings) = ControlsProfile::from_json_with_fallback(&raw_json);
        let (new_map, map_warnings) = build_input_map(&profile);
        warnings.extend(map_warnings);
        if let Ok(mut map) = input_q.single_mut() {
            *map = new_map;
        }
        if let Ok(mut controller) = cam_q.single_mut() {
            controller
                .pilot
                .set_default_distance(profile.sensitivity.pilot_third_person_distance);
        }
        for w in &warnings {
            warn!("Controls profile update warning: {w}");
        }
        bridge.set_active_controls_json(profile.to_pretty_json());
        active_controls.profile = profile;
        active_controls.source_label = "runtime".to_string();
        active_controls.warnings = warnings;
        active_controls.dirty = false;
    }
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

fn local_smoothed_pose(runner: &ArenaRunner) -> Option<(Vec3, f32)> {
    let local_id = runner.session.local_player_id()?;
    let curr = runner.curr_players.get(&local_id)?;
    let alpha = runner.session.render_alpha();
    let (base_pos, yaw) = interpolated_player_pose(&runner.prev_players, curr, alpha);
    let smooth_offset = runner
        .visual_correction_offsets
        .get(&local_id)
        .copied()
        .unwrap_or(Vec3::ZERO);
    Some((base_pos + smooth_offset, yaw))
}

fn switch_control_mode(
    target_mode: ControlMode,
    controller: &mut ArenaCameraController,
    cam_transform: &Transform,
    selection: &mut SelectionState,
    runner: &mut ArenaRunner,
    transition_duration: f32,
    request_native_pointer_lock: bool,
) {
    if controller.control_mode == target_mode {
        return;
    }
    let prev_cam = runner.camera_mode;
    match target_mode {
        ControlMode::Pilot => {
            let cube_yaw = local_smoothed_pose(runner).map_or(0.0, |(_, yaw)| yaw);
            controller.enter_pilot(cam_transform, cube_yaw, transition_duration);
            selection.clear_order_mode();
            // On native Linux we can lock pointer immediately upon entering Pilot;
            // on Web browsers pointer lock requires a mouse click gesture inside the canvas.
            #[cfg(not(target_arch = "wasm32"))]
            {
                controller.pilot.want_pointer_lock = request_native_pointer_lock;
            }
            #[cfg(target_arch = "wasm32")]
            {
                let _ = request_native_pointer_lock;
                controller.pilot.want_pointer_lock = false;
            }
        }
        ControlMode::Rts => {
            let cube_pos = local_smoothed_pose(runner).map(|(pos, _)| pos);
            controller.exit_pilot_to_rts(
                cam_transform,
                cube_pos,
                ARENA_HALF_EXTENT,
                transition_duration,
            );
            selection.clear_order_mode();
        }
    }
    runner.camera_mode = controller.protocol_camera_mode();
    if runner.enable_telemetry_capture && prev_cam != runner.camera_mode {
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

fn process_ui_commands(
    bridge: Res<BridgeHandle>,
    active_controls: Res<ActiveControls>,
    mut hud_cmds: ResMut<HudUiCommands>,
    mut selection: ResMut<SelectionState>,
    mut cam_q: Query<(&mut ArenaCameraController, &Transform)>,
    mut runner: NonSendMut<ArenaRunner>,
) {
    let mut all_cmds = bridge.drain_commands();
    all_cmds.append(&mut hud_cmds.pending);
    let transition_duration = active_controls.profile.sensitivity.camera_transition_duration_secs;

    for cmd in all_cmds {
        match cmd {
            UiCommand::JoinRoom {
                room_id,
                signaling_url,
            } => {
                runner.join_room(room_id, signaling_url);
                selection.reset_for_session();
                if let Ok((mut controller, cam_tf)) = cam_q.single_mut() {
                    switch_control_mode(
                        ControlMode::Rts,
                        &mut controller,
                        cam_tf,
                        &mut selection,
                        &mut runner,
                        transition_duration,
                        false,
                    );
                }
            }
            UiCommand::LeaveRoom => {
                runner.leave_to_solo();
                selection.reset_for_session();
                if let Ok((mut controller, cam_tf)) = cam_q.single_mut() {
                    switch_control_mode(
                        ControlMode::Rts,
                        &mut controller,
                        cam_tf,
                        &mut selection,
                        &mut runner,
                        transition_duration,
                        false,
                    );
                }
            }
            UiCommand::ToggleCameraMode => {
                if let Ok((mut controller, cam_tf)) = cam_q.single_mut() {
                    let next = match controller.control_mode {
                        ControlMode::Rts => ControlMode::Pilot,
                        ControlMode::Pilot => ControlMode::Rts,
                    };
                    switch_control_mode(
                        next,
                        &mut controller,
                        cam_tf,
                        &mut selection,
                        &mut runner,
                        transition_duration,
                        false,
                    );
                }
            }
            UiCommand::SetCameraMode { mode } => {
                if let Ok((mut controller, cam_tf)) = cam_q.single_mut() {
                    let prev_cam = runner.camera_mode;
                    match mode {
                        CameraMode::Strategic => {
                            switch_control_mode(
                                ControlMode::Rts,
                                &mut controller,
                                cam_tf,
                                &mut selection,
                                &mut runner,
                                transition_duration,
                                false,
                            );
                        }
                        CameraMode::ThirdPerson => {
                            controller.set_pilot_view(
                                PilotView::ThirdPerson,
                                cam_tf,
                                transition_duration,
                            );
                            switch_control_mode(
                                ControlMode::Pilot,
                                &mut controller,
                                cam_tf,
                                &mut selection,
                                &mut runner,
                                transition_duration,
                                false,
                            );
                            runner.camera_mode = controller.protocol_camera_mode();
                        }
                        CameraMode::FirstPerson => {
                            controller.set_pilot_view(
                                PilotView::FirstPerson,
                                cam_tf,
                                transition_duration,
                            );
                            switch_control_mode(
                                ControlMode::Pilot,
                                &mut controller,
                                cam_tf,
                                &mut selection,
                                &mut runner,
                                transition_duration,
                                false,
                            );
                            runner.camera_mode = controller.protocol_camera_mode();
                        }
                    }
                    if runner.camera_mode != prev_cam {
                        runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
                    }
                }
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

fn quantize_axis_i8(v: f32) -> i8 {
    if v > 0.25 {
        1
    } else if v < -0.25 {
        -1
    } else {
        0
    }
}

fn raycast_pilot_aim_point(
    window: &Window,
    camera: &Camera,
    cam_gt: &GlobalTransform,
    pointer_locked: bool,
) -> Option<Vec3> {
    let center = Vec2::new(window.width() * 0.5, window.height() * 0.5);
    let screen_pos = if pointer_locked {
        center
    } else {
        window.cursor_position().unwrap_or(center)
    };
    let ray = camera.viewport_to_world(cam_gt, screen_pos).ok()?;
    let raw_pt = if ray.direction.y < -0.015 {
        let t = ((PILOT_AIM_PLANE_Y - ray.origin.y) / ray.direction.y).clamp(1.5, 48.0);
        ray.origin + *ray.direction * t
    } else {
        let projected = ray.origin + *ray.direction * 32.0;
        Vec3::new(projected.x, PILOT_AIM_PLANE_Y, projected.z)
    };
    Some(Vec3::new(
        raw_pt.x.clamp(-ARENA_HALF_EXTENT, ARENA_HALF_EXTENT),
        PILOT_AIM_PLANE_Y,
        raw_pt.z.clamp(-ARENA_HALF_EXTENT, ARENA_HALF_EXTENT),
    ))
}

fn raycast_arena_floor(
    window: &Window,
    camera: &Camera,
    cam_gt: &GlobalTransform,
) -> Option<Vec3> {
    let cursor_pos = window.cursor_position()?;
    let ray = camera.viewport_to_world(cam_gt, cursor_pos).ok()?;
    if ray.direction.y.abs() <= 1e-4 {
        return None;
    }
    let t = -ray.origin.y / ray.direction.y;
    if t <= 0.0 {
        return None;
    }
    let hit = ray.origin + *ray.direction * t;
    if hit.x.abs() <= ARENA_HALF_EXTENT + 1.0 && hit.z.abs() <= ARENA_HALF_EXTENT + 1.0 {
        Some(hit)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn update_input_context_and_actions(
    bridge: Res<BridgeHandle>,
    active_controls: Res<ActiveControls>,
    hud_capture: Res<HudInputCapture>,
    mut input_context: ResMut<InputContext>,
    mut guard: ResMut<InputContextGuard>,
    mut input_debug: ResMut<InputDebugState>,
    mut selection: ResMut<SelectionState>,
    mut input_q: Query<&mut ActionState<ArenaAction>, With<ArenaInputController>>,
    mut windows: Query<(&Window, &mut CursorOptions)>,
    mut camera_q: Query<(&Camera, &GlobalTransform, &Transform, &mut ArenaCameraController)>,
    mut runner: NonSendMut<ArenaRunner>,
) {
    let Ok(mut action_state) = input_q.single_mut() else {
        return;
    };
    let Ok((window, mut cursor_options)) = windows.single_mut() else {
        return;
    };
    let Ok((camera, cam_gt, cam_tf, mut controller)) = camera_q.single_mut() else {
        return;
    };

    let keyboard_blocked = hud_capture.keyboard_captured || runner.external_ui_capture;
    let pointer_blocked = hud_capture.pointer_captured || runner.external_ui_capture;
    let window_focused = window.focused;

    // On Web, sync browser pointer-lock releases (e.g., user pressed Esc while locked in Chrome/Firefox)
    // so we never fight the browser or leave cursor state desynchronized.
    #[cfg(target_arch = "wasm32")]
    {
        let web_locked = bridge.web_pointer_locked();
        if controller.pilot.pointer_locked && !web_locked {
            controller.pilot.want_pointer_lock = false;
            controller.pilot.pointer_locked = false;
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = &bridge;

    // Determine active input context (UiCapture preempts both Rts and DirectControl).
    let next_context = if keyboard_blocked || !window_focused {
        InputContext::UiCapture
    } else if controller.control_mode == ControlMode::Pilot {
        InputContext::DirectControl
    } else {
        InputContext::Rts
    };

    let context_changed = next_context != guard.prev_context;
    let focus_lost = guard.was_window_focused && !window_focused;
    if guard.prev_context == InputContext::UiCapture && next_context != InputContext::UiCapture {
        // 1-frame grace after leaving text input so `Enter` submitting Room ID never triggers mode switch.
        guard.ui_exit_grace_frames = 1;
    }

    if next_context == InputContext::UiCapture || focus_lost {
        // Disable ActionState cleanly: values report released/zero while underlying state stays tracked,
        // preventing stuck keys on context transitions or focus loss.
        action_state.disable();
        selection.clear_order_mode();
        if focus_lost || keyboard_blocked {
            controller.pilot.want_pointer_lock = false;
        }
    } else {
        if action_state.disabled() {
            action_state.enable();
        }
        if context_changed {
            selection.clear_order_mode();
        }
    }

    let allow_one_shots =
        next_context != InputContext::UiCapture && guard.ui_exit_grace_frames == 0;
    let transition_duration = active_controls.profile.sensitivity.camera_transition_duration_secs;

    if allow_one_shots {
        // 1. Toggle Control Mode (`Space` / `Enter`): RTS <-> Pilot (own cube immediately available if only one).
        if action_state.just_pressed(&ArenaAction::ToggleControlMode) {
            let next_mode = match controller.control_mode {
                ControlMode::Rts => ControlMode::Pilot,
                ControlMode::Pilot => ControlMode::Rts,
            };
            switch_control_mode(
                next_mode,
                &mut controller,
                cam_tf,
                &mut selection,
                &mut runner,
                transition_duration,
                true,
            );
        }

        // 2. Cancel (`Esc`): in Pilot returns to RTS; in RTS cancels MoveOrder mode or deselects.
        if action_state.just_pressed(&ArenaAction::CancelAction) {
            match controller.control_mode {
                ControlMode::Pilot => {
                    switch_control_mode(
                        ControlMode::Rts,
                        &mut controller,
                        cam_tf,
                        &mut selection,
                        &mut runner,
                        transition_duration,
                        false,
                    );
                }
                ControlMode::Rts => {
                    if selection.order_mode != RtsOrderMode::None {
                        selection.clear_order_mode();
                    } else {
                        selection.selected_player = None;
                    }
                }
            }
        }

        // 3. Toggle Pilot View (`V`): fast ThirdPerson <-> FirstPerson toggle restoring 3rd-person distance.
        if controller.control_mode == ControlMode::Pilot
            && action_state.just_pressed(&ArenaAction::TogglePilotView)
        {
            let prev_cam = runner.camera_mode;
            controller.toggle_pilot_view(cam_tf, transition_duration);
            runner.camera_mode = controller.protocol_camera_mode();
            if runner.enable_telemetry_capture && prev_cam != runner.camera_mode {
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

        // 4. Mode-specific interactions
        match controller.control_mode {
            ControlMode::Rts => {
                input_debug.fire_pressed = false;
                input_debug.fire_just_pressed = false;

                let local_id = runner.session.local_player_id();
                let own_selected = local_id.is_some() && selection.selected_player == local_id;

                // `M`: arm explicit MoveTo order mode for the selected cube.
                if own_selected && action_state.just_pressed(&ArenaAction::EnterMoveOrderMode) {
                    selection.order_mode = match selection.order_mode {
                        RtsOrderMode::None => RtsOrderMode::MoveTarget,
                        RtsOrderMode::MoveTarget => RtsOrderMode::None,
                    };
                }

                // `LMB`: if MoveOrder mode armed -> issue MoveTo; otherwise select own cube (NEVER bare-map MoveTo!).
                if !pointer_blocked && action_state.just_pressed(&ArenaAction::PrimarySelect) {
                    if selection.order_mode == RtsOrderMode::MoveTarget && own_selected {
                        if let Some(hit) = raycast_arena_floor(window, camera, cam_gt) {
                            runner.input_override = None;
                            runner.issue_move_order([hit.x, hit.z]);
                        }
                        selection.clear_order_mode();
                    } else if let Some(cursor_pos) = window.cursor_position()
                        && let Ok(ray) = camera.viewport_to_world(cam_gt, cursor_pos)
                    {
                        let hit_own = local_id.and_then(|id| {
                            let pos = runner
                                .last_visual_positions
                                .get(&id)
                                .copied()
                                .or_else(|| {
                                    runner
                                        .curr_players
                                        .get(&id)
                                        .map(|p| Vec3::from_array(p.position))
                                })?;
                            ray_intersects_cube(ray, pos, PLAYER_CUBE_HALF_EXTENT).map(|_| id)
                        });
                        selection.selected_player = hit_own;
                        selection.clear_order_mode();
                    }
                }

                // `RMB`: quick MoveTo order for selected own cube (optional quick bind).
                if !pointer_blocked
                    && own_selected
                    && action_state.just_pressed(&ArenaAction::QuickMoveOrder)
                    && let Some(hit) = raycast_arena_floor(window, camera, cam_gt)
                {
                    runner.input_override = None;
                    runner.issue_move_order([hit.x, hit.z]);
                    selection.clear_order_mode();
                }
            }
            ControlMode::Pilot => {
                // Semantic `Fire` action (action-only placeholder; NO Task 2.2 combat/projectiles).
                let fire_pressed = !pointer_blocked && action_state.pressed(&ArenaAction::Fire);
                let fire_just = !pointer_blocked && action_state.just_pressed(&ArenaAction::Fire);
                input_debug.fire_pressed = fire_pressed;
                input_debug.fire_just_pressed = fire_just;
                if fire_just {
                    input_debug.fire_count = input_debug.fire_count.saturating_add(1);
                    // On Web (and native after Esc/blur), clicking inside the arena canvas in Pilot
                    // mode provides the user gesture required for Pointer Lock.
                    if !controller.pilot.pointer_locked {
                        controller.pilot.want_pointer_lock = true;
                    }
                }
            }
        }
    } else {
        input_debug.fire_pressed = false;
        input_debug.fire_just_pressed = false;
    }

    // Recompute final context after any immediate mode switch this frame.
    let final_context = if keyboard_blocked || !window_focused {
        InputContext::UiCapture
    } else if controller.control_mode == ControlMode::Pilot {
        InputContext::DirectControl
    } else {
        InputContext::Rts
    };
    *input_context = final_context;
    guard.prev_context = final_context;
    guard.was_window_focused = window_focused;
    if guard.ui_exit_grace_frames > 0 {
        guard.ui_exit_grace_frames -= 1;
    }

    // Sync OS / browser pointer lock cleanly.
    sync_pointer_lock(
        &mut cursor_options,
        window_focused,
        keyboard_blocked || pointer_blocked,
        &mut controller,
    );

    // Compute Pilot camera-ray aim point (virtual center reticle when pointer locked, cursor when unlocked).
    let pilot_aim_point = if final_context == InputContext::DirectControl {
        raycast_pilot_aim_point(window, camera, cam_gt, controller.pilot.pointer_locked)
    } else {
        None
    };
    runner.latest_pilot_aim_point = pilot_aim_point;

    // Submit deterministic `MoveInput` to GameSession (throttle, chassis turn, quantized horizontal aim).
    if runner.session.state() != SessionState::Ready {
        return;
    }

    let input = if let Some(forced) = runner.input_override {
        forced
    } else if final_context != InputContext::DirectControl {
        // In RTS or UiCapture: zero manual drive immediately so leaving Pilot never leaves
        // stuck velocity, active RTS MoveTo continues, and upper-body aim target stays intact.
        MoveInput {
            world_relative: false,
            aim_yaw_q: None,
            ..MoveInput::default()
        }
    } else {
        let pilot_move = action_state.clamped_axis_pair(&ArenaAction::PilotMove);
        // W/S = forward/reverse along chassis; A/D = turn left(+1)/right(-1) on Y (sign preserved in reverse; no strafe).
        let forward = quantize_axis_i8(pilot_move.y);
        let turn = -quantize_axis_i8(pilot_move.x);

        let aim_yaw_q = pilot_aim_point.map(|aim_pt| {
            let robot_pos = local_smoothed_pose(&runner).map_or(Vec3::ZERO, |(pos, _)| pos);
            let dx = aim_pt.x - robot_pos.x;
            let dz = aim_pt.z - robot_pos.z;
            let aim_yaw = if dx * dx + dz * dz > 0.09 {
                wrap_angle((-dx).atan2(-dz))
            } else {
                controller.pilot.yaw
            };
            quantize_aim_yaw(aim_yaw)
        });

        MoveInput {
            forward,
            strafe: 0,
            turn,
            world_relative: false,
            aim_yaw_q,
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

#[allow(clippy::too_many_arguments)]
fn step_arena_and_sync_visuals(
    mut commands: Commands,
    time: Res<Time>,
    assets: Res<ArenaAssets>,
    bridge: Res<BridgeHandle>,
    hud_capture: Res<HudInputCapture>,
    mut selection: ResMut<SelectionState>,
    mut runner: NonSendMut<ArenaRunner>,
    windows: Query<&Window>,
    camera_q: Query<(&Camera, &GlobalTransform, &ArenaCameraController)>,
    mut visuals_q: Query<
        (Entity, &PlayerCubeVisual, &mut Transform, &mut Visibility),
        (
            Without<LocalSelectionRingVisual>,
            Without<RobotChassisVisual>,
            Without<RobotBodyVisual>,
        ),
    >,
    mut chassis_q: Query<
        (&RobotChassisVisual, &mut Transform),
        (
            Without<PlayerCubeVisual>,
            Without<RobotBodyVisual>,
            Without<RtsTargetMarkerVisual>,
            Without<RtsOrderCursorVisual>,
            Without<PilotDirectionMarkerVisual>,
        ),
    >,
    mut body_q: Query<
        (&RobotBodyVisual, &mut Transform),
        (
            Without<PlayerCubeVisual>,
            Without<RobotChassisVisual>,
            Without<RtsTargetMarkerVisual>,
            Without<RtsOrderCursorVisual>,
            Without<PilotDirectionMarkerVisual>,
        ),
    >,
    mut local_ring_q: Query<
        &mut Visibility,
        (
            With<LocalSelectionRingVisual>,
            Without<PlayerCubeVisual>,
            Without<RtsTargetMarkerVisual>,
            Without<RtsOrderCursorVisual>,
            Without<PilotDirectionMarkerVisual>,
        ),
    >,
    mut target_marker_q: Query<
        (&mut Transform, &mut Visibility),
        (
            With<RtsTargetMarkerVisual>,
            Without<PlayerCubeVisual>,
            Without<RobotChassisVisual>,
            Without<RobotBodyVisual>,
            Without<LocalSelectionRingVisual>,
            Without<RtsOrderCursorVisual>,
            Without<PilotDirectionMarkerVisual>,
        ),
    >,
    mut order_cursor_q: Query<
        (&mut Transform, &mut Visibility),
        (
            With<RtsOrderCursorVisual>,
            Without<PlayerCubeVisual>,
            Without<RobotChassisVisual>,
            Without<RobotBodyVisual>,
            Without<LocalSelectionRingVisual>,
            Without<RtsTargetMarkerVisual>,
            Without<PilotDirectionMarkerVisual>,
        ),
    >,
    mut pilot_marker_q: Query<
        (&mut Transform, &mut Visibility),
        (
            With<PilotDirectionMarkerVisual>,
            Without<PlayerCubeVisual>,
            Without<RobotChassisVisual>,
            Without<RobotBodyVisual>,
            Without<LocalSelectionRingVisual>,
            Without<RtsTargetMarkerVisual>,
            Without<RtsOrderCursorVisual>,
        ),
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
            let new_body_yaws: BTreeMap<PlayerId, f32> = runner
                .session
                .player_body_yaws()
                .into_iter()
                .map(|(id, (body_yaw, _))| (id, body_yaw))
                .collect();
            if prev_epoch != 0 && prog.epoch != prev_epoch {
                // Clean visual reset on epoch transition (join/leave/migration).
                runner.prev_players = new_players.clone();
                runner.curr_players = new_players;
                runner.prev_body_yaws = new_body_yaws.clone();
                runner.curr_body_yaws = new_body_yaws;
                runner.visual_correction_offsets.clear();
                runner.last_submitted_input = None;
            } else if prog.calculated != prev_calc || had_rollback {
                // Capture purely visual smoothing offsets if rollback corrected a robot's position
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
                runner.prev_body_yaws = std::mem::replace(&mut runner.curr_body_yaws, new_body_yaws);
            } else if runner.curr_players.is_empty() && !new_players.is_empty() {
                runner.prev_players = new_players.clone();
                runner.curr_players = new_players;
                runner.prev_body_yaws = new_body_yaws.clone();
                runner.curr_body_yaws = new_body_yaws;
            }
            runner.last_observed_epoch = prog.epoch;
            runner.last_observed_calc_tick = prog.calculated;
        }
    } else if !runner.curr_players.is_empty() {
        runner.prev_players.clear();
        runner.curr_players.clear();
        runner.prev_body_yaws.clear();
        runner.curr_body_yaws.clear();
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
    let cam_info = camera_q.single().ok();
    let mut rendered_visuals: Vec<serde_json::Value> = Vec::new();

    // Auto-select the single local cube once on session/epoch initialization so both `M+LMB`
    // and quick `RMB` work cleanly on startup, while bare `LMB` on empty ground deselects it.
    if let Some(lid) = local_id {
        if runner.curr_players.contains_key(&lid) && selection.initialized_for_local != Some(lid) {
            selection.selected_player = Some(lid);
            selection.initialized_for_local = Some(lid);
            selection.clear_order_mode();
        }
    } else if selection.selected_player.is_some() {
        selection.reset_for_session();
    }

    // Update or despawn existing robot root visuals (root holds smoothed position & visibility).
    let mut existing: BTreeMap<PlayerId, Entity> = BTreeMap::new();
    let mut rendered_yaws: BTreeMap<PlayerId, (f32, f32)> = BTreeMap::new();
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
        let (base_pos, chassis_yaw) = interpolated_player_pose(&runner.prev_players, curr, alpha);
        let body_yaw = interpolated_body_yaw(
            &runner.prev_body_yaws,
            &runner.curr_body_yaws,
            vis.player_id,
            chassis_yaw,
            alpha,
        );
        rendered_yaws.insert(vis.player_id, (chassis_yaw, body_yaw));

        let smooth_offset = runner
            .visual_correction_offsets
            .get(&vis.player_id)
            .copied()
            .unwrap_or(Vec3::ZERO);
        let final_pos = base_pos + smooth_offset;
        transform.translation = final_pos;
        transform.rotation = Quat::IDENTITY;

        let hide_own = is_local
            && cam_info
                .is_some_and(|(_, cam_gt, c)| c.should_hide_local_cube(cam_gt.translation(), final_pos));
        let visible = !hide_own;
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
                "yaw": chassis_yaw,
                "body_yaw": body_yaw,
                "visible": visible,
            }));
        }
    }

    // Rotate independent chassis and upper-body pivots on existing robots.
    for (chassis, mut tf) in &mut chassis_q {
        if let Some(&(chassis_yaw, _)) = rendered_yaws.get(&chassis.player_id) {
            tf.rotation = Quat::from_rotation_y(chassis_yaw);
        }
    }
    for (body, mut tf) in &mut body_q {
        if let Some(&(_, body_yaw)) = rendered_yaws.get(&body.player_id) {
            tf.rotation = Quat::from_rotation_y(body_yaw);
        }
    }

    // Spawn 4-box modular robot visuals for newly joined players (chassis + body + 2 graphite bars, empty head mount).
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
        let mat_idx = (curr.color_index as usize) % assets.body_materials.len();
        let (base_pos, chassis_yaw) = interpolated_player_pose(&runner.prev_players, &curr, alpha);
        let body_yaw = interpolated_body_yaw(
            &runner.prev_body_yaws,
            &runner.curr_body_yaws,
            player_id,
            chassis_yaw,
            alpha,
        );
        let hide_own = is_local
            && cam_info
                .is_some_and(|(_, cam_gt, c)| c.should_hide_local_cube(cam_gt.translation(), base_pos));
        let visible = !hide_own;
        let initial_vis = if visible {
            Visibility::Inherited
        } else {
            Visibility::Hidden
        };
        runner.last_visual_positions.insert(player_id, base_pos);

        commands
            .spawn((
                Transform::from_translation(base_pos),
                initial_vis,
                PlayerCubeVisual {
                    player_id,
                    color_index: curr.color_index,
                    is_local,
                },
            ))
            .with_children(|root| {
                // 1. Chassis pivot (1.20 x 0.60 x 1.20 m darker player shade) + optional local selection ring.
                root.spawn((
                    Transform::from_rotation(Quat::from_rotation_y(chassis_yaw)),
                    Visibility::Inherited,
                    RobotChassisVisual { player_id },
                ))
                .with_children(|chassis| {
                    chassis.spawn((
                        Mesh3d(assets.chassis_meshes[mat_idx].clone()),
                        MeshMaterial3d(assets.chassis_materials[mat_idx].clone()),
                        Transform::from_xyz(0.0, -0.30, 0.0),
                    ));
                    if is_local {
                        chassis.spawn((
                            Mesh3d(assets.ring_mesh.clone()),
                            MeshMaterial3d(assets.local_ring_material.clone()),
                            Transform::from_xyz(0.0, -(PLAYER_CUBE_HALF_EXTENT - 0.03), 0.0),
                            LocalSelectionRingVisual,
                        ));
                    }
                });

                // 2. Upper body pivot (0.90 x 0.40 x 0.80 m player shade) with 3 local mounts:
                //    left & right upper-side graphite weapon bars (0.18 x 0.18 x 0.85 m) + empty center head mount.
                root.spawn((
                    Transform::from_xyz(0.0, 0.20, 0.0)
                        .with_rotation(Quat::from_rotation_y(body_yaw)),
                    Visibility::Inherited,
                    RobotBodyVisual { player_id },
                ))
                .with_children(|body| {
                    body.spawn((
                        Mesh3d(assets.body_mesh.clone()),
                        MeshMaterial3d(assets.body_materials[mat_idx].clone()),
                        Transform::IDENTITY,
                    ));
                    // Left upper-side mount (graphite bar)
                    body.spawn((
                        Mesh3d(assets.weapon_bar_mesh.clone()),
                        MeshMaterial3d(assets.weapon_bar_material.clone()),
                        Transform::from_xyz(-0.46, 0.14, -0.18),
                    ));
                    // Right upper-side mount (graphite bar)
                    body.spawn((
                        Mesh3d(assets.weapon_bar_mesh.clone()),
                        MeshMaterial3d(assets.weapon_bar_material.clone()),
                        Transform::from_xyz(0.46, 0.14, -0.18),
                    ));
                    // Center top head mount (empty placeholder for future head module)
                    body.spawn(Transform::from_xyz(0.0, 0.20, 0.0));
                });
            });

        if runner.enable_telemetry_capture {
            rendered_visuals.push(json!({
                "id": player_id.to_string(),
                "pos": [base_pos.x, base_pos.y, base_pos.z],
                "yaw": chassis_yaw,
                "body_yaw": body_yaw,
                "visible": visible,
            }));
        }
    }

    // Show local cube's selection ring when selected in RTS or when piloting in Third-Person.
    let show_selection_ring = match cam_info {
        Some((_, _, ctrl)) if ctrl.control_mode == ControlMode::Pilot => {
            ctrl.pilot.view == PilotView::ThirdPerson
        }
        _ => local_id.is_some() && selection.selected_player == local_id,
    };
    for mut ring_vis in &mut local_ring_q {
        *ring_vis = if show_selection_ring {
            Visibility::Inherited
        } else {
            Visibility::Hidden
        };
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

    // Update purely local RTS MoveOrder ground preview cursor (`M` mode).
    if let Ok((mut cursor_tf, mut cursor_vis)) = order_cursor_q.single_mut() {
        let pointer_blocked = hud_capture.pointer_captured || runner.external_ui_capture;
        if selection.order_mode == RtsOrderMode::MoveTarget
            && !pointer_blocked
            && let Some((camera, cam_gt, ctrl)) = cam_info
            && ctrl.control_mode == ControlMode::Rts
            && let Ok(window) = windows.single()
            && let Some(hit) = raycast_arena_floor(window, camera, cam_gt)
        {
            cursor_tf.translation = Vec3::new(hit.x, 0.06, hit.z);
            *cursor_vis = Visibility::Inherited;
        } else {
            *cursor_vis = Visibility::Hidden;
        }
    }

    // Update purely local Pilot aim-point marker at the camera ray intersection (3rd & 1st person).
    if let Ok((mut pilot_tf, mut pilot_vis)) = pilot_marker_q.single_mut() {
        if let Some((_, _, ctrl)) = cam_info
            && ctrl.control_mode == ControlMode::Pilot
            && let Some(aim_pt) = runner.latest_pilot_aim_point
        {
            pilot_tf.translation = Vec3::new(aim_pt.x, 0.08, aim_pt.z);
            pilot_tf.rotation = Quat::from_rotation_y(ctrl.pilot.yaw);
            *pilot_vis = Visibility::Inherited;
        } else {
            *pilot_vis = Visibility::Hidden;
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

#[allow(clippy::too_many_arguments)]
fn update_arena_camera(
    time: Res<Time>,
    bridge: Res<BridgeHandle>,
    active_controls: Res<ActiveControls>,
    input_context: Res<InputContext>,
    accumulated_scroll: Res<AccumulatedMouseScroll>,
    hud_capture: Res<HudInputCapture>,
    windows: Query<&Window>,
    input_q: Query<&ActionState<ArenaAction>, With<ArenaInputController>>,
    mut runner: NonSendMut<ArenaRunner>,
    mut query: Query<(&mut ArenaCameraController, &mut Transform)>,
) {
    let Ok((mut controller, mut transform)) = query.single_mut() else {
        return;
    };
    let Ok(action_state) = input_q.single() else {
        return;
    };
    let dt = time.delta_secs().clamp(0.0, MAX_FRAME_DT_SECS);
    let profile = &active_controls.profile;
    let sens = &profile.sensitivity;
    let pointer_blocked = hud_capture.pointer_captured || runner.external_ui_capture;

    // Normalize line-based (desktop wheel) and pixel-based (browser/trackpad) wheel deltas.
    let wheel_scale = match accumulated_scroll.unit {
        MouseScrollUnit::Line => 1.0,
        MouseScrollUnit::Pixel => 0.012,
    };

    let zoom_modifier_pressed = action_state.pressed(&ArenaAction::CameraZoomModifier);
    let zoom_wheel = if !pointer_blocked {
        action_state.value(&ArenaAction::CameraZoomWheel) * wheel_scale
    } else {
        0.0
    };
    let zoom_keys = action_state.clamped_value(&ArenaAction::CameraZoomKeys);
    let tilt_keys = action_state.clamped_value(&ArenaAction::CameraTiltKeys);
    // Guarantee `Ctrl + Wheel` zoom NEVER simultaneously tilts the RTS camera.
    let rts_tilt_wheel =
        if !pointer_blocked && !zoom_modifier_pressed && zoom_wheel.abs() <= f32::EPSILON {
            action_state.value(&ArenaAction::CameraTiltWheel) * wheel_scale
        } else {
            0.0
        };

    let target_transform = match controller.control_mode {
        ControlMode::Rts => {
            if *input_context == InputContext::Rts {
                // 1. Pan via WASD / Arrows (relative to camera horizontal yaw) + optional Edge Scroll.
                let mut pan_vec = action_state.clamped_axis_pair(&ArenaAction::CameraPan);
                let rotate_drag_active =
                    !pointer_blocked && action_state.pressed(&ArenaAction::CameraRotateHold);

                let edge_vec = if !rotate_drag_active
                    && let Ok(window) = windows.single()
                {
                    compute_edge_scroll_input(
                        window,
                        profile,
                        bridge.web_fullscreen(),
                        pointer_blocked,
                    )
                } else {
                    Vec2::ZERO
                };

                let forward_xz = Vec3::new(-controller.rts.yaw.sin(), 0.0, -controller.rts.yaw.cos());
                let right_xz = Vec3::new(controller.rts.yaw.cos(), 0.0, -controller.rts.yaw.sin());

                if pan_vec.length_squared() > 1.0 {
                    pan_vec = pan_vec.normalize();
                }
                let pan_delta = (right_xz * pan_vec.x + forward_xz * pan_vec.y)
                    * (sens.rts_pan_speed * dt)
                    + (right_xz * edge_vec.x + forward_xz * edge_vec.y)
                        * (profile.edge_scroll.speed * dt);
                controller.rts.target += pan_delta;

                // 2. Yaw rotation via Home/End and `[` / `]`, plus optional mouse-drag orbit (`MMB`).
                let rot_keys = action_state.clamped_value(&ArenaAction::CameraRotateYaw);
                if rot_keys.abs() > f32::EPSILON {
                    controller.rts.yaw -= rot_keys * sens.rts_rotate_key_speed * dt;
                }
                if rotate_drag_active {
                    let mouse_delta = action_state.axis_pair(&ArenaAction::PilotAim);
                    controller.rts.yaw -= mouse_delta.x * sens.rts_rotate_mouse_sensitivity;
                    controller.rts.pitch += mouse_delta.y * sens.rts_rotate_mouse_sensitivity;
                }

                // 3. RTS Tilt (pitch) via PageUp/PageDown and unmodified Mouse Wheel.
                if tilt_keys.abs() > f32::EPSILON {
                    controller.rts.pitch += tilt_keys * sens.rts_tilt_key_speed * dt;
                }
                if rts_tilt_wheel.abs() > f32::EPSILON {
                    controller.rts.pitch += rts_tilt_wheel * sens.rts_tilt_wheel_sensitivity;
                }

                // 4. Separate RTS Zoom via `Ctrl + Wheel` (or custom zoom keys).
                if zoom_keys.abs() > f32::EPSILON {
                    controller.rts.distance -= zoom_keys * sens.rts_zoom_key_speed * dt;
                }
                if zoom_wheel.abs() > f32::EPSILON {
                    controller.rts.distance -= zoom_wheel * sens.rts_zoom_wheel_sensitivity;
                }

                // 5. Reset camera orientation & zoom (`\` / Backslash).
                if action_state.just_pressed(&ArenaAction::CameraReset) {
                    controller.rts.reset_orientation_and_zoom();
                    controller.transition = Some(crate::camera::CameraTransition::start(
                        &transform,
                        sens.camera_transition_duration_secs,
                    ));
                }

                controller.rts.clamp(ARENA_HALF_EXTENT);
            }
            controller.rts.compute_transform()
        }
        ControlMode::Pilot => {
            if *input_context == InputContext::DirectControl {
                // 1. Mouse look (when pointer locked, or RMB/MMB drag fallback if unlocked).
                let drag_fallback = !controller.pilot.pointer_locked
                    && !pointer_blocked
                    && (action_state.pressed(&ArenaAction::QuickMoveOrder)
                        || action_state.pressed(&ArenaAction::CameraRotateHold));
                if controller.pilot.pointer_locked || drag_fallback {
                    let aim_delta = action_state.axis_pair(&ArenaAction::PilotAim);
                    if aim_delta.length_squared() > 0.0 {
                        controller.pilot.yaw =
                            wrap_angle(controller.pilot.yaw - aim_delta.x * sens.pilot_aim_sensitivity);
                        let y_sign = if sens.pilot_aim_invert_y { -1.0 } else { 1.0 };
                        let pitch_delta = match controller.pilot.view {
                            PilotView::ThirdPerson => {
                                aim_delta.y * sens.pilot_aim_sensitivity * y_sign
                            }
                            PilotView::FirstPerson => {
                                -aim_delta.y * sens.pilot_aim_sensitivity * y_sign
                            }
                        };
                        controller.pilot.adjust_pitch(pitch_delta);
                    }
                }

                // 2. Pitch adjustment via PageUp/PageDown (no conflict with Pilot scroll-wheel zoom).
                if tilt_keys.abs() > f32::EPSILON {
                    controller
                        .pilot
                        .adjust_pitch(tilt_keys * sens.pilot_tilt_key_speed * dt);
                }

                // 3. Continuous boom zoom via Mouse Wheel (and optional PilotZoomKeys):
                //    scroll forward glides smoothly toward eyes -> FirstPerson; scroll back -> ThirdPerson.
                let pilot_zoom_wheel = if !pointer_blocked {
                    action_state.value(&ArenaAction::PilotZoomWheel) * wheel_scale
                } else {
                    0.0
                };
                let pilot_zoom_keys = action_state.clamped_value(&ArenaAction::PilotZoomKeys);
                let delta_in = pilot_zoom_wheel * sens.pilot_zoom_wheel_sensitivity
                    + pilot_zoom_keys * sens.pilot_zoom_key_speed * dt;
                if delta_in.abs() > f32::EPSILON {
                    let prev_cam = runner.camera_mode;
                    if controller.apply_pilot_zoom(
                        delta_in,
                        &transform,
                        sens.camera_transition_duration_secs,
                    ) {
                        runner.camera_mode = controller.protocol_camera_mode();
                        if runner.enable_telemetry_capture && prev_cam != runner.camera_mode {
                            let submit_calc_tick =
                                runner.session.progress().map_or(0, |p| p.calculated);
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
                }
            }

            controller.pilot.tick_distance_smoothing(dt);

            if let Some((cube_pos, _)) = local_smoothed_pose(&runner) {
                controller
                    .pilot
                    .compute_transform(cube_pos, ARENA_HALF_EXTENT)
            } else {
                *transform
            }
        }
    };

    if let Some(mut transition) = controller.transition {
        let (blended, finished) = transition.sample(target_transform, dt);
        *transform = blended;
        controller.transition = if finished { None } else { Some(transition) };
    } else {
        *transform = target_transform;
    }
}

fn publish_arena_telemetry(
    time: Res<Time>,
    bridge: Res<BridgeHandle>,
    hud_capture: Res<HudInputCapture>,
    mut hud_state: ResMut<HudUiState>,
    mut runner: NonSendMut<ArenaRunner>,
    camera_query: Query<&ArenaCameraController>,
) {
    runner.telemetry_timer += time.delta_secs();
    if runner.telemetry_timer < TELEMETRY_INTERVAL_SECS {
        return;
    }
    runner.telemetry_timer = 0.0;

    let (camera_distance, camera_yaw_deg) = camera_query
        .single()
        .map(|ctrl| match ctrl.control_mode {
            ControlMode::Rts => (
                ctrl.rts.distance,
                ctrl.rts.yaw.to_degrees().rem_euclid(360.0),
            ),
            ControlMode::Pilot => (
                match ctrl.pilot.view {
                    PilotView::ThirdPerson => ctrl.pilot.third_person_distance,
                    PilotView::FirstPerson => 0.0,
                },
                ctrl.pilot.yaw.to_degrees().rem_euclid(360.0),
            ),
        })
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
    selection: Res<SelectionState>,
    camera_q: Query<&ArenaCameraController>,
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
        let mode_label = camera_q
            .single()
            .map(|c| c.display_label())
            .unwrap_or_else(|_| runner.camera_mode.label());
        let order_tag = if selection.order_mode == RtsOrderMode::MoveTarget {
            " | [MOVE: LMB/Esc]"
        } else {
            ""
        };
        window.title = format!(
            "{} [{} | {}/{} | {:.0} FPS | {} | Room: {} | Peers: {} | C:{}/{} | {}{}] — Space/Enter: Pilot | V: 3rd/1st",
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
            mode_label,
            order_tag,
        );
    }
}

fn interpolated_body_yaw(
    prev_body_yaws: &BTreeMap<PlayerId, f32>,
    curr_body_yaws: &BTreeMap<PlayerId, f32>,
    player_id: PlayerId,
    fallback_yaw: f32,
    alpha: f32,
) -> f32 {
    let curr = curr_body_yaws.get(&player_id).copied().unwrap_or(fallback_yaw);
    let Some(&prev) = prev_body_yaws.get(&player_id) else {
        return curr;
    };
    let dyaw = wrap_angle(curr - prev);
    wrap_angle(prev + dyaw * alpha)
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
