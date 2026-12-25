use std::collections::BTreeMap;

use bevy::input::mouse::{MouseMotion, MouseScrollUnit, MouseWheel};
use bevy::platform::time::Instant;
use bevy::prelude::*;
use sr2_networking::{NetEvent, NetRoomClient};
use sr2_protocol::{
    AppSceneMode, CameraMode, DEFAULT_ROOM_ID, HudSnapshot, MoveInput, NetConnectionState,
    NetMessage, PLAYER_COLOR_PALETTE, PlatformConfig, PlayerCubeState, PlayerHudInfo, PlayerId,
    UiCommand, player_color_rgb,
};
use sr2_simulation::{ARENA_HALF_EXTENT, ArenaSim, PLAYER_CUBE_HALF_EXTENT, wrap_angle};
use sr2_ui_bevy::{HudInputCapture, HudUiCommands, HudUiConfig, HudUiState, Sr2HudPlugin};

use crate::{BridgeHandle, MAX_FRAME_DT_SECS, SceneOptions, TELEMETRY_INTERVAL_SECS, WindowTitleMeta};

const SOLO_PLAYER_ID: PlayerId = 0x5010_0001;
const NET_INPUT_HEARTBEAT_SECS: f32 = 0.14;
const HASH_CHECK_TICK_INTERVAL: u64 = 30;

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

        let mut runner = ArenaRunner::new(&self.config);
        if let Some(auto_room) = self.config.initial_room_id.clone() {
            runner.join_room(auto_room, self.config.signaling_url.clone());
        }

        app.insert_resource(HudUiConfig {
            initial_room_id: initial_room,
            signaling_url: self.config.signaling_url.clone(),
            enabled: true,
        })
        .add_plugins(Sr2HudPlugin)
        .insert_resource(runner)
        .add_systems(Startup, setup_arena_scene)
        .add_systems(
            Update,
            (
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

#[derive(Resource)]
struct ArenaRunner {
    sim: ArenaSim,
    prev_players: BTreeMap<PlayerId, PlayerCubeState>,
    local_player_id: Option<PlayerId>,
    net: Option<NetRoomClient>,
    room_id: String,
    signaling_url: String,
    synced_from_host: bool,
    sync_ok: bool,
    camera_mode: CameraMode,
    accumulator: f32,
    last_sim_tick_ms: f32,
    fps_ema: f32,
    telemetry_timer: f32,
    net_heartbeat_timer: f32,
    last_sent_input: MoveInput,
    last_hash_check_tick: u64,
    external_ui_capture: bool,
}

impl ArenaRunner {
    fn new(config: &PlatformConfig) -> Self {
        let room_id = config
            .initial_room_id
            .clone()
            .unwrap_or_else(|| DEFAULT_ROOM_ID.to_string());
        let mut sim = ArenaSim::for_room(config.tick_rate_hz, &room_id);
        sim.spawn_player(SOLO_PLAYER_ID);
        let prev_players = sim.players().clone();

        Self {
            sim,
            prev_players,
            local_player_id: Some(SOLO_PLAYER_ID),
            net: None,
            room_id,
            signaling_url: config.signaling_url.clone(),
            synced_from_host: false,
            sync_ok: true,
            camera_mode: CameraMode::Strategic,
            accumulator: 0.0,
            last_sim_tick_ms: 0.0,
            fps_ema: 60.0,
            telemetry_timer: TELEMETRY_INTERVAL_SECS,
            net_heartbeat_timer: 0.0,
            last_sent_input: MoveInput::default(),
            last_hash_check_tick: 0,
            external_ui_capture: false,
        }
    }

    fn join_room(&mut self, room_id: String, signaling_url: String) {
        let clean_room = if room_id.trim().is_empty() {
            DEFAULT_ROOM_ID.to_string()
        } else {
            room_id.trim().to_string()
        };
        let clean_sig = if signaling_url.trim().is_empty() {
            self.signaling_url.clone()
        } else {
            signaling_url.trim().to_string()
        };

        self.room_id = clean_room.clone();
        self.signaling_url = clean_sig.clone();
        self.sim = ArenaSim::for_room(self.sim.tick_rate_hz, &clean_room);
        self.prev_players.clear();
        self.local_player_id = None;
        self.synced_from_host = false;
        self.sync_ok = true;
        self.accumulator = 0.0;
        self.last_sent_input = MoveInput::default();
        self.net = Some(NetRoomClient::connect(&clean_sig, &clean_room));
        self.telemetry_timer = TELEMETRY_INTERVAL_SECS;
    }

    fn leave_room(&mut self) {
        if let (Some(net), Some(local_id)) = (self.net.as_mut(), self.local_player_id) {
            net.broadcast(&NetMessage::PlayerLeft {
                player_id: local_id,
            });
        }
        self.net = None;
        self.sim = ArenaSim::for_room(self.sim.tick_rate_hz, &self.room_id);
        self.sim.spawn_player(SOLO_PLAYER_ID);
        self.prev_players = self.sim.players().clone();
        self.local_player_id = Some(SOLO_PLAYER_ID);
        self.synced_from_host = false;
        self.sync_ok = true;
        self.accumulator = 0.0;
        self.last_sent_input = MoveInput::default();
        self.telemetry_timer = TELEMETRY_INTERVAL_SECS;
    }

    fn net_state(&self) -> NetConnectionState {
        self.net
            .as_ref()
            .map(NetRoomClient::state)
            .unwrap_or(NetConnectionState::Solo)
    }

    fn is_established_host_excluding(&self, newcomer: PlayerId) -> bool {
        let Some(local_id) = self.local_player_id else {
            return false;
        };
        let lowest_existing = self
            .sim
            .players()
            .keys()
            .copied()
            .filter(|&id| id != newcomer)
            .min();
        lowest_existing == Some(local_id)
    }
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

fn process_ui_commands(
    bridge: Res<BridgeHandle>,
    mut hud_cmds: ResMut<HudUiCommands>,
    mut runner: ResMut<ArenaRunner>,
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
                runner.leave_room();
            }
            UiCommand::ToggleCameraMode => {
                runner.camera_mode = runner.camera_mode.toggled();
                runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
            }
            UiCommand::SetCameraMode { mode } => {
                runner.camera_mode = mode;
                runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
            }
            UiCommand::SetTickRate { tick_rate_hz } => {
                runner.sim.set_tick_rate(tick_rate_hz);
                runner.accumulator = 0.0;
                runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
            }
            UiCommand::SetUiCapturesInput { captured } => {
                runner.external_ui_capture = captured;
            }
            UiCommand::SetPaused { .. } | UiCommand::RespawnCubes { .. } => {}
        }
    }
}

fn poll_network_events(mut runner: ResMut<ArenaRunner>) {
    let events = {
        let Some(net) = runner.net.as_mut() else {
            return;
        };
        net.poll()
    };

    for event in events {
        match event {
            NetEvent::LocalAssigned { local_id } => {
                runner.local_player_id = Some(local_id);
                runner.sim.spawn_player(local_id);
                runner.prev_players = runner.sim.players().clone();
                let hello = NetMessage::Hello {
                    player_id: local_id,
                    tick: runner.sim.tick,
                    has_active_room: runner.sim.tick > 15 || runner.synced_from_host,
                };
                if let Some(net) = runner.net.as_mut() {
                    net.broadcast(&hello);
                }
                runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
            }
            NetEvent::PeerConnected { peer_id, player_id } => {
                runner.sim.spawn_player(player_id);
                if let Some(local_id) = runner.local_player_id {
                    let hello = NetMessage::Hello {
                        player_id: local_id,
                        tick: runner.sim.tick,
                        has_active_room: runner.sim.tick > 15 || runner.synced_from_host,
                    };
                    if let Some(net) = runner.net.as_mut() {
                        net.send_to(peer_id, &hello);
                    }
                }
                runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
            }
            NetEvent::PeerDisconnected { player_id, .. } => {
                runner.sim.remove_player(player_id);
                runner.prev_players.remove(&player_id);
                runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
            }
            NetEvent::MessageReceived {
                from_peer: _,
                from_player,
                message,
            } => match message {
                NetMessage::Hello {
                    player_id,
                    tick: remote_tick,
                    ..
                } => {
                    let local_id = runner.local_player_id;
                    let we_are_authoritative = match local_id {
                        Some(lid) => {
                            if runner.sim.tick > remote_tick + 3 {
                                runner.is_established_host_excluding(player_id)
                            } else if remote_tick > runner.sim.tick + 3 {
                                false
                            } else {
                                lid < player_id && runner.is_established_host_excluding(player_id)
                            }
                        }
                        None => false,
                    };

                    if we_are_authoritative {
                        runner.sim.spawn_player(player_id);
                        let snapshot = runner.sim.to_snapshot();
                        if let Some(net) = runner.net.as_mut() {
                            net.broadcast(&NetMessage::RoomStateSync { snapshot });
                        }
                    } else {
                        // Ensure newcomer is visible even before host snapshot arrives
                        runner.sim.spawn_player(player_id);
                    }
                    runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
                }
                NetMessage::RoomStateSync { snapshot } => {
                    let should_apply = !runner.synced_from_host
                        || snapshot.tick >= runner.sim.tick
                        || snapshot.players.len() > runner.sim.player_count();

                    if should_apply {
                        runner.sim.apply_snapshot(&snapshot);
                        runner.synced_from_host = true;

                        if let Some(local_id) = runner.local_player_id {
                            let just_added = runner.sim.player(local_id).is_none();
                            runner.sim.spawn_player(local_id);
                            if just_added
                                && let Some(p) = runner.sim.player(local_id).cloned()
                            {
                                let tick = runner.sim.tick;
                                if let Some(net) = runner.net.as_mut() {
                                    net.broadcast(&NetMessage::PlayerInput {
                                        player_id: local_id,
                                        tick,
                                        input: p.input,
                                        position: p.position,
                                        velocity: p.velocity,
                                        yaw: p.yaw,
                                    });
                                }
                            }
                        }
                        runner.prev_players = runner.sim.players().clone();
                        runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
                    }
                }
                NetMessage::PlayerInput {
                    player_id,
                    input,
                    position,
                    velocity,
                    yaw,
                    ..
                } => {
                    if Some(player_id) != runner.local_player_id {
                        runner
                            .sim
                            .apply_remote_input_update(player_id, input, position, velocity, yaw);
                    }
                }
                NetMessage::MoveOrder { player_id, target } => {
                    runner.sim.set_move_target(player_id, target[0], target[1]);
                }
                NetMessage::PlayerLeft { player_id } => {
                    if Some(player_id) != runner.local_player_id {
                        runner.sim.remove_player(player_id);
                        runner.prev_players.remove(&player_id);
                    }
                }
                NetMessage::StateHashCheck { tick, state_hash } => {
                    if tick == runner.sim.tick && from_player != runner.local_player_id.unwrap_or(0)
                    {
                        runner.sync_ok = state_hash == runner.sim.state_hash_hex();
                    }
                }
            },
            NetEvent::Error(_) => {
                runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
            }
        }
    }
}

fn gather_local_input_and_hotkeys(
    time: Res<Time>,
    keys: Res<ButtonInput<KeyCode>>,
    hud_capture: Res<HudInputCapture>,
    mut runner: ResMut<ArenaRunner>,
) {
    let keyboard_blocked = hud_capture.keyboard_captured || runner.external_ui_capture;

    if !keyboard_blocked && keys.just_pressed(KeyCode::Space) {
        runner.camera_mode = runner.camera_mode.toggled();
        runner.telemetry_timer = TELEMETRY_INTERVAL_SECS;
    }

    let input = if keyboard_blocked {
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

    if let Some(local_id) = runner.local_player_id {
        runner.sim.set_player_input(local_id, input);

        runner.net_heartbeat_timer += time.delta_secs();
        let input_changed = input != runner.last_sent_input;
        let heartbeat_due = runner.net_heartbeat_timer >= NET_INPUT_HEARTBEAT_SECS;

        if (input_changed || heartbeat_due)
            && let Some(p) = runner.sim.player(local_id).cloned()
        {
            let tick = runner.sim.tick;
            let has_peers = runner.net.as_ref().is_some_and(|n| n.peer_count() > 0);
            if has_peers {
                runner.last_sent_input = input;
                runner.net_heartbeat_timer = 0.0;
                if let Some(net) = runner.net.as_mut() {
                    net.broadcast(&NetMessage::PlayerInput {
                        player_id: local_id,
                        tick,
                        input,
                        position: p.position,
                        velocity: p.velocity,
                        yaw: p.yaw,
                    });
                }
            }
        }
    }
}

fn step_arena_and_sync_visuals(
    mut commands: Commands,
    time: Res<Time>,
    assets: Res<ArenaAssets>,
    mut runner: ResMut<ArenaRunner>,
    mut visuals_q: Query<(Entity, &PlayerCubeVisual, &mut Transform, &mut Visibility)>,
) {
    let raw_dt = time.delta_secs();
    if raw_dt > 0.0001 {
        let inst_fps = 1.0 / raw_dt;
        runner.fps_ema = runner.fps_ema * 0.9 + inst_fps * 0.1;
    }

    let fixed_dt = runner.sim.dt;
    runner.accumulator += raw_dt.min(MAX_FRAME_DT_SECS);
    while runner.accumulator >= fixed_dt {
        runner.prev_players = runner.sim.players().clone();

        let t0 = Instant::now();
        runner.sim.step();
        runner.last_sim_tick_ms = t0.elapsed().as_secs_f32() * 1000.0;
        runner.accumulator -= fixed_dt;

        // Periodic host state hash broadcast
        if runner.sim.tick >= runner.last_hash_check_tick + HASH_CHECK_TICK_INTERVAL {
            runner.last_hash_check_tick = runner.sim.tick;
            let tick = runner.sim.tick;
            let state_hash = runner.sim.state_hash_hex();
            if let Some(net) = runner.net.as_mut()
                && net.is_host()
                && net.peer_count() > 0
            {
                net.broadcast(&NetMessage::StateHashCheck { tick, state_hash });
            }
        }
    }

    let alpha = (runner.accumulator / fixed_dt).clamp(0.0, 1.0);
    let local_id = runner.local_player_id;
    let first_person = runner.camera_mode == CameraMode::FirstPerson;

    // Track existing visual entities by PlayerId
    let mut existing: BTreeMap<PlayerId, Entity> = BTreeMap::new();
    for (entity, vis, mut transform, mut visibility) in &mut visuals_q {
        let Some(curr) = runner.sim.player(vis.player_id) else {
            commands.entity(entity).despawn();
            continue;
        };

        let is_local = Some(vis.player_id) == local_id;
        if vis.color_index != curr.color_index || vis.is_local != is_local {
            commands.entity(entity).despawn();
            continue;
        }

        existing.insert(vis.player_id, entity);
        let (pos, yaw) = interpolated_player_pose(&runner.prev_players, curr, alpha);
        transform.translation = pos;
        transform.rotation = Quat::from_rotation_y(yaw);

        // Hide own cube in First-Person mode so the camera has a clear view forward
        *visibility = if first_person && is_local {
            Visibility::Hidden
        } else {
            Visibility::Inherited
        };
    }

    // Spawn visuals for newly joined players
    for (player_id, curr) in runner.sim.players() {
        if existing.contains_key(player_id) {
            continue;
        }

        let is_local = Some(*player_id) == local_id;
        let mat_idx = (curr.color_index as usize) % assets.palette_materials.len();
        let (pos, yaw) = interpolated_player_pose(&runner.prev_players, curr, alpha);
        let initial_vis = if first_person && is_local {
            Visibility::Hidden
        } else {
            Visibility::Inherited
        };

        commands
            .spawn((
                Mesh3d(assets.cube_mesh.clone()),
                MeshMaterial3d(assets.palette_materials[mat_idx].clone()),
                Transform {
                    translation: pos,
                    rotation: Quat::from_rotation_y(yaw),
                    scale: Vec3::ONE,
                },
                initial_vis,
                PlayerCubeVisual {
                    player_id: *player_id,
                    color_index: curr.color_index,
                    is_local,
                },
            ))
            .with_children(|cube| {
                // Bright front visor so cube heading is unmistakable
                cube.spawn((
                    Mesh3d(assets.visor_mesh.clone()),
                    MeshMaterial3d(assets.visor_material.clone()),
                    Transform::from_xyz(0.0, 0.22, -(PLAYER_CUBE_HALF_EXTENT + 0.04)),
                ));

                // Ground highlight pad under the local player's cube
                if is_local {
                    cube.spawn((
                        Mesh3d(assets.ring_mesh.clone()),
                        MeshMaterial3d(assets.local_ring_material.clone()),
                        Transform::from_xyz(0.0, -(PLAYER_CUBE_HALF_EXTENT - 0.03), 0.0),
                    ));
                }
            });
    }
}

fn update_arena_camera(
    mouse_buttons: Res<ButtonInput<MouseButton>>,
    mut mouse_motion: MessageReader<MouseMotion>,
    mut mouse_wheel: MessageReader<MouseWheel>,
    hud_capture: Res<HudInputCapture>,
    runner: Res<ArenaRunner>,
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

    let alpha = (runner.accumulator / runner.sim.dt).clamp(0.0, 1.0);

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
            if let Some(local_id) = runner.local_player_id
                && let Some(curr) = runner.sim.player(local_id)
            {
                let (pos, yaw) = interpolated_player_pose(&runner.prev_players, curr, alpha);
                let eye = Vec3::new(pos.x, pos.y + 0.55, pos.z);
                let forward = Vec3::new(-yaw.sin(), -0.08, -yaw.cos()).normalize();
                *transform = Transform::from_translation(eye).looking_at(eye + forward * 10.0, Vec3::Y);
            }
        }
    }
}

fn publish_arena_telemetry(
    time: Res<Time>,
    bridge: Res<BridgeHandle>,
    hud_capture: Res<HudInputCapture>,
    mut hud_state: ResMut<HudUiState>,
    mut runner: ResMut<ArenaRunner>,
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

    let host_player_id = runner
        .net
        .as_ref()
        .and_then(NetRoomClient::host_player_id)
        .or(runner.local_player_id);
    let is_host = runner
        .net
        .as_ref()
        .map(NetRoomClient::is_host)
        .unwrap_or(true);
    let peer_count = runner
        .net
        .as_ref()
        .map(NetRoomClient::peer_count)
        .unwrap_or(0);
    let net_error = runner
        .net
        .as_ref()
        .and_then(|n| n.last_error().map(str::to_string));

    let players: Vec<PlayerHudInfo> = runner
        .sim
        .players()
        .values()
        .map(|p| PlayerHudInfo {
            id: p.id,
            color_index: p.color_index,
            is_local: Some(p.id) == runner.local_player_id,
            is_host: Some(p.id) == host_player_id,
        })
        .collect();

    let snapshot = HudSnapshot {
        tick: runner.sim.tick,
        tick_rate_hz: runner.sim.tick_rate_hz,
        fps: runner.fps_ema,
        sim_tick_ms: runner.last_sim_tick_ms,
        body_count: runner.sim.player_count(),
        paused: false,
        ui_captures_input: hud_capture.any() || runner.external_ui_capture,
        camera_distance,
        camera_yaw_deg,
        seed: runner.sim.room_seed,
        state_hash: runner.sim.state_hash_hex(),
        scene_mode: AppSceneMode::Arena,
        camera_mode: runner.camera_mode,
        room_id: runner.room_id.clone(),
        signaling_url: runner.signaling_url.clone(),
        net_state: runner.net_state(),
        net_error,
        local_player_id: runner.local_player_id,
        host_player_id,
        is_host,
        peer_count,
        sync_ok: runner.sync_ok,
        players,
    };

    hud_state.snapshot = snapshot.clone();
    bridge.publish_snapshot(snapshot);
}

fn update_arena_window_title(
    time: Res<Time>,
    runner: Res<ArenaRunner>,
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
        let peers = runner.net.as_ref().map(NetRoomClient::peer_count).unwrap_or(0);
        window.title = format!(
            "{} [{} | {:.0} FPS | {} | Room: {} | Peers: {} | {}] — WASD | Space: Cam",
            meta.base_title,
            meta.backend_label,
            runner.fps_ema,
            runner.net_state().label(),
            runner.room_id,
            peers,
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
