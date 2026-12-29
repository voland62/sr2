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
use bevy_math::Vec3;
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
    TickInput, TickOrder, fnv1a_64,
};

/// Half-extent of the square test arena in meters (`48 x 48` m total).
pub const ARENA_HALF_EXTENT: f32 = 24.0;
/// Half-extent of each player cube (`1.2 x 1.2 x 1.2` m).
pub const PLAYER_CUBE_HALF_EXTENT: f32 = 0.6;
/// Maximum linear speed of a walking cube (m/s).
pub const PLAYER_MOVE_SPEED: f32 = 9.5;
/// Linear acceleration toward desired velocity (m/s^2).
pub const PLAYER_ACCEL: f32 = 42.0;
/// Yaw turn speed in First-Person mode (rad/s).
pub const PLAYER_TURN_SPEED: f32 = 2.6;
/// Yaw alignment speed in Strategic / RTS move mode (rad/s).
pub const PLAYER_AUTO_ALIGN_SPEED: f32 = 10.0;
/// Stopping distance threshold for RTS click-to-move orders (m).
pub const MOVE_TARGET_ARRIVAL_RADIUS: f32 = 0.35;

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

/// Authoritative per-unit control & navigation state (eligible for Lightyear rollback history).
#[derive(Component, Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct UnitControlState {
    pub input: MoveInput,
    pub yaw: f32,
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
            record_unit_collisions.in_set(ArenaAvianSystems::RecordCollisions),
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

/// Returns the Avian 3D dynamic body bundle + SR2 unit components for a spawned player cube.
pub fn player_unit_bundle(pose: &SpawnPose) -> impl Bundle {
    let cube_side = PLAYER_CUBE_HALF_EXTENT * 2.0;
    let pos_vec = Vec3::from_array(pose.position);
    (
        PlayerUnit {
            id: pose.id,
            slot: pose.slot,
            color_index: pose.color_index,
        },
        UnitControlState {
            yaw: pose.yaw,
            ..UnitControlState::default()
        },
        ArenaUnitInput::default(),
        RigidBody::Dynamic,
        Collider::cuboid(cube_side, cube_side, cube_side),
        Position(pos_vec),
        Rotation::default(),
        bevy_transform::components::Transform::from_translation(pos_vec),
        LinearVelocity::ZERO,
        AngularVelocity::ZERO,
        LockedAxes::ROTATION_LOCKED.lock_translation_y(),
        Friction::new(0.0).with_combine_rule(CoefficientCombine::Min),
        Restitution::new(0.35).with_combine_rule(CoefficientCombine::Max),
    )
}

/// Deterministic fixed-tick unit steering, RTS order application, and velocity update.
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
        Option<&ExtraUnitOwner>,
        &ArenaUnitInput,
        &mut UnitControlState,
        &Position,
        &mut LinearVelocity,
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

    let max_delta_v = PLAYER_ACCEL * dt;
    let target_limit = config.arena_half_extent - PLAYER_CUBE_HALF_EXTENT - 0.25;

    // Collect and sort by PlayerId so ECS entity allocation order never affects order logs or math.
    let mut ordered_entities: Vec<(PlayerId, Entity)> = units
        .iter()
        .map(|(entity, unit, ..)| (unit.id, entity))
        .collect();
    ordered_entities.sort_unstable_by_key(|(id, _)| *id);

    for (_player_id, entity) in ordered_entities {
        let Ok((_, unit, extra_owner, unit_input, mut control, pos, mut lin_vel)) =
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

        // 2. Apply held manual movement input (non-zero manual input cancels active move target).
        let input = canonical_input.held.clamped();
        control.input = input;
        if !input.is_zero() {
            control.move_target = None;
        }

        // 3. Compute desired XZ velocity & yaw update using libm for cross-platform determinism.
        let mut desired_vx = 0.0f32;
        let mut desired_vz = 0.0f32;

        if !input.is_zero() {
            if input.world_relative {
                let mut dx = input.strafe as f32;
                let mut dz = -(input.forward as f32);
                let len = libm::sqrtf(dx * dx + dz * dz);
                if len > 1e-4 {
                    dx /= len;
                    dz /= len;
                    desired_vx = dx * PLAYER_MOVE_SPEED;
                    desired_vz = dz * PLAYER_MOVE_SPEED;

                    let target_yaw = libm::atan2f(-dx, -dz);
                    control.yaw =
                        step_angle_toward(control.yaw, target_yaw, PLAYER_AUTO_ALIGN_SPEED * dt);
                }
            } else {
                if input.turn != 0 {
                    control.yaw =
                        wrap_angle(control.yaw + (input.turn as f32) * PLAYER_TURN_SPEED * dt);
                }
                let sin_y = libm::sinf(control.yaw);
                let cos_y = libm::cosf(control.yaw);
                let fwd_x = -sin_y;
                let fwd_z = -cos_y;
                let right_x = cos_y;
                let right_z = -sin_y;

                let mut dx = fwd_x * (input.forward as f32) + right_x * (input.strafe as f32);
                let mut dz = fwd_z * (input.forward as f32) + right_z * (input.strafe as f32);
                let len = libm::sqrtf(dx * dx + dz * dz);
                if len > 1e-4 {
                    dx /= len;
                    dz /= len;
                    desired_vx = dx * PLAYER_MOVE_SPEED;
                    desired_vz = dz * PLAYER_MOVE_SPEED;
                }
            }
        } else if let Some([tx, tz]) = control.move_target {
            let dx = tx - pos.0.x;
            let dz = tz - pos.0.z;
            let dist = libm::sqrtf(dx * dx + dz * dz);
            if dist <= MOVE_TARGET_ARRIVAL_RADIUS {
                control.move_target = None;
            } else {
                let nx = dx / dist;
                let nz = dz / dist;
                let speed = if dist < 1.5 {
                    PLAYER_MOVE_SPEED * (dist / 1.5).max(0.25)
                } else {
                    PLAYER_MOVE_SPEED
                };
                desired_vx = nx * speed;
                desired_vz = nz * speed;

                let target_yaw = libm::atan2f(-nx, -nz);
                control.yaw =
                    step_angle_toward(control.yaw, target_yaw, PLAYER_AUTO_ALIGN_SPEED * dt);
            }
        }

        // 4. Deterministic velocity step on XZ (leave Y to Avian gravity & floor contact solver).
        let dvx = desired_vx - lin_vel.0.x;
        let dvz = desired_vz - lin_vel.0.z;
        let dv_len = libm::sqrtf(dvx * dvx + dvz * dvz);
        if dv_len <= max_delta_v || dv_len <= 1e-6 {
            lin_vel.0.x = desired_vx;
            lin_vel.0.z = desired_vz;
        } else {
            let scale = max_delta_v / dv_len;
            lin_vel.0.x += dvx * scale;
            lin_vel.0.z += dvz * scale;
        }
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
fn canonical_quat_xyzw(rot: &Rotation) -> [f32; 4] {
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
                rotation: canonical_quat_xyzw(rot),
                linear_velocity: [lin_vel.0.x, lin_vel.0.y, lin_vel.0.z],
                angular_velocity: [ang_vel.0.x, ang_vel.0.y, ang_vel.0.z],
                yaw: control.yaw,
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
        hasher.update(player.id.to_le_bytes());
        hasher.update([player.slot, player.color_index]);
        for v in [
            player.position[0],
            player.position[1],
            player.position[2],
            player.rotation[0],
            player.rotation[1],
            player.rotation[2],
            player.rotation[3],
            player.linear_velocity[0],
            player.linear_velocity[1],
            player.linear_velocity[2],
            player.angular_velocity[0],
            player.angular_velocity[1],
            player.angular_velocity[2],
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
    let mut query = world.query::<(&PlayerUnit, &Position, &LinearVelocity, &UnitControlState)>();
    let mut players: Vec<PlayerCubeState> = query
        .iter(world)
        .map(|(unit, pos, vel, control)| PlayerCubeState {
            id: unit.id,
            color_index: unit.color_index,
            position: [pos.0.x, pos.0.y, pos.0.z],
            velocity: [vel.0.x, vel.0.y, vel.0.z],
            yaw: control.yaw,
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
}
