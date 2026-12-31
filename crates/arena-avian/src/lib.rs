//! Headless deterministic Bevy ECS + Avian 3D arena simulation (Phase 1.6).
//!
//! This crate owns the Avian 3D physics world, player unit components, deterministic
//! spawn layout, movement and RTS move-order execution, projection to
//! `sr2_protocol::ArenaSnapshot`, and canonical state hashing.
//!
//! Isolation guarantees:
//! - No rendering (`bevy_render`), `winit`, Lightyear, Matchbox, or Rapier3D in normal dependencies.
//! - Uses `avian3d` with `enhanced-determinism`, `3d`, `parry-f32`, `serialize` (no `parallel`).
//! - Uses `libm` math and sorted `PlayerId` iteration so ECS entity allocation order never affects state.

use std::collections::BTreeMap;
use std::f32::consts::{PI, TAU};
use std::fmt::Write as _;

pub mod checkpoint;
pub mod journal;
pub use checkpoint::{
    ArenaWorldCheckpoint, CheckpointPlayerState, apply_roster_changes_to_checkpoint,
    capture_world_checkpoint, compute_dynamic_join_spawn_pose, pick_unused_color_index,
    player_unit_bundle_from_checkpoint, restore_world_from_checkpoint,
};
pub use journal::{
    ArenaJournalReplayResult, ArenaJournalSpec, ArenaJournalTickDigest, EXTRA_UNIT_ID_BASE,
    ExtraUnitOwner, compute_extra_unit_poses, replay_arena_journal,
};

use avian3d::prelude::*;
pub use avian3d::prelude::{
    AngularVelocity, LinearVelocity, Physics, PhysicsTime, Position, RigidBody, Rotation,
    SubstepCount,
};
use bevy_app::prelude::*;
use bevy_ecs::prelude::*;
use bevy_math::{Quat, Vec3};
use bevy_reflect::Reflect;
use bevy_time::{Fixed, Time, TimePlugin};
use bevy_transform::TransformPlugin;
use rand_chacha::{
    ChaCha8Rng,
    rand_core::{Rng, SeedableRng},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sr2_protocol::{
    ArenaSnapshot, MoveInput, OneShotOrderKind, PLAYER_COLOR_PALETTE, PlayerCubeState, PlayerId,
    TickInput, TickOrder, dequantize_aim_yaw, fnv1a_64,
};

/// Half-extent of the square test arena in meters (`48 x 48` m total).
pub const ARENA_HALF_EXTENT: f32 = 24.0;
/// Radius of the Phase 2.2.1 dynamic Avian robot sphere collider (m), center at `y = 0.60 m`.
pub const ROBOT_SPHERE_RADIUS: f32 = 0.60;
/// Compatibility alias for legacy callers (matches [`ROBOT_SPHERE_RADIUS`]).
pub const PLAYER_CUBE_HALF_EXTENT: f32 = ROBOT_SPHERE_RADIUS;
/// Maximum forward linear speed of a robot chassis (m/s).
pub const PLAYER_MOVE_SPEED: f32 = 9.5;
/// Maximum reverse linear speed of a robot chassis (m/s).
pub const ROBOT_MAX_REVERSE_SPEED: f32 = 5.5;
/// Linear acceleration scale reference (m/s^2).
pub const PLAYER_ACCEL: f32 = 42.0;
/// Maximum chassis yaw angular speed (rad/s).
pub const PLAYER_TURN_SPEED: f32 = 2.6;
/// Maximum independent horizontal upper-body/hull rotation speed (rad/s).
pub const ROBOT_BODY_TURN_SPEED: f32 = 4.8;
/// Yaw alignment speed reference (rad/s).
pub const PLAYER_AUTO_ALIGN_SPEED: f32 = 10.0;
/// Stopping distance threshold for RTS click-to-move orders (m).
pub const MOVE_TARGET_ARRIVAL_RADIUS: f32 = 0.35;

/// Physical parameters for the Phase 2.2.1 spherical robot chassis (Task 2.2.1).
#[derive(Component, Clone, Copy, Debug, PartialEq, Reflect, Serialize, Deserialize)]
pub struct RobotChassisParams {
    /// Dynamic Avian sphere collider radius (m) and resting center height.
    pub radius: f32,
    /// Chassis mass (kg).
    pub mass: f32,
    /// Principal Y-axis rotational inertia (kg*m^2).
    pub yaw_inertia: f32,
    /// Low restitution for deterministic sphere-sphere and wall contacts.
    pub restitution: f32,
    /// Maximum forward speed along chassis heading (m/s).
    pub max_forward_speed: f32,
    /// Maximum reverse speed along chassis heading (m/s).
    pub max_reverse_speed: f32,
    /// Bounded longitudinal drive thrust force (N).
    pub drive_force: f32,
    /// Bounded longitudinal braking force (N).
    pub brake_force: f32,
    /// Bounded lateral grip force resisting side slip while preserving collision impulses (N).
    pub lateral_grip_force: f32,
    /// Maximum chassis angular speed around Y (rad/s).
    pub max_yaw_speed: f32,
    /// Bounded yaw steering torque around Y (N*m).
    pub yaw_torque: f32,
    /// Bounded yaw braking torque around Y (N*m).
    pub yaw_brake_torque: f32,
    /// Maximum independent horizontal upper-body rotation speed (rad/s).
    pub body_turn_speed: f32,
}

impl Default for RobotChassisParams {
    fn default() -> Self {
        Self {
            radius: ROBOT_SPHERE_RADIUS,
            mass: 100.0,
            yaw_inertia: 36.0,
            restitution: 0.12,
            max_forward_speed: PLAYER_MOVE_SPEED,
            max_reverse_speed: ROBOT_MAX_REVERSE_SPEED,
            drive_force: 4200.0,
            brake_force: 5200.0,
            lateral_grip_force: 5600.0,
            max_yaw_speed: PLAYER_TURN_SPEED,
            yaw_torque: 620.0,
            yaw_brake_torque: 720.0,
            body_turn_speed: ROBOT_BODY_TURN_SPEED,
        }
    }
}

/// Deterministic Y-axis quaternion for heading `yaw` (radians, `0` faces `-Z`, `+PI/2` faces `-X`).
pub fn quat_from_yaw(yaw: f32) -> Quat {
    let half = wrap_angle(yaw) * 0.5;
    let sy = libm::sinf(half);
    let cy = libm::cosf(half);
    Quat::from_xyzw(0.0, sy, 0.0, cy).normalize()
}

/// Extracts horizontal chassis heading `yaw` in `(-PI, PI]` from physical Avian [`Rotation`].
pub fn heading_yaw_from_rotation(rot: &Rotation) -> f32 {
    let nose = rot.0 * Vec3::NEG_Z;
    let len_sq = nose.x * nose.x + nose.z * nose.z;
    if len_sq > 1e-10 {
        let yaw = wrap_angle(libm::atan2f(-nose.x, -nose.z));
        if yaw == 0.0 { 0.0 } else { yaw }
    } else {
        0.0
    }
}

/// Static arena configuration shared by all peers in a match.
#[derive(Resource, Clone, Copy, Debug, PartialEq, Reflect, Serialize, Deserialize)]
pub struct ArenaAvianConfig {
    pub tick_rate_hz: u32,
    pub room_seed: u64,
    pub arena_half_extent: f32,
}

impl ArenaAvianConfig {
    pub fn new(tick_rate_hz: u32, room_seed: u64) -> Self {
        Self {
            tick_rate_hz: tick_rate_hz.clamp(1, 240),
            room_seed,
            arena_half_extent: ARENA_HALF_EXTENT,
        }
    }

    pub fn for_room(tick_rate_hz: u32, room_id: &str) -> Self {
        Self::new(tick_rate_hz, fnv1a_64(room_id.as_bytes()))
    }
}

impl Default for ArenaAvianConfig {
    fn default() -> Self {
        Self::new(15, fnv1a_64(b"arena-1"))
    }
}

/// Simulation tick label currently executing in `FixedUpdate` / `FixedPostUpdate`.
///
/// In standalone headless mode this increments once per fixed step. Under Lightyear,
/// the networking layer sets it from `LocalTimeline` (or the strict Lockstep step counter)
/// before [`ArenaAvianSystems::StepUnits`].
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq, Reflect, Serialize, Deserialize)]
pub struct ArenaStepTick(pub u64);

/// Explicit execution gate used by strict Lockstep mode to guarantee that neither unit
/// stepping nor Avian collision recording runs unless every player's actual tick input
/// has been admitted for the current tick.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq, Reflect, Serialize, Deserialize)]
pub struct LockstepTickGate {
    pub enabled: bool,
    pub allow_sim_step: bool,
}

impl LockstepTickGate {
    pub fn should_step(&self) -> bool {
        !self.enabled || self.allow_sim_step
    }
}

/// Real internal execution counters incremented strictly inside `FixedUpdate` / `FixedPostUpdate`
/// when simulation and Avian physics systems actually execute (never assigned from external tick labels).
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq, Reflect, Serialize, Deserialize)]
pub struct ArenaSimStepCounters {
    /// Actual number of fixed ticks where [`step_arena_units`] executed with `dt > 0`.
    pub unit_steps: u64,
    /// Actual number of fixed ticks where `FixedPostUpdate` completed after Avian
    /// `PhysicsSystems::StepSimulation` with `LockstepTickGate` open and `Time<Physics>` unpaused.
    pub physics_steps: u64,
}

/// Returns the active Avian 3D physics [`SubstepCount`] per fixed simulation tick.
pub fn physics_substep_count(world: &World) -> u32 {
    world
        .get_resource::<SubstepCount>()
        .map_or(1, |s| s.0)
}

/// Pauses or unpauses Avian 3D's `Time<Physics>` clock (used by strict Lockstep during pauses).
pub fn set_physics_paused(world: &mut World, paused: bool) {
    if let Some(mut physics_time) = world.get_resource_mut::<Time<Physics>>() {
        if paused {
            physics_time.pause();
        } else {
            physics_time.unpause();
        }
    }
}

/// Marker component for the static arena floor.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq, Reflect, Serialize, Deserialize)]
pub struct ArenaFloorMarker;

/// Marker component for the four static arena perimeter walls.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq, Reflect, Serialize, Deserialize)]
pub struct ArenaWallMarker;

/// Stable gameplay identity of a player cube in the Avian 3D world.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq, Reflect, Serialize, Deserialize)]
pub struct PlayerUnit {
    pub id: PlayerId,
    pub slot: u8,
    pub color_index: u8,
}

/// One-shot RTS move order convenience struct (maps directly to [`TickOrder::move_primary`]).
#[derive(Clone, Copy, Debug, PartialEq, Reflect, Serialize, Deserialize)]
pub struct PendingMoveOrder {
    pub id: u64,
    pub target: [f32; 2],
}

impl From<PendingMoveOrder> for TickOrder {
    fn from(value: PendingMoveOrder) -> Self {
        TickOrder::move_primary(value.id, value.target)
    }
}

/// Per-tick input consumed by [`step_arena_units`] in `FixedUpdate`.
///
/// Network layers (e.g. Lightyear) copy the active tick's resolved [`TickInput`] into
/// this component before [`ArenaAvianSystems::StepUnits`].
#[derive(Component, Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ArenaUnitInput {
    pub tick_input: TickInput,
}

impl ArenaUnitInput {
    pub fn from_tick_input(tick_input: TickInput) -> Self {
        Self { tick_input }
    }

    pub fn from_held_and_order(held: MoveInput, order: Option<PendingMoveOrder>) -> Self {
        Self {
            tick_input: TickInput {
                held: held.clamped(),
                orders: order.into_iter().map(TickOrder::from).collect(),
            },
        }
    }
}

/// Number of recent applied order IDs retained in [`UnitControlState`] for rollback-safe deduplication.
pub const RECENT_ORDER_ID_RING_CAP: usize = 16;

/// Authoritative per-unit control, upper-body aim, and navigation state (eligible for Lightyear rollback history).
#[derive(Component, Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnitControlState {
    pub input: MoveInput,
    /// Chassis horizontal heading synced from physical Avian [`Rotation`].
    pub yaw: f32,
    /// Independent horizontal world-space yaw of the upper robot body/hull (rad, `(-PI, PI]`).
    pub body_yaw: f32,
    /// Desired horizontal world-space aim yaw for the upper robot body/hull (rad, `(-PI, PI]`).
    pub aim_target_yaw: f32,
    pub move_target: Option<[f32; 2]>,
    pub last_applied_order_id: Option<u64>,
    pub recent_order_ids: [u64; RECENT_ORDER_ID_RING_CAP],
    pub recent_order_len: u8,
    pub recent_order_cursor: u8,
}

impl Default for UnitControlState {
    fn default() -> Self {
        Self {
            input: MoveInput::default(),
            yaw: 0.0,
            body_yaw: 0.0,
            aim_target_yaw: 0.0,
            move_target: None,
            last_applied_order_id: None,
            recent_order_ids: [0; RECENT_ORDER_ID_RING_CAP],
            recent_order_len: 0,
            recent_order_cursor: 0,
        }
    }
}

impl UnitControlState {
    pub fn has_applied_order(&self, id: u64) -> bool {
        let len = usize::from(self.recent_order_len).min(RECENT_ORDER_ID_RING_CAP);
        self.recent_order_ids[..len].contains(&id)
    }

    pub fn record_applied_order(&mut self, id: u64) {
        self.last_applied_order_id = Some(id);
        let idx = usize::from(self.recent_order_cursor) % RECENT_ORDER_ID_RING_CAP;
        self.recent_order_ids[idx] = id;
        self.recent_order_cursor = ((idx + 1) % RECENT_ORDER_ID_RING_CAP) as u8;
        if usize::from(self.recent_order_len) < RECENT_ORDER_ID_RING_CAP {
            self.recent_order_len += 1;
        }
    }

    /// Returns retained applied order IDs in chronological oldest-to-newest order.
    pub fn ordered_recent_order_ids(&self) -> Vec<u64> {
        let len = usize::from(self.recent_order_len).min(RECENT_ORDER_ID_RING_CAP);
        if len == 0 {
            return Vec::new();
        }
        let cursor = usize::from(self.recent_order_cursor) % RECENT_ORDER_ID_RING_CAP;
        let start = if len < RECENT_ORDER_ID_RING_CAP {
            0
        } else {
            cursor
        };
        let mut out = Vec::with_capacity(len);
        for offset in 0..len {
            out.push(self.recent_order_ids[(start + offset) % RECENT_ORDER_ID_RING_CAP]);
        }
        out
    }
}

/// Record emitted whenever a one-shot RTS order is applied on a simulation tick.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppliedOrderRecord {
    pub tick: u64,
    pub player: PlayerId,
    pub order_id: u64,
    pub kind: OneShotOrderKind,
}

/// Queue of order applications observed during `FixedUpdate`.
///
/// Consumers (such as `LightyearAvianSession`) drain this log and gate external
/// `GameEvent::OrderApplied` publication on confirmation so speculative replays
/// never publish premature or duplicate final events.
#[derive(Resource, Clone, Debug, Default)]
pub struct AppliedOrderLog {
    pub records: Vec<AppliedOrderRecord>,
}

impl AppliedOrderLog {
    pub fn drain_all(&mut self) -> Vec<AppliedOrderRecord> {
        std::mem::take(&mut self.records)
    }
}

/// Observable Avian 3D physical contact statistics between player cubes.
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArenaCollisionStats {
    /// Number of fixed ticks where at least one active player-vs-player contact occurred.
    pub unit_contact_ticks: u64,
    /// Total player-pair contact observations across fixed ticks.
    pub unit_contact_events: u64,
    /// Most recent tick on which two player cubes collided.
    pub last_contact_tick: Option<u64>,
    /// Bounded recent sample of `(tick, player_a, player_b)` contacts (`player_a < player_b`).
    pub recent_contacts: Vec<(u64, PlayerId, PlayerId)>,
}

/// Deterministic spawn pose computed for a single player slot.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpawnPose {
    pub id: PlayerId,
    pub slot: u8,
    pub color_index: u8,
    pub position: [f32; 3],
    pub yaw: f32,
}

/// System sets for [`ArenaAvianPlugin`].
#[derive(SystemSet, Debug, Hash, PartialEq, Eq, Clone, Copy)]
pub enum ArenaAvianSystems {
    /// Network or local harness copies tick inputs into [`ArenaUnitInput`].
    ApplyInputs,
    /// Deterministic unit control, RTS navigation, and horizontal velocity stepping.
    StepUnits,
    /// Records active Avian player-vs-player physical contacts after physics stepping.
    RecordCollisions,
}

/// Headless Bevy ECS + Avian 3D arena plugin.
#[derive(Clone, Copy, Debug)]
pub struct ArenaAvianPlugin {
    /// Install Avian `PhysicsPlugins` (with transform/interpolation/island plugins disabled).
    pub install_physics: bool,
    /// Advance `ArenaStepTick` automatically each `FixedUpdate` (enable standalone, disable under Lightyear).
    pub auto_advance_tick: bool,
}

impl ArenaAvianPlugin {
    /// Standalone headless configuration for unit tests and local Avian verification.
    pub const fn standalone() -> Self {
        Self {
            install_physics: true,
            auto_advance_tick: true,
        }
    }

    /// Configuration embedded inside `LightyearAvianSession`, where Lightyear drives
    /// `LocalTimeline` ticks and installs `LightyearAvianPlugin` before `PhysicsPlugins`.
    pub const fn for_lightyear() -> Self {
        Self {
            install_physics: true,
            auto_advance_tick: false,
        }
    }
}

impl Default for ArenaAvianPlugin {
    fn default() -> Self {
        Self::standalone()
    }
}

impl Plugin for ArenaAvianPlugin {
    fn build(&self, app: &mut App) {
        if !app.is_plugin_added::<TaskPoolPlugin>() {
            app.add_plugins(TaskPoolPlugin::default());
        }
        if !app.is_plugin_added::<TimePlugin>() {
            app.add_plugins(TimePlugin);
        }
        if !app.is_plugin_added::<TransformPlugin>() {
            app.add_plugins(TransformPlugin);
        }

        app.init_resource::<ArenaAvianConfig>();
        app.init_resource::<ArenaStepTick>();
        app.init_resource::<LockstepTickGate>();
        app.init_resource::<ArenaSimStepCounters>();
        app.init_resource::<AppliedOrderLog>();
        app.init_resource::<ArenaCollisionStats>();

        if self.install_physics {
            app.add_plugins(
                PhysicsPlugins::default()
                    .build()
                    // Position/Rotation are canonical; disable Avian transform/interpolation sync
                    // and island sleeping to preserve deterministic rollback parity with Lightyear.
                    .disable::<PhysicsTransformPlugin>()
                    .disable::<PhysicsInterpolationPlugin>()
                    .disable::<IslandPlugin>()
                    .disable::<IslandSleepingPlugin>(),
            );
            // Because PhysicsTransformPlugin is disabled, Avian's ColliderOf::on_insert still
            // requires Transform/GlobalTransform to attach colliders to their RigidBody.
            app.try_register_required_components::<ColliderMarker, bevy_transform::components::Transform>()
                .ok();
            // Disable solver warm-starting and narrow-phase contact matching/recycling so Avian
            // physics stepping is strictly Markovian with respect to canonical
            // `(Position, Rotation, LinearVelocity, AngularVelocity)` and never retains hidden
            // cross-tick contact impulses or recycled manifolds across checkpoint restores,
            // late-join catch-up replays, or rollbacks (Task 1.6.3 / 1.6.4).
            app.insert_resource(avian3d::dynamics::solver::SolverConfig {
                warm_start_coefficient: 0.0,
                ..Default::default()
            });
            app.insert_resource(avian3d::collision::narrow_phase::NarrowPhaseConfig {
                match_contacts: false,
                recycle_distance: 0.0,
                ..Default::default()
            });
            // Canonicalize sphere-sphere contact normals/anchors by stable PlayerId inside
            // PhysicsSchedule right after Avian narrow phase so rotated spheres never inherit
            // entity-index-dependent `rot1 * (rot1^-1 * n)` 1-ULP rounding noise.
            app.add_systems(
                PhysicsSchedule,
                canonicalize_robot_sphere_contacts.in_set(NarrowPhaseSystems::Last),
            );
        }

        app.configure_sets(
            FixedUpdate,
            (ArenaAvianSystems::ApplyInputs, ArenaAvianSystems::StepUnits).chain(),
        );
        app.configure_sets(
            FixedPostUpdate,
            ArenaAvianSystems::RecordCollisions.after(PhysicsSystems::StepSimulation),
        );

        if self.auto_advance_tick {
            app.add_systems(
                FixedUpdate,
                advance_standalone_tick.before(ArenaAvianSystems::ApplyInputs),
            );
        }

        app.add_systems(
            FixedUpdate,
            step_arena_units.in_set(ArenaAvianSystems::StepUnits),
        );
        app.add_systems(
            FixedPostUpdate,
            (sync_physical_heading, record_unit_collisions)
                .chain()
                .in_set(ArenaAvianSystems::RecordCollisions),
        );
    }
}

fn advance_standalone_tick(mut step_tick: ResMut<ArenaStepTick>) {
    step_tick.0 += 1;
}

/// Normalizes an angle in radians to `(-PI, PI]`.
pub fn wrap_angle(mut angle: f32) -> f32 {
    while angle > PI {
        angle -= TAU;
    }
    while angle <= -PI {
        angle += TAU;
    }
    angle
}

fn step_angle_toward(current: f32, target: f32, max_delta: f32) -> f32 {
    let diff = wrap_angle(target - current);
    if diff.abs() <= max_delta {
        wrap_angle(target)
    } else {
        wrap_angle(current + diff.signum() * max_delta)
    }
}

/// Computes deterministic non-overlapping spawn poses in ascending `PlayerId` order.
///
/// The layout is independent of input slice ordering, avoids spawning two players
/// within `3.5 m` of each other, and keeps initial spawns at least `2.5 m` away from
/// the contract `SESSION-02` target `[8.0, -6.0]` so stationary units never start on it.
pub fn compute_spawn_poses(
    room_seed: u64,
    arena_half_extent: f32,
    player_ids: &[PlayerId],
) -> Vec<SpawnPose> {
    let mut sorted_ids = player_ids.to_vec();
    sorted_ids.sort_unstable();
    sorted_ids.dedup();

    let spawn_span = (arena_half_extent - 5.0).max(4.0);
    let min_dist_sq = 3.5 * 3.5;
    let contract_target = [8.0f32, -6.0f32];
    let contract_clearance_sq = 2.5 * 2.5;

    let mut poses: Vec<SpawnPose> = Vec::with_capacity(sorted_ids.len());
    for (slot_idx, id) in sorted_ids.into_iter().enumerate() {
        let seed = room_seed.wrapping_add(id.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut rng = ChaCha8Rng::seed_from_u64(seed);

        let mut best = (0.0f32, 0.0f32);
        for _ in 0..32 {
            let rx = ((rng.next_u32() % 2001) as i32 - 1000) as f32 / 1000.0;
            let rz = ((rng.next_u32() % 2001) as i32 - 1000) as f32 / 1000.0;
            let x = rx * spawn_span;
            let z = rz * spawn_span;
            best = (x, z);

            let too_close_to_player = poses.iter().any(|p| {
                let dx = p.position[0] - x;
                let dz = p.position[2] - z;
                dx * dx + dz * dz < min_dist_sq
            });
            let c_dx = x - contract_target[0];
            let c_dz = z - contract_target[1];
            let too_close_to_contract_target = c_dx * c_dx + c_dz * c_dz < contract_clearance_sq;

            if !too_close_to_player && !too_close_to_contract_target {
                break;
            }
        }

        let yaw = if best.0 * best.0 + best.1 * best.1 > 0.25 {
            libm::atan2f(best.0, best.1)
        } else {
            0.0
        };

        let slot = u8::try_from(slot_idx).expect("arena supports up to 256 deterministic slots");
        let color_index = (slot_idx % PLAYER_COLOR_PALETTE.len()) as u8;
        poses.push(SpawnPose {
            id,
            slot,
            color_index,
            position: [best.0, PLAYER_CUBE_HALF_EXTENT, best.1],
            yaw: wrap_angle(yaw),
        });
    }
    poses
}

/// Spawns the static Avian 3D floor and four perimeter boundary walls.
pub fn spawn_arena_static_geometry(commands: &mut Commands, arena_half_extent: f32) {
    let floor_span = arena_half_extent * 2.0 + 4.0;
    let wall_thickness = 1.0;
    let wall_height = 4.0;
    let wall_length = arena_half_extent * 2.0 + wall_thickness * 2.0;
    let wall_offset = arena_half_extent + wall_thickness * 0.5;
    let wall_y = wall_height * 0.5;

    let zero_friction = Friction::new(0.0).with_combine_rule(CoefficientCombine::Min);

    // Static floor with top surface at y = 0.0.
    let floor_pos = Vec3::new(0.0, -0.5, 0.0);
    commands.spawn((
        ArenaFloorMarker,
        RigidBody::Static,
        Collider::cuboid(floor_span, 1.0, floor_span),
        Position(floor_pos),
        Rotation::default(),
        bevy_transform::components::Transform::from_translation(floor_pos),
        zero_friction,
    ));

    // Four perimeter walls bounding [-arena_half_extent, +arena_half_extent] on X and Z.
    let walls = [
        (
            Vec3::new(wall_offset, wall_y, 0.0),
            Collider::cuboid(wall_thickness, wall_height, wall_length),
        ),
        (
            Vec3::new(-wall_offset, wall_y, 0.0),
            Collider::cuboid(wall_thickness, wall_height, wall_length),
        ),
        (
            Vec3::new(0.0, wall_y, wall_offset),
            Collider::cuboid(wall_length, wall_height, wall_thickness),
        ),
        (
            Vec3::new(0.0, wall_y, -wall_offset),
            Collider::cuboid(wall_length, wall_height, wall_thickness),
        ),
    ];

    for (pos, collider) in walls {
        commands.spawn((
            ArenaWallMarker,
            RigidBody::Static,
            collider,
            Position(pos),
            Rotation::default(),
            bevy_transform::components::Transform::from_translation(pos),
            zero_friction,
        ));
    }
}

/// Shared single factory constructing a complete Phase 2.2.1 spherical-chassis robot entity
/// for initial spawn, late join, and checkpoint restoration.
pub(crate) fn build_robot_unit_bundle(
    unit: PlayerUnit,
    control: UnitControlState,
    pos_vec: Vec3,
    rot: Rotation,
    lin_vel: LinearVelocity,
    ang_vel: AngularVelocity,
    params: RobotChassisParams,
) -> impl Bundle {
    let fixed_pos = Vec3::new(pos_vec.x, params.radius, pos_vec.z);
    let inertia_vec = Vec3::splat(params.yaw_inertia);
    (
        (unit, params, control, ArenaUnitInput::default()),
        (
            RigidBody::Dynamic,
            Collider::sphere(params.radius),
            Mass(params.mass),
            AngularInertia::new(inertia_vec),
            ComputedMass::new(params.mass),
            ComputedAngularInertia::new(inertia_vec),
            Position(fixed_pos),
            rot,
            bevy_transform::components::Transform::from_translation(fixed_pos).with_rotation(rot.0),
            lin_vel,
            ang_vel,
        ),
        (
            LockedAxes::new()
                .lock_translation_y()
                .lock_rotation_x()
                .lock_rotation_z(),
            Friction::new(0.0).with_combine_rule(CoefficientCombine::Min),
            Restitution::new(params.restitution).with_combine_rule(CoefficientCombine::Max),
            LinearDamping(0.0),
            AngularDamping(0.0),
        ),
    )
}

/// Returns the Avian 3D dynamic robot bundle + SR2 unit components for a spawned player.
pub fn player_unit_bundle(pose: &SpawnPose) -> impl Bundle {
    let params = RobotChassisParams::default();
    let yaw = wrap_angle(pose.yaw);
    let rot = Rotation(quat_from_yaw(yaw));
    build_robot_unit_bundle(
        PlayerUnit {
            id: pose.id,
            slot: pose.slot,
            color_index: pose.color_index,
        },
        UnitControlState {
            yaw,
            body_yaw: yaw,
            aim_target_yaw: yaw,
            ..UnitControlState::default()
        },
        Vec3::from_array(pose.position),
        rot,
        LinearVelocity::ZERO,
        AngularVelocity::ZERO,
        params,
    )
}

/// Shared normalized chassis drive command produced identically by Pilot input and `MoveTo` autopilot.
#[derive(Clone, Copy, Debug, Default)]
struct ChassisDriveCommand {
    /// Longitudinal throttle in `[-1.0, 1.0]` along chassis forward (`+1` forward, `-1` reverse, `0` brake).
    throttle: f32,
    /// Yaw steering in `[-1.0, 1.0]` around Y (`+1` left/CCW, `-1` right/CW, `0` angular brake).
    steer: f32,
}

/// Shared bounded-force / bounded-torque drive controller applied through Avian `Forces`.
/// Never overwrites `Position`, `Rotation`, `LinearVelocity`, or `AngularVelocity`.
fn apply_shared_chassis_drive(
    forces: &mut impl WriteRigidBodyForces,
    params: &RobotChassisParams,
    fwd: Vec3,
    right: Vec3,
    cmd: ChassisDriveCommand,
    dt: f32,
) {
    let lin_vel = forces.linear_velocity();
    let ang_vel_y = forces.angular_velocity().y;

    let v_fwd = lin_vel.x * fwd.x + lin_vel.z * fwd.z;
    let v_lat = lin_vel.x * right.x + lin_vel.z * right.z;

    let throttle = cmd.throttle.clamp(-1.0, 1.0);
    let steer = cmd.steer.clamp(-1.0, 1.0);

    let v_target = if throttle > 0.0 {
        throttle * params.max_forward_speed
    } else if throttle < 0.0 {
        throttle * params.max_reverse_speed
    } else {
        0.0
    };

    let f_needed = params.mass * (v_target - v_fwd) / dt;
    let braking_lon = throttle.abs() <= 1e-5 || (throttle * v_fwd < 0.0);
    let lon_limit = if braking_lon {
        params.brake_force
    } else {
        params.drive_force
    };
    let f_fwd = f_needed.clamp(-lon_limit, lon_limit);

    // Bounded lateral grip arrests sideways drift while preserving collision impulse response.
    let f_lat = (params.mass * (-v_lat) / dt)
        .clamp(-params.lateral_grip_force, params.lateral_grip_force);

    let world_force = fwd * f_fwd + right * f_lat;
    if world_force.length_squared() > 1e-12 {
        forces.apply_force(Vec3::new(world_force.x, 0.0, world_force.z));
    }

    // Bounded yaw torque accelerates/brakes physical rotation around Y (preserving sign on reverse).
    let omega_target = steer * params.max_yaw_speed;
    let tau_needed = params.yaw_inertia * (omega_target - ang_vel_y) / dt;
    let braking_ang = steer.abs() <= 1e-5 || (steer * ang_vel_y < 0.0);
    let ang_limit = if braking_ang {
        params.yaw_brake_torque
    } else {
        params.yaw_torque
    };
    let tau_y = tau_needed.clamp(-ang_limit, ang_limit);
    if tau_y.abs() > 1e-9 {
        forces.apply_torque(Vec3::new(0.0, tau_y, 0.0));
    }
}

/// Computes a [`ChassisDriveCommand`] for RTS `MoveTo` navigation using the shared physical chassis drive.
fn compute_move_to_drive(
    pos: Vec3,
    yaw: f32,
    ang_vel_y: f32,
    target: [f32; 2],
    params: &RobotChassisParams,
) -> (ChassisDriveCommand, bool) {
    let dx = target[0] - pos.x;
    let dz = target[1] - pos.z;
    let dist = libm::sqrtf(dx * dx + dz * dz);
    if dist <= MOVE_TARGET_ARRIVAL_RADIUS {
        return (ChassisDriveCommand::default(), true);
    }

    let desired_yaw = libm::atan2f(-dx, -dz);
    let err = wrap_angle(desired_yaw - yaw);

    // PD steering damps angular rate before reaching target heading to prevent wobble.
    let predicted_err = err - ang_vel_y * 0.14;
    let steer = (predicted_err / 0.42).clamp(-1.0, 1.0);

    // Pivot in place when facing strongly away; smoothly ramp throttle with alignment and braking distance.
    let align = if err.abs() > 1.25 {
        0.0
    } else {
        libm::cosf(err).max(0.0)
    };
    let decel_margin = (params.brake_force / params.mass) * 0.55;
    let v_approach = libm::sqrtf(2.0 * decel_margin * dist);
    let speed_ratio = (v_approach / params.max_forward_speed).clamp(0.08, 1.0);
    let throttle = (align * speed_ratio).clamp(0.0, 1.0);

    (ChassisDriveCommand { throttle, steer }, false)
}

/// Deterministic fixed-tick robot steering, RTS order application, bounded Avian forces/torques,
/// and independent horizontal upper-body aiming.
#[allow(clippy::too_many_arguments)]
pub fn step_arena_units(
    config: Res<ArenaAvianConfig>,
    step_tick: Res<ArenaStepTick>,
    gate: Res<LockstepTickGate>,
    fixed_time: Res<Time<Fixed>>,
    mut sim_counters: ResMut<ArenaSimStepCounters>,
    mut order_log: ResMut<AppliedOrderLog>,
    mut units: Query<(
        Entity,
        &PlayerUnit,
        &RobotChassisParams,
        Option<&ExtraUnitOwner>,
        &ArenaUnitInput,
        &mut UnitControlState,
        Forces,
    )>,
) {
    if !gate.should_step() {
        return;
    }
    let dt = fixed_time.delta_secs();
    if dt <= 0.0 {
        return;
    }
    sim_counters.unit_steps += 1;

    let target_limit = config.arena_half_extent - ROBOT_SPHERE_RADIUS - 0.25;

    // Collect and sort by PlayerId so ECS entity allocation order never affects order logs or math.
    let mut ordered_entities: Vec<(PlayerId, Entity)> = units
        .iter()
        .map(|(entity, unit, ..)| (unit.id, entity))
        .collect();
    ordered_entities.sort_unstable_by_key(|(id, _)| *id);

    for (_player_id, entity) in ordered_entities {
        let Ok((_, unit, params, extra_owner, unit_input, mut control, mut forces)) =
            units.get_mut(entity)
        else {
            continue;
        };

        // 1. Canonicalize & apply one-shot RTS orders in ascending order.id order.
        let (canonical_input, _overflow) = unit_input.tick_input.clone().into_bounded();
        for order in &canonical_input.orders {
            if !order.targets_unit(unit.id) || control.has_applied_order(order.id) {
                continue;
            }
            match order.kind {
                OneShotOrderKind::Move { target } => {
                    let clamped_target = [
                        target[0].clamp(-target_limit, target_limit),
                        target[1].clamp(-target_limit, target_limit),
                    ];
                    control.move_target = Some(clamped_target);
                    control.record_applied_order(order.id);
                    if extra_owner.is_none() {
                        order_log.records.push(AppliedOrderRecord {
                            tick: step_tick.0,
                            player: unit.id,
                            order_id: order.id,
                            kind: OneShotOrderKind::Move {
                                target: clamped_target,
                            },
                        });
                    }
                }
                OneShotOrderKind::Cancel => {
                    control.move_target = None;
                    control.record_applied_order(order.id);
                    if extra_owner.is_none() {
                        order_log.records.push(AppliedOrderRecord {
                            tick: step_tick.0,
                            player: unit.id,
                            order_id: order.id,
                            kind: OneShotOrderKind::Cancel,
                        });
                    }
                }
            }
        }

        // 2. Apply held input. Manual throttle/turn cancels MoveTo; horizontal aiming alone preserves MoveTo.
        let input = canonical_input.held.clamped();
        control.input = input;
        let has_manual_drive = input.has_manual_drive();
        if has_manual_drive {
            control.move_target = None;
        }

        // 3. Independent horizontal upper-body aiming along shortest arc with bounded angular speed.
        if let Some(q) = input.aim_yaw_q {
            control.aim_target_yaw = dequantize_aim_yaw(q);
        }
        control.body_yaw = step_angle_toward(
            control.body_yaw,
            control.aim_target_yaw,
            params.body_turn_speed * dt,
        );

        // 4. Derive current chassis heading strictly from physical Avian Rotation.
        let pos = forces.position();
        let rot = forces.rotation();
        let yaw = heading_yaw_from_rotation(&Rotation(rot));
        control.yaw = yaw;

        let nose = rot * Vec3::NEG_Z;
        let nose_len = libm::sqrtf(nose.x * nose.x + nose.z * nose.z);
        let fwd = if nose_len > 1e-6 {
            Vec3::new(nose.x / nose_len, 0.0, nose.z / nose_len)
        } else {
            Vec3::NEG_Z
        };
        let right = Vec3::new(-fwd.z, 0.0, fwd.x);

        // 5. Apply bounded forces & yaw torque via Avian Forces (never overwrite velocities/poses).
        if has_manual_drive && input.world_relative {
            // Preserved world-relative harness drive (still via bounded forces & physical torque).
            let mut dx = input.strafe as f32;
            let mut dz = -(input.forward as f32);
            let len = libm::sqrtf(dx * dx + dz * dz);
            let lin_vel = forces.linear_velocity();
            let ang_vel_y = forces.angular_velocity().y;
            if len > 1e-4 {
                dx /= len;
                dz /= len;
                let desired_vx = dx * params.max_forward_speed;
                let desired_vz = dz * params.max_forward_speed;
                let fx = params.mass * (desired_vx - lin_vel.x) / dt;
                let fz = params.mass * (desired_vz - lin_vel.z) / dt;
                let f_len = libm::sqrtf(fx * fx + fz * fz);
                let (afx, afz) = if f_len > params.drive_force && f_len > 1e-6 {
                    let s = params.drive_force / f_len;
                    (fx * s, fz * s)
                } else {
                    (fx, fz)
                };
                forces.apply_force(Vec3::new(afx, 0.0, afz));

                let target_yaw = libm::atan2f(-dx, -dz);
                let err = wrap_angle(target_yaw - yaw);
                let steer = ((err - ang_vel_y * 0.14) / 0.42).clamp(-1.0, 1.0);
                let omega_target = steer * params.max_yaw_speed;
                let tau_y = (params.yaw_inertia * (omega_target - ang_vel_y) / dt)
                    .clamp(-params.yaw_torque, params.yaw_torque);
                if tau_y.abs() > 1e-9 {
                    forces.apply_torque(Vec3::new(0.0, tau_y, 0.0));
                }
            } else {
                apply_shared_chassis_drive(
                    &mut forces,
                    params,
                    fwd,
                    right,
                    ChassisDriveCommand::default(),
                    dt,
                );
            }
        } else if has_manual_drive {
            // Pilot chassis drive: W/S throttle along chassis, A/D yaw turn (sign preserved on reverse, no strafe).
            let cmd = ChassisDriveCommand {
                throttle: f32::from(input.forward),
                steer: f32::from(input.turn),
            };
            apply_shared_chassis_drive(&mut forces, params, fwd, right, cmd, dt);
        } else if let Some(target) = control.move_target {
            // MoveTo autopilot uses the exact same physical chassis drive controller.
            let ang_vel_y = forces.angular_velocity().y;
            let (cmd, arrived) = compute_move_to_drive(pos, yaw, ang_vel_y, target, params);
            if arrived {
                control.move_target = None;
            }
            apply_shared_chassis_drive(&mut forces, params, fwd, right, cmd, dt);
        } else {
            // Neutral input: apply bounded longitudinal, lateral, and angular braking to rest.
            apply_shared_chassis_drive(
                &mut forces,
                params,
                fwd,
                right,
                ChassisDriveCommand::default(),
                dt,
            );
        }
    }
}

/// Removes `rot1 * (rot1^-1 * n)` floating-point asymmetry on Avian sphere-sphere robot contacts
/// by expressing each robot-vs-robot manifold normal and radial anchors in canonical `PlayerId` order.
fn canonicalize_robot_sphere_contacts(
    mut contact_graph: ResMut<ContactGraph>,
    units: Query<(&PlayerUnit, &Position, &RobotChassisParams)>,
) {
    for pair in contact_graph.iter_active_mut() {
        let (Ok((u1, p1, c1)), Ok((u2, p2, c2))) =
            (units.get(pair.collider1), units.get(pair.collider2))
        else {
            continue;
        };
        let (pa, ra, pb, rb, flipped) = if u1.id <= u2.id {
            (p1.0, c1.radius, p2.0, c2.radius, false)
        } else {
            (p2.0, c2.radius, p1.0, c1.radius, true)
        };
        let dx = pb.x - pa.x;
        let dz = pb.z - pa.z;
        let dist = libm::sqrtf(dx * dx + dz * dz);
        if dist <= 1e-6 {
            continue;
        }
        let n_ab = Vec3::new(dx / dist, 0.0, dz / dist);
        let signed_dist = dist - (ra + rb);
        let anchor_a = n_ab * (ra + signed_dist * 0.5);
        let anchor_b = -n_ab * (rb + signed_dist * 0.5);

        let (normal, anchor1, anchor2) = if flipped {
            (-n_ab, anchor_b, anchor_a)
        } else {
            (n_ab, anchor_a, anchor_b)
        };
        for manifold in &mut pair.manifolds {
            manifold.normal = normal;
            for pt in &mut manifold.points {
                pt.anchor1 = anchor1;
                pt.anchor2 = anchor2;
                pt.penetration = -signed_dist;
            }
        }
    }
}

/// Keeps `UnitControlState::yaw` synchronized with physical Avian [`Rotation`] right after
/// `PhysicsSystems::StepSimulation` (before snapshots, hashes, and rollback history capture).
pub fn sync_physical_heading(
    gate: Res<LockstepTickGate>,
    physics_time: Res<Time<Physics>>,
    mut units: Query<(&Rotation, &mut UnitControlState), With<PlayerUnit>>,
) {
    if !gate.should_step() || physics_time.is_paused() || physics_time.delta_secs() <= 0.0 {
        return;
    }
    for (rot, mut control) in &mut units {
        control.yaw = heading_yaw_from_rotation(rot);
    }
}

/// Observes active Avian 3D player-vs-player contacts after physics stepping.
pub fn record_unit_collisions(
    step_tick: Res<ArenaStepTick>,
    gate: Res<LockstepTickGate>,
    physics_time: Res<Time<Physics>>,
    collisions: Collisions,
    units: Query<&PlayerUnit>,
    mut sim_counters: ResMut<ArenaSimStepCounters>,
    mut stats: ResMut<ArenaCollisionStats>,
) {
    if !gate.should_step() || physics_time.is_paused() || physics_time.delta_secs() <= 0.0 {
        return;
    }
    sim_counters.physics_steps += 1;
    let mut tick_pairs: Vec<(PlayerId, PlayerId)> = Vec::new();
    for pair in collisions.iter() {
        if !pair.is_touching() {
            continue;
        }
        let (Ok(a), Ok(b)) = (units.get(pair.collider1), units.get(pair.collider2)) else {
            continue;
        };
        if a.id == b.id {
            continue;
        }
        let ordered = if a.id < b.id {
            (a.id, b.id)
        } else {
            (b.id, a.id)
        };
        tick_pairs.push(ordered);
    }

    if tick_pairs.is_empty() {
        return;
    }

    tick_pairs.sort_unstable();
    tick_pairs.dedup();
    stats.unit_contact_ticks += 1;
    stats.unit_contact_events += tick_pairs.len() as u64;
    stats.last_contact_tick = Some(step_tick.0);

    const MAX_RECENT_CONTACTS: usize = 32;
    for (a, b) in tick_pairs {
        if stats.recent_contacts.len() >= MAX_RECENT_CONTACTS {
            stats.recent_contacts.remove(0);
        }
        stats.recent_contacts.push((step_tick.0, a, b));
    }
}

/// Extended canonical per-player state covering every ECS and Avian 3D field that can
/// influence future simulation ticks (keyed by stable `PlayerId`, excluding raw ECS `Entity`
/// IDs and visual `Transform` components).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtendedPlayerState {
    pub id: PlayerId,
    pub slot: u8,
    pub color_index: u8,
    pub position: [f32; 3],
    pub rotation: [f32; 4],
    pub linear_velocity: [f32; 3],
    pub angular_velocity: [f32; 3],
    pub yaw: f32,
    #[serde(default)]
    pub body_yaw: f32,
    #[serde(default)]
    pub aim_target_yaw: f32,
    pub input: MoveInput,
    pub move_target: Option<[f32; 2]>,
    pub last_applied_order_id: Option<u64>,
    pub recent_order_ids: Vec<u64>,
    /// Derived active Avian 3D contact peers sorted by ascending `PlayerId` (no raw `Entity`).
    pub colliding_with_players: Vec<PlayerId>,
}

/// Extended canonical world snapshot used for strict Rollback vs Lockstep verification
/// (Task 1.6.4): covers poses, rotations, linear & angular velocities, active orders,
/// deduplication history, and Avian contact state affecting subsequent physics steps.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtendedArenaSnapshot {
    pub tick: u64,
    pub tick_rate_hz: u32,
    pub room_seed: u64,
    pub arena_half_extent: f32,
    pub unit_contact_ticks: u64,
    pub unit_contact_events: u64,
    pub last_contact_tick: Option<u64>,
    pub recent_contacts: Vec<(u64, PlayerId, PlayerId)>,
    pub players: Vec<ExtendedPlayerState>,
}

#[inline]
pub(crate) fn canonical_quat_xyzw(rot: &Rotation) -> [f32; 4] {
    let q = rot.0;
    let mut xyzw = [q.x, q.y, q.z, q.w];
    // Normalize sign so q and -q represent the exact same 3D orientation canonically.
    for &c in &xyzw {
        if c.abs() > 1e-7 {
            if c < 0.0 {
                for v in &mut xyzw {
                    *v = -*v;
                }
            }
            break;
        }
    }
    for v in &mut xyzw {
        if *v == 0.0 {
            *v = 0.0;
        }
    }
    xyzw
}

/// Projects the full canonical ECS + Avian 3D world state (including rotations, angular
/// velocities, order deduplication ring, and active Avian contact pairs) into an
/// [`ExtendedArenaSnapshot`] sorted strictly by `PlayerId`.
pub fn project_extended_arena_snapshot(world: &mut World, tick: u64) -> ExtendedArenaSnapshot {
    let config = *world.resource::<ArenaAvianConfig>();
    let stats = world
        .get_resource::<ArenaCollisionStats>()
        .cloned()
        .unwrap_or_default();

    // Map Entity -> PlayerId so we can resolve Avian ContactGraph pairs into stable PlayerIds
    // without ever leaking raw ECS Entity indices into snapshots or hashes.
    let mut entity_to_player: BTreeMap<Entity, PlayerId> = BTreeMap::new();
    {
        let mut q = world.query::<(Entity, &PlayerUnit)>();
        for (entity, unit) in q.iter(world) {
            entity_to_player.insert(entity, unit.id);
        }
    }

    let mut active_contacts_by_player: BTreeMap<PlayerId, Vec<PlayerId>> = BTreeMap::new();
    if let Some(contact_graph) = world.get_resource::<ContactGraph>() {
        for pair in contact_graph
            .iter_active_touching()
            .chain(contact_graph.iter_sleeping_touching())
        {
            let (Some(&pa), Some(&pb)) = (
                entity_to_player.get(&pair.collider1),
                entity_to_player.get(&pair.collider2),
            ) else {
                continue;
            };
            if pa == pb {
                continue;
            }
            active_contacts_by_player.entry(pa).or_default().push(pb);
            active_contacts_by_player.entry(pb).or_default().push(pa);
        }
    }
    for peers in active_contacts_by_player.values_mut() {
        peers.sort_unstable();
        peers.dedup();
    }

    let mut query = world.query::<(
        &PlayerUnit,
        &Position,
        &Rotation,
        &LinearVelocity,
        &AngularVelocity,
        &UnitControlState,
    )>();
    let mut players: Vec<ExtendedPlayerState> = query
        .iter(world)
        .map(|(unit, pos, rot, lin_vel, ang_vel, control)| {
            let colliding_with_players = active_contacts_by_player
                .remove(&unit.id)
                .unwrap_or_default();
            ExtendedPlayerState {
                id: unit.id,
                slot: unit.slot,
                color_index: unit.color_index,
                position: [pos.0.x, pos.0.y, pos.0.z],
                rotation: [rot.0.x, rot.0.y, rot.0.z, rot.0.w],
                linear_velocity: [lin_vel.0.x, lin_vel.0.y, lin_vel.0.z],
                angular_velocity: [ang_vel.0.x, ang_vel.0.y, ang_vel.0.z],
                yaw: heading_yaw_from_rotation(rot),
                body_yaw: control.body_yaw,
                aim_target_yaw: control.aim_target_yaw,
                input: control.input,
                move_target: control.move_target,
                last_applied_order_id: control.last_applied_order_id,
                recent_order_ids: control.ordered_recent_order_ids(),
                colliding_with_players,
            }
        })
        .collect();
    players.sort_unstable_by_key(|p| p.id);

    ExtendedArenaSnapshot {
        tick,
        tick_rate_hz: config.tick_rate_hz,
        room_seed: config.room_seed,
        arena_half_extent: config.arena_half_extent,
        unit_contact_ticks: stats.unit_contact_ticks,
        unit_contact_events: stats.unit_contact_events,
        last_contact_tick: stats.last_contact_tick,
        recent_contacts: stats.recent_contacts,
        players,
    }
}

/// Computes the canonical SHA-256 hash of an [`ExtendedArenaSnapshot`] in ascending `PlayerId`
/// order, covering poses, rotations, linear & angular velocities, active orders, deduplication
/// history, and Avian contact state (excluding raw `Entity` IDs and visual `Transform`).
pub fn canonical_extended_snapshot_hash_hex(snapshot: &ExtendedArenaSnapshot) -> String {
    let ordered: BTreeMap<PlayerId, &ExtendedPlayerState> =
        snapshot.players.iter().map(|p| (p.id, p)).collect();

    let mut hasher = Sha256::new();
    hasher.update(snapshot.tick.to_le_bytes());
    hasher.update(snapshot.tick_rate_hz.to_le_bytes());
    hasher.update(snapshot.room_seed.to_le_bytes());
    hasher.update(canonical_f32_le_bytes(snapshot.arena_half_extent));
    hasher.update(snapshot.unit_contact_ticks.to_le_bytes());
    hasher.update(snapshot.unit_contact_events.to_le_bytes());
    match snapshot.last_contact_tick {
        None => hasher.update([0u8]),
        Some(t) => {
            hasher.update([1u8]);
            hasher.update(t.to_le_bytes());
        }
    }
    hasher.update((snapshot.recent_contacts.len() as u32).to_le_bytes());
    for &(t, pa, pb) in &snapshot.recent_contacts {
        hasher.update(t.to_le_bytes());
        hasher.update(pa.to_le_bytes());
        hasher.update(pb.to_le_bytes());
    }
    hasher.update((ordered.len() as u32).to_le_bytes());

    for player in ordered.values() {
        let canon_rot = canonical_quat_xyzw(&Rotation(Quat::from_xyzw(
            player.rotation[0],
            player.rotation[1],
            player.rotation[2],
            player.rotation[3],
        )));
        hasher.update(player.id.to_le_bytes());
        hasher.update([player.slot, player.color_index]);
        for v in [
            player.position[0],
            player.position[1],
            player.position[2],
            canon_rot[0],
            canon_rot[1],
            canon_rot[2],
            canon_rot[3],
            player.linear_velocity[0],
            player.linear_velocity[1],
            player.linear_velocity[2],
            player.angular_velocity[0],
            player.angular_velocity[1],
            player.angular_velocity[2],
            player.yaw,
            player.body_yaw,
            player.aim_target_yaw,
        ] {
            hasher.update(canonical_f32_le_bytes(v));
        }
        hasher.update([
            player.input.forward as u8,
            player.input.strafe as u8,
            player.input.turn as u8,
            u8::from(player.input.world_relative),
        ]);
        match player.input.aim_yaw_q {
            None => hasher.update([0u8]),
            Some(q) => {
                hasher.update([1u8]);
                hasher.update(q.to_le_bytes());
            }
        }
        match player.move_target {
            None => hasher.update([0u8]),
            Some([tx, tz]) => {
                hasher.update([1u8]);
                hasher.update(canonical_f32_le_bytes(tx));
                hasher.update(canonical_f32_le_bytes(tz));
            }
        }
        match player.last_applied_order_id {
            None => hasher.update([0u8]),
            Some(oid) => {
                hasher.update([1u8]);
                hasher.update(oid.to_le_bytes());
            }
        }
        hasher.update((player.recent_order_ids.len() as u32).to_le_bytes());
        for &oid in &player.recent_order_ids {
            hasher.update(oid.to_le_bytes());
        }
        hasher.update((player.colliding_with_players.len() as u32).to_le_bytes());
        for &other in &player.colliding_with_players {
            hasher.update(other.to_le_bytes());
        }
    }

    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Projects the current Avian 3D ECS world into the backend-agnostic [`ArenaSnapshot`].
///
/// Players are always sorted by ascending `PlayerId`, excluding ECS `Entity` IDs and visual transforms.
pub fn project_arena_snapshot(world: &mut World, tick: u64) -> ArenaSnapshot {
    let config = *world.resource::<ArenaAvianConfig>();
    let mut query = world.query::<(
        &PlayerUnit,
        &Position,
        &Rotation,
        &LinearVelocity,
        &UnitControlState,
    )>();
    let mut players: Vec<PlayerCubeState> = query
        .iter(world)
        .map(|(unit, pos, rot, vel, control)| PlayerCubeState {
            id: unit.id,
            color_index: unit.color_index,
            position: [pos.0.x, pos.0.y, pos.0.z],
            velocity: [vel.0.x, vel.0.y, vel.0.z],
            yaw: heading_yaw_from_rotation(rot),
            input: control.input,
            move_target: control.move_target,
        })
        .collect();
    players.sort_unstable_by_key(|p| p.id);

    ArenaSnapshot {
        tick,
        tick_rate_hz: config.tick_rate_hz,
        room_seed: config.room_seed,
        arena_half_extent: config.arena_half_extent,
        players,
    }
}

#[inline]
fn canonical_f32_le_bytes(v: f32) -> [u8; 4] {
    let bits = if v == 0.0 {
        0.0f32.to_bits()
    } else if v.is_nan() {
        0x7fc0_0000u32
    } else {
        v.to_bits()
    };
    bits.to_le_bytes()
}

/// Computes the canonical SHA-256 hash of any [`ArenaSnapshot`] in ascending `PlayerId` order.
///
/// Bit-identical to `sr2_simulation::canonical_snapshot_hash_hex`.
pub fn canonical_snapshot_hash_hex(snapshot: &ArenaSnapshot) -> String {
    let ordered: BTreeMap<PlayerId, &PlayerCubeState> =
        snapshot.players.iter().map(|p| (p.id, p)).collect();

    let mut hasher = Sha256::new();
    hasher.update(snapshot.tick.to_le_bytes());
    hasher.update(snapshot.tick_rate_hz.to_le_bytes());
    hasher.update(snapshot.room_seed.to_le_bytes());
    hasher.update(canonical_f32_le_bytes(snapshot.arena_half_extent));
    hasher.update((ordered.len() as u32).to_le_bytes());

    for player in ordered.values() {
        hasher.update(player.id.to_le_bytes());
        hasher.update([player.color_index]);
        for v in [
            player.position[0],
            player.position[1],
            player.position[2],
            player.velocity[0],
            player.velocity[1],
            player.velocity[2],
            player.yaw,
        ] {
            hasher.update(canonical_f32_le_bytes(v));
        }
        hasher.update([
            player.input.forward as u8,
            player.input.strafe as u8,
            player.input.turn as u8,
            u8::from(player.input.world_relative),
        ]);
        match player.input.aim_yaw_q {
            None => hasher.update([0u8]),
            Some(q) => {
                hasher.update([1u8]);
                hasher.update(q.to_le_bytes());
            }
        }
        match player.move_target {
            None => hasher.update([0u8]),
            Some([tx, tz]) => {
                hasher.update([1u8]);
                hasher.update(canonical_f32_le_bytes(tx));
                hasher.update(canonical_f32_le_bytes(tz));
            }
        }
    }

    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bevy_time::TimeUpdateStrategy;

    use super::*;

    fn build_standalone_app(tick_rate_hz: u32, room_seed: u64) -> App {
        let mut app = App::new();
        app.insert_resource(ArenaAvianConfig::new(tick_rate_hz, room_seed));
        app.insert_resource(Time::<Fixed>::from_hz(f64::from(tick_rate_hz)));
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / f64::from(tick_rate_hz),
        )));
        app.add_plugins(ArenaAvianPlugin::standalone());
        app.finish();
        app.cleanup();
        app
    }

    fn spawn_world_with_poses(app: &mut App, poses: &[SpawnPose]) -> BTreeMap<PlayerId, Entity> {
        let half = app.world().resource::<ArenaAvianConfig>().arena_half_extent;
        let mut entities = BTreeMap::new();
        let mut commands = app.world_mut().commands();
        spawn_arena_static_geometry(&mut commands, half);
        for pose in poses {
            let e = commands.spawn(player_unit_bundle(pose)).id();
            entities.insert(pose.id, e);
        }
        app.world_mut().flush();
        entities
    }

    #[test]
    fn canonical_hash_matches_reference_simulation_bit_for_bit() {
        let snapshot = ArenaSnapshot {
            tick: 42,
            tick_rate_hz: 15,
            room_seed: 0x1234_5678_9ABC_DEF0,
            arena_half_extent: ARENA_HALF_EXTENT,
            players: vec![
                PlayerCubeState {
                    id: 200,
                    color_index: 1,
                    position: [-3.5, 0.6, 4.25],
                    velocity: [1.25, 0.0, -0.5],
                    yaw: 0.75,
                    input: MoveInput {
                        forward: 1,
                        strafe: -1,
                        turn: 0,
                        world_relative: true,
                        aim_yaw_q: Some(sr2_protocol::quantize_aim_yaw(1.1)),
                    },
                    move_target: Some([8.0, -6.0]),
                },
                PlayerCubeState {
                    id: 100,
                    color_index: 0,
                    position: [2.0, 0.6, -1.0],
                    velocity: [0.0, 0.0, 0.0],
                    yaw: -0.0,
                    input: MoveInput::default(),
                    move_target: None,
                },
            ],
        };

        assert_eq!(
            canonical_snapshot_hash_hex(&snapshot),
            sr2_simulation::canonical_snapshot_hash_hex(&snapshot)
        );
    }

    #[test]
    fn headless_avian_movement_and_physical_collision_are_deterministic() {
        let poses_a = vec![
            SpawnPose {
                id: 10,
                slot: 0,
                color_index: 0,
                position: [-2.0, PLAYER_CUBE_HALF_EXTENT, 0.0],
                yaw: 0.0,
            },
            SpawnPose {
                id: 20,
                slot: 1,
                color_index: 1,
                position: [2.0, PLAYER_CUBE_HALF_EXTENT, 0.0],
                yaw: 0.0,
            },
        ];
        // Second app spawns in the exact same poses, with identical inputs.
        let mut app_a = build_standalone_app(15, 0xABCD);
        let mut app_b = build_standalone_app(15, 0xABCD);
        let ent_a = spawn_world_with_poses(&mut app_a, &poses_a);
        let ent_b = spawn_world_with_poses(&mut app_b, &poses_a);

        // Drive cube 10 east (+X) into stationary cube 20 so Avian resolves a real physical collision.
        let east = MoveInput {
            forward: 0,
            strafe: 1,
            turn: 0,
            world_relative: true,
            aim_yaw_q: None,
        };
        app_a
            .world_mut()
            .get_mut::<ArenaUnitInput>(ent_a[&10])
            .unwrap()
            .tick_input
            .held = east;
        app_b
            .world_mut()
            .get_mut::<ArenaUnitInput>(ent_b[&10])
            .unwrap()
            .tick_input
            .held = east;

        for _ in 0..30 {
            app_a.update();
            app_b.update();
        }

        let tick_a = app_a.world().resource::<ArenaStepTick>().0;
        let tick_b = app_b.world().resource::<ArenaStepTick>().0;
        assert_eq!(tick_a, tick_b);
        assert!(tick_a >= 25);

        let snap_a = project_arena_snapshot(app_a.world_mut(), tick_a);
        let snap_b = project_arena_snapshot(app_b.world_mut(), tick_b);
        assert_eq!(snap_a, snap_b);
        assert_eq!(
            canonical_snapshot_hash_hex(&snap_a),
            canonical_snapshot_hash_hex(&snap_b)
        );

        let stats_a = app_a.world().resource::<ArenaCollisionStats>();
        assert!(
            stats_a.unit_contact_ticks > 0,
            "expected real Avian 3D contact between player cubes, got {stats_a:?}"
        );

        // Cube 20 had zero input, so any +X displacement proves physical impulse transfer via Avian.
        let p20 = snap_a.players.iter().find(|p| p.id == 20).unwrap();
        assert!(
            p20.position[0] > 2.5,
            "expected stationary cube 20 to be pushed in +X by Avian collision, got pos={:?}",
            p20.position
        );
    }

    #[test]
    fn rts_move_order_applies_once_and_navigates_to_target() {
        let poses = compute_spawn_poses(0xBEEF, ARENA_HALF_EXTENT, &[200, 100]);
        assert_eq!(poses.len(), 2);
        assert_eq!(poses[0].id, 100);
        assert_eq!(poses[1].id, 200);

        let mut app = build_standalone_app(15, 0xBEEF);
        let entities = spawn_world_with_poses(&mut app, &poses);

        let order = PendingMoveOrder {
            id: 17,
            target: [8.0, -6.0],
        };
        app.world_mut()
            .get_mut::<ArenaUnitInput>(entities[&100])
            .unwrap()
            .tick_input
            .orders = vec![TickOrder::from(order)];

        app.update();
        app.update();

        // Even if the same order ID stays in ArenaUnitInput on tick 2, it must apply only once.
        let applied = app.world_mut().resource_mut::<AppliedOrderLog>().drain_all();
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].player, 100);
        assert_eq!(applied[0].order_id, 17);

        let tick_after_order = app.world().resource::<ArenaStepTick>().0;
        let snap_early = project_arena_snapshot(app.world_mut(), tick_after_order);
        let p100_early = snap_early.players.iter().find(|p| p.id == 100).unwrap();
        assert_eq!(p100_early.move_target, Some([8.0, -6.0]));

        // Clear one-shot order and run until arrival.
        app.world_mut()
            .get_mut::<ArenaUnitInput>(entities[&100])
            .unwrap()
            .tick_input
            .orders
            .clear();
        for _ in 0..90 {
            app.update();
        }

        let final_tick = app.world().resource::<ArenaStepTick>().0;
        let snap_final = project_arena_snapshot(app.world_mut(), final_tick);
        let p100_final = snap_final.players.iter().find(|p| p.id == 100).unwrap();
        let dx = p100_final.position[0] - 8.0;
        let dz = p100_final.position[2] - (-6.0);
        let dist = libm::sqrtf(dx * dx + dz * dz);
        assert!(
            dist < 1.0 && p100_final.move_target.is_none(),
            "expected cube 100 to arrive near [8.0, -6.0], got pos={:?} target={:?}",
            p100_final.position,
            p100_final.move_target
        );
    }

    #[test]
    fn cancel_order_multi_order_unit_id_targeting_and_duplicate_suppression() {
        let poses = compute_spawn_poses(0x1234, ARENA_HALF_EXTENT, &[1001, 1002]);
        let mut app = build_standalone_app(30, 0x1234);
        let entities = spawn_world_with_poses(&mut app, &poses);

        // Submit out-of-order orders: Cancel(20) and Move(10) targeting unit 1001, plus Move(15) targeting unit 9999 (ignored).
        app.world_mut()
            .get_mut::<ArenaUnitInput>(entities[&1001])
            .unwrap()
            .tick_input = TickInput {
            held: MoveInput::default(),
            orders: vec![
                TickOrder::cancel_units(20, vec![1001]),
                TickOrder::move_units(10, vec![1001, 1002], [10.0, -10.0]),
                TickOrder::move_units(15, vec![9999], [-5.0, -5.0]),
                TickOrder::move_units(10, vec![1001], [0.0, 0.0]), // duplicate id=10
            ],
        };

        // First app.update() primes Bevy TimePlugin; second executes FixedUpdate tick 1;
        // third verifies duplicate order suppression across ticks.
        app.update();
        app.update();
        app.update();
        let applied = app.world_mut().resource_mut::<AppliedOrderLog>().drain_all();
        // Order 10 executes first (Move), then order 20 executes second (Cancel); order 15 targets another unit; dup 10 ignored.
        assert_eq!(applied.len(), 2);
        assert_eq!(applied[0].order_id, 10);
        assert!(matches!(applied[0].kind, OneShotOrderKind::Move { .. }));
        assert_eq!(applied[1].order_id, 20);
        assert_eq!(applied[1].kind, OneShotOrderKind::Cancel);

        let snap = project_arena_snapshot(app.world_mut(), 1);
        let p1001 = snap.players.iter().find(|p| p.id == 1001).unwrap();
        assert_eq!(p1001.move_target, None, "Cancel(20) must clear Move(10)");
    }

    #[test]
    fn spawn_order_independence_and_substep_post_step_snapshot_determinism() {
        let poses_ab = vec![
            SpawnPose {
                id: 1001,
                slot: 0,
                color_index: 0,
                position: [-3.0, PLAYER_CUBE_HALF_EXTENT, 0.0],
                yaw: 0.0,
            },
            SpawnPose {
                id: 1002,
                slot: 1,
                color_index: 1,
                position: [3.0, PLAYER_CUBE_HALF_EXTENT, 0.0],
                yaw: 0.0,
            },
        ];
        // Reverse spawn order to give ECS entities completely opposite Entity indices.
        let poses_ba = vec![poses_ab[1], poses_ab[0]];

        let mut app_ab = build_standalone_app(30, 12345);
        let mut app_ba = build_standalone_app(30, 12345);
        let ent_ab = spawn_world_with_poses(&mut app_ab, &poses_ab);
        let ent_ba = spawn_world_with_poses(&mut app_ba, &poses_ba);

        // Verify Avian runs multiple substeps per fixed tick (default SubstepCount(6)).
        assert!(
            physics_substep_count(app_ab.world()) >= 1,
            "expected Avian physics substeps resource"
        );
        assert_eq!(
            physics_substep_count(app_ab.world()),
            physics_substep_count(app_ba.world())
        );

        for tick in 1..=60u64 {
            let mut in_a = TickInput::empty();
            let mut in_b = TickInput::empty();
            if tick == 2 {
                in_a.orders.push(TickOrder::move_primary(101, [3.0, 0.0]));
                in_b.orders.push(TickOrder::move_primary(201, [-3.0, 0.0]));
            } else if tick == 35 {
                in_a.orders.push(TickOrder::move_primary(102, [-6.0, 0.0]));
                in_b.orders.push(TickOrder::move_primary(202, [6.0, 0.0]));
            }

            app_ab.world_mut().get_mut::<ArenaUnitInput>(ent_ab[&1001]).unwrap().tick_input =
                in_a.clone();
            app_ab.world_mut().get_mut::<ArenaUnitInput>(ent_ab[&1002]).unwrap().tick_input =
                in_b.clone();
            app_ba.world_mut().get_mut::<ArenaUnitInput>(ent_ba[&1001]).unwrap().tick_input = in_a;
            app_ba.world_mut().get_mut::<ArenaUnitInput>(ent_ba[&1002]).unwrap().tick_input = in_b;

            app_ab.update();
            app_ba.update();

            let snap_ab = project_arena_snapshot(app_ab.world_mut(), tick);
            let snap_ba = project_arena_snapshot(app_ba.world_mut(), tick);
            assert_eq!(
                canonical_snapshot_hash_hex(&snap_ab),
                canonical_snapshot_hash_hex(&snap_ba),
                "hash diverged on tick {tick} between opposite ECS spawn orders"
            );
            assert_eq!(snap_ab, snap_ba);

            // Also verify extended ECS + Avian canonical snapshot & hash (including rotations,
            // angular velocities, order deduplication ring, and derived active contact pairs)
            // are 100% invariant to opposite ECS Entity allocation order and ignore visual Transform!
            let ext_ab = project_extended_arena_snapshot(app_ab.world_mut(), tick);
            let ext_ba = project_extended_arena_snapshot(app_ba.world_mut(), tick);
            assert_eq!(
                canonical_extended_snapshot_hash_hex(&ext_ab),
                canonical_extended_snapshot_hash_hex(&ext_ba),
                "extended hash diverged on tick {tick} between opposite ECS spawn orders"
            );
            assert_eq!(ext_ab, ext_ba);
        }

        assert!(
            app_ab.world().resource::<ArenaCollisionStats>().unit_contact_ticks > 0,
            "expected head-on collision"
        );
        assert_eq!(
            app_ab.world().resource::<ArenaCollisionStats>(),
            app_ba.world().resource::<ArenaCollisionStats>()
        );
    }

    #[test]
    fn lockstep_gate_and_physics_pause_yield_exact_one_to_one_sim_and_physics_steps() {
        let poses = compute_spawn_poses(0x5151, ARENA_HALF_EXTENT, &[1001, 1002]);
        let mut app = build_standalone_app(30, 0x5151);
        let entities = spawn_world_with_poses(&mut app, &poses);
        let fixed_dt = Duration::from_secs_f64(1.0 / 30.0);

        // Engage Lockstep gate closed + physics paused (simulating waiting state).
        app.insert_resource(LockstepTickGate {
            enabled: true,
            allow_sim_step: false,
        });
        set_physics_paused(app.world_mut(), true);

        // Prime TimePlugin with dt=0 and pump multiple updates while gated/paused.
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
        app.update();
        app.world_mut()
            .get_mut::<ArenaUnitInput>(entities[&1001])
            .unwrap()
            .tick_input
            .held = MoveInput {
            forward: 1,
            strafe: 0,
            turn: 0,
            world_relative: true,
            aim_yaw_q: None,
        };
        let pos_before = app.world().get::<Position>(entities[&1001]).unwrap().0;

        // Even with non-zero ManualDuration while gate is closed & physics paused, ZERO steps execute.
        for _ in 0..5 {
            app.insert_resource(TimeUpdateStrategy::ManualDuration(fixed_dt));
            app.update();
        }
        let counters = *app.world().resource::<ArenaSimStepCounters>();
        assert_eq!(counters.unit_steps, 0, "no unit steps while gated");
        assert_eq!(counters.physics_steps, 0, "no physics steps while paused");
        assert_eq!(
            app.world().get::<Position>(entities[&1001]).unwrap().0,
            pos_before,
            "body position must not drift while waiting"
        );

        // Admit exactly 10 ticks one by one, interspersed with paused network-pump updates (dt=0).
        for admitted in 1..=10u64 {
            app.world_mut().resource_mut::<LockstepTickGate>().allow_sim_step = true;
            set_physics_paused(app.world_mut(), false);
            app.insert_resource(TimeUpdateStrategy::ManualDuration(fixed_dt));
            app.update();

            // Immediately re-close gate and pump 3 zero-dt network updates.
            app.world_mut().resource_mut::<LockstepTickGate>().allow_sim_step = false;
            set_physics_paused(app.world_mut(), true);
            for _ in 0..3 {
                app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
                app.update();
            }

            let c = *app.world().resource::<ArenaSimStepCounters>();
            assert_eq!(
                c.unit_steps, admitted,
                "expected exact 1:1 unit_steps on admitted tick {admitted}"
            );
            assert_eq!(
                c.physics_steps, admitted,
                "expected exact 1:1 physics_steps on admitted tick {admitted}"
            );
        }
        assert!(
            app.world().get::<Position>(entities[&1001]).unwrap().0.distance(pos_before) > 0.5,
            "expected unit to move once ticks were admitted"
        );
    }

    #[test]
    fn upper_body_aim_rotates_independently_of_chassis_along_shortest_arc_and_hashes() {
        let mut app = build_standalone_app(30, 77);
        let entities = spawn_world_with_poses(
            &mut app,
            &[SpawnPose {
                id: 1,
                slot: 0,
                color_index: 0,
                position: [0.0, ROBOT_SPHERE_RADIUS, 0.0],
                yaw: 0.0,
            }],
        );
        app.update(); // prime TimePlugin dt=0

        let target_rad = 2.6_f32;
        let target_q = sr2_protocol::quantize_aim_yaw(target_rad);
        let expected_target = dequantize_aim_yaw(target_q);
        let params = RobotChassisParams::default();
        let max_step = params.body_turn_speed / 30.0 + 1e-4;

        let mut prev_body = 0.0_f32;
        for tick in 1..=24u64 {
            let mut input = TickInput::empty();
            input.held.world_relative = false;
            input.held.forward = 1;
            input.held.turn = -1; // turn chassis clockwise (negative yaw)
            input.held.aim_yaw_q = Some(target_q);
            app.world_mut()
                .get_mut::<ArenaUnitInput>(entities[&1])
                .unwrap()
                .tick_input = input;
            app.update();

            let ext = project_extended_arena_snapshot(app.world_mut(), tick);
            let p = &ext.players[0];
            let delta = wrap_angle(p.body_yaw - prev_body);
            assert!(
                delta >= -1e-5 && delta <= max_step,
                "tick {tick}: body_yaw must advance along positive shortest arc within speed cap, delta={delta}"
            );
            prev_body = p.body_yaw;
        }

        let cp = capture_world_checkpoint(app.world_mut(), 24);
        let p = &cp.players[0];
        assert!(
            p.yaw < -0.5,
            "expected chassis to rotate clockwise independently, yaw={}",
            p.yaw
        );
        assert!(
            wrap_angle(p.body_yaw - expected_target).abs() < 1e-3,
            "expected upper body to converge to aimed target {expected_target}, got {}",
            p.body_yaw
        );
        assert!(
            (p.aim_target_yaw - expected_target).abs() < 1e-5,
            "expected aim_target_yaw={expected_target}, got {}",
            p.aim_target_yaw
        );

        // Changing body_yaw or aim_target_yaw must change extended_state_hash.
        let mut altered = cp.clone();
        altered.players[0].body_yaw = wrap_angle(altered.players[0].body_yaw + 0.25);
        assert_ne!(
            canonical_extended_snapshot_hash_hex(&altered.to_extended_snapshot()),
            cp.extended_state_hash
        );

        // Restoring checkpoint preserves body_yaw & aim_target_yaw bit-exact on continuation.
        let mut replay = build_standalone_app(30, 77);
        restore_world_from_checkpoint(replay.world_mut(), &cp);
        replay.update();
        let next_q = sr2_protocol::quantize_aim_yaw(-2.4);
        for tick in 25..=34u64 {
            let mut input = TickInput::empty();
            input.held.world_relative = false;
            input.held.forward = 0;
            input.held.turn = 1;
            input.held.aim_yaw_q = Some(next_q);
            app.world_mut()
                .get_mut::<ArenaUnitInput>(entities[&1])
                .unwrap()
                .tick_input = input.clone();
            let replay_e = replay
                .world_mut()
                .query_filtered::<Entity, With<PlayerUnit>>()
                .single(replay.world())
                .unwrap();
            replay
                .world_mut()
                .get_mut::<ArenaUnitInput>(replay_e)
                .unwrap()
                .tick_input = input;
            app.update();
            replay.update();
            assert_eq!(
                capture_world_checkpoint(replay.world_mut(), tick).extended_state_hash,
                capture_world_checkpoint(app.world_mut(), tick).extended_state_hash
            );
        }
    }

    #[test]
    fn move_to_uses_shared_drive_preserves_on_aim_cancels_on_drive_and_stops_without_oscillation() {
        let mut app = build_standalone_app(30, 88);
        let entities = spawn_world_with_poses(
            &mut app,
            &[SpawnPose {
                id: 1,
                slot: 0,
                color_index: 0,
                position: [0.0, ROBOT_SPHERE_RADIUS, 0.0],
                yaw: 0.0,
            }],
        );
        app.update(); // prime dt=0

        // Issue MoveTo order on tick 1 alongside independent horizontal aiming.
        let aim_q = sr2_protocol::quantize_aim_yaw(1.8);
        let mut first_input = TickInput::empty();
        first_input.held.aim_yaw_q = Some(aim_q);
        first_input.orders.push(TickOrder::move_primary(1, [5.0, -4.0]));
        app.world_mut()
            .get_mut::<ArenaUnitInput>(entities[&1])
            .unwrap()
            .tick_input = first_input;
        app.update();

        // Keep changing aim target while MoveTo executes (and send strafe=1 in pilot mode which must NOT cancel MoveTo).
        let mut saw_physical_turn = false;
        let mut arrived_tick = None;
        for tick in 2..=120u64 {
            let mut input = TickInput::empty();
            input.held.world_relative = false;
            input.held.strafe = if tick < 10 { 1 } else { 0 };
            input.held.aim_yaw_q = Some(sr2_protocol::quantize_aim_yaw(if tick < 20 { 1.8 } else { -1.2 }));
            app.world_mut()
                .get_mut::<ArenaUnitInput>(entities[&1])
                .unwrap()
                .tick_input = input;
            app.update();

            let ext = project_extended_arena_snapshot(app.world_mut(), tick);
            let p = &ext.players[0];
            if p.angular_velocity[1].abs() > 0.1 {
                saw_physical_turn = true;
            }
            if tick <= 10 {
                assert_eq!(
                    p.move_target,
                    Some([5.0, -4.0]),
                    "aiming (and unused pilot strafe) must preserve MoveTo on tick {tick}"
                );
            }
            if p.move_target.is_none() && arrived_tick.is_none() {
                arrived_tick = Some(tick);
            }
        }
        assert!(saw_physical_turn, "MoveTo must steer via physical yaw torque");
        let arrived = arrived_tick.expect("robot must arrive at MoveTo target");
        assert!(arrived <= 100, "expected timely arrival, arrived at tick {arrived}");

        // Continue 20 ticks after arrival: robot must brake cleanly without oscillation.
        for _ in 0..20 {
            app.world_mut()
                .get_mut::<ArenaUnitInput>(entities[&1])
                .unwrap()
                .tick_input = TickInput::empty();
            app.update();
        }
        let settled = project_extended_arena_snapshot(app.world_mut(), 140);
        let p = &settled.players[0];
        let dist = libm::sqrtf((p.position[0] - 5.0).powi(2) + (p.position[2] + 4.0).powi(2));
        let speed = libm::sqrtf(p.linear_velocity[0].powi(2) + p.linear_velocity[2].powi(2));
        assert!(dist <= MOVE_TARGET_ARRIVAL_RADIUS + 0.15, "settled dist={dist}");
        assert!(speed < 0.05, "expected settled rest without oscillation, speed={speed}");
        assert!(
            wrap_angle(p.body_yaw - dequantize_aim_yaw(sr2_protocol::quantize_aim_yaw(-1.2))).abs() < 1e-2,
            "body_yaw must track independent aim during MoveTo"
        );

        // Verify manual throttle, manual turn, and explicit Cancel each terminate MoveTo immediately.
        for (order_id, cancel_kind) in [(10, "throttle"), (11, "turn"), (12, "cancel")] {
            let mut order_in = TickInput::empty();
            order_in.orders.push(TickOrder::move_primary(order_id, [-10.0, 10.0]));
            app.world_mut()
                .get_mut::<ArenaUnitInput>(entities[&1])
                .unwrap()
                .tick_input = order_in;
            app.update();
            assert!(
                project_arena_snapshot(app.world_mut(), 1).players[0]
                    .move_target
                    .is_some()
            );

            let mut stop_in = TickInput::empty();
            match cancel_kind {
                "throttle" => stop_in.held.forward = -1,
                "turn" => stop_in.held.turn = 1,
                "cancel" => stop_in.orders.push(TickOrder::cancel_primary(order_id + 100)),
                _ => unreachable!(),
            }
            app.world_mut()
                .get_mut::<ArenaUnitInput>(entities[&1])
                .unwrap()
                .tick_input = stop_in;
            app.update();
            assert_eq!(
                project_arena_snapshot(app.world_mut(), 2).players[0].move_target,
                None,
                "{cancel_kind} must cancel active MoveTo"
            );
        }
    }

    #[test]
    fn braking_and_reverse_preserve_turn_sign_and_speed_caps() {
        let params = RobotChassisParams::default();
        let mut app = build_standalone_app(30, 99);
        let entities = spawn_world_with_poses(
            &mut app,
            &[SpawnPose {
                id: 1,
                slot: 0,
                color_index: 0,
                position: [0.0, ROBOT_SPHERE_RADIUS, 0.0],
                yaw: 0.0,
            }],
        );
        app.update();

        // Accelerate forward to steady cruise, verify forward speed cap.
        for _ in 0..20 {
            let mut input = TickInput::empty();
            input.held.forward = 1;
            app.world_mut()
                .get_mut::<ArenaUnitInput>(entities[&1])
                .unwrap()
                .tick_input = input;
            app.update();
        }
        let cruise = project_extended_arena_snapshot(app.world_mut(), 20).players[0].clone();
        let cruise_speed = libm::sqrtf(
            cruise.linear_velocity[0].powi(2) + cruise.linear_velocity[2].powi(2),
        );
        assert!(
            cruise_speed > 7.5 && cruise_speed <= params.max_forward_speed + 0.05,
            "cruise_speed={cruise_speed}"
        );

        // Release gas: bounded braking must stop cleanly without reversing direction.
        for _ in 0..15 {
            app.world_mut()
                .get_mut::<ArenaUnitInput>(entities[&1])
                .unwrap()
                .tick_input = TickInput::empty();
            app.update();
        }
        let stopped = project_extended_arena_snapshot(app.world_mut(), 35).players[0].clone();
        let stop_speed = libm::sqrtf(
            stopped.linear_velocity[0].powi(2) + stopped.linear_velocity[2].powi(2),
        );
        assert!(stop_speed < 0.05, "expected complete stop after braking, speed={stop_speed}");
        assert!(stopped.linear_velocity[2] <= 0.01, "braking must not overshoot into reverse");

        // Reverse with left/right turn: speed stays <= max_reverse_speed and turn sign is preserved.
        for sign in [-1i8, 1i8] {
            let mut rev_app = build_standalone_app(30, 100);
            let ents = spawn_world_with_poses(
                &mut rev_app,
                &[SpawnPose {
                    id: 1,
                    slot: 0,
                    color_index: 0,
                    position: [0.0, ROBOT_SPHERE_RADIUS, 0.0],
                    yaw: 0.0,
                }],
            );
            rev_app.update();
            for _ in 0..12 {
                let mut input = TickInput::empty();
                input.held.forward = -1;
                input.held.turn = sign;
                rev_app
                    .world_mut()
                    .get_mut::<ArenaUnitInput>(ents[&1])
                    .unwrap()
                    .tick_input = input;
                rev_app.update();
            }
            let p = &project_extended_arena_snapshot(rev_app.world_mut(), 12).players[0];
            let speed = libm::sqrtf(p.linear_velocity[0].powi(2) + p.linear_velocity[2].powi(2));
            assert!(
                speed > 1.0 && speed <= params.max_reverse_speed + 0.05,
                "reverse speed={speed}"
            );
            assert!(
                p.angular_velocity[1] * f32::from(sign) > 0.5,
                "reverse turn sign must match forward turn sign: sign={sign} omega={}",
                p.angular_velocity[1]
            );
        }
    }

    #[test]
    fn late_join_checkpoint_spawns_with_matching_physical_rotation_and_body_heading() {
        let mut app = build_standalone_app(30, 123);
        let _ = spawn_world_with_poses(
            &mut app,
            &[SpawnPose {
                id: 100,
                slot: 0,
                color_index: 0,
                position: [-4.0, ROBOT_SPHERE_RADIUS, 2.0],
                yaw: 0.5,
            }],
        );
        app.update();
        let base = capture_world_checkpoint(app.world_mut(), 0);
        let next = apply_roster_changes_to_checkpoint(&base, 2, &[200], &[]);
        next.verify_integrity().expect("valid late-join checkpoint");

        let mut restored = build_standalone_app(30, 123);
        restore_world_from_checkpoint(restored.world_mut(), &next);
        restored.update();
        let cp = capture_world_checkpoint(restored.world_mut(), 0);
        let joiner = cp.players.iter().find(|p| p.id == 200).unwrap();
        let nose = Quat::from_array(joiner.rotation) * Vec3::NEG_Z;
        let expected = Vec3::new(-joiner.yaw.sin(), 0.0, -joiner.yaw.cos());
        assert!((nose - expected).length() < 1e-5);
        assert!((joiner.body_yaw - joiner.yaw).abs() < 1e-5);
        assert!((joiner.aim_target_yaw - joiner.yaw).abs() < 1e-5);
    }
}
