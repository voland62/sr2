//! Deterministic ECS + Avian 3D world checkpoint capture, verification, restoration,
//! and dynamic roster join/leave mutation for Phase 1.6 Task 1.6.3.
//!
//! Captures every simulation field that can influence future ticks (poses, rotations,
//! linear/angular velocities, yaw, held input, active `move_target`, order deduplication
//! ring, and `ArenaCollisionStats`) keyed strictly by stable `PlayerId` (never raw ECS
//! `Entity` IDs or visual `Transform`s).

use std::collections::BTreeSet;

use avian3d::prelude::*;
use bevy_ecs::prelude::*;
use bevy_math::{Quat, Vec3};
use rand_chacha::{
    ChaCha8Rng,
    rand_core::{Rng, SeedableRng},
};
use serde::{Deserialize, Serialize};
use sr2_protocol::{
    ArenaSnapshot, MoveInput, PLAYER_COLOR_PALETTE, PlayerCubeState, PlayerId,
};

use crate::{
    ArenaAvianConfig, ArenaCollisionStats, ArenaStepTick, ExtendedArenaSnapshot,
    ExtendedPlayerState, PLAYER_CUBE_HALF_EXTENT, PlayerUnit, RobotChassisParams, SpawnPose,
    UnitControlState, build_robot_unit_bundle, canonical_extended_snapshot_hash_hex,
    canonical_quat_xyzw, canonical_snapshot_hash_hex, heading_yaw_from_rotation,
    project_arena_snapshot, project_extended_arena_snapshot, quat_from_yaw,
    spawn_arena_static_geometry, wrap_angle,
};

/// Complete canonical per-player ECS + Avian 3D state needed for bit-exact epoch continuation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckpointPlayerState {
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
    #[serde(default)]
    pub colliding_with_players: Vec<PlayerId>,
}

/// Self-verifying deterministic ECS + Avian 3D world checkpoint at a confirmed gameplay tick.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArenaWorldCheckpoint {
    pub tick: u64,
    pub tick_rate_hz: u32,
    pub room_seed: u64,
    pub arena_half_extent: f32,
    pub collision_stats: ArenaCollisionStats,
    pub players: Vec<CheckpointPlayerState>,
    pub state_hash: String,
    pub extended_state_hash: String,
}

impl ArenaWorldCheckpoint {
    /// Projects this checkpoint to the public protocol [`ArenaSnapshot`] (sorted by `PlayerId`).
    pub fn to_arena_snapshot(&self) -> ArenaSnapshot {
        let mut players: Vec<PlayerCubeState> = self
            .players
            .iter()
            .map(|p| PlayerCubeState {
                id: p.id,
                color_index: p.color_index,
                position: p.position,
                velocity: p.linear_velocity,
                yaw: p.yaw,
                input: p.input,
                move_target: p.move_target,
            })
            .collect();
        players.sort_unstable_by_key(|p| p.id);
        ArenaSnapshot {
            tick: self.tick,
            tick_rate_hz: self.tick_rate_hz,
            room_seed: self.room_seed,
            arena_half_extent: self.arena_half_extent,
            players,
        }
    }

    /// Projects this checkpoint to [`ExtendedArenaSnapshot`] (sorted by `PlayerId`).
    pub fn to_extended_snapshot(&self) -> ExtendedArenaSnapshot {
        let mut players: Vec<ExtendedPlayerState> = self
            .players
            .iter()
            .map(|p| ExtendedPlayerState {
                id: p.id,
                slot: p.slot,
                color_index: p.color_index,
                position: p.position,
                rotation: p.rotation,
                linear_velocity: p.linear_velocity,
                angular_velocity: p.angular_velocity,
                yaw: p.yaw,
                body_yaw: p.body_yaw,
                aim_target_yaw: p.aim_target_yaw,
                input: p.input,
                move_target: p.move_target,
                last_applied_order_id: p.last_applied_order_id,
                recent_order_ids: p.recent_order_ids.clone(),
                colliding_with_players: p.colliding_with_players.clone(),
            })
            .collect();
        players.sort_unstable_by_key(|p| p.id);
        ExtendedArenaSnapshot {
            tick: self.tick,
            tick_rate_hz: self.tick_rate_hz,
            room_seed: self.room_seed,
            arena_half_extent: self.arena_half_extent,
            unit_contact_ticks: self.collision_stats.unit_contact_ticks,
            unit_contact_events: self.collision_stats.unit_contact_events,
            last_contact_tick: self.collision_stats.last_contact_tick,
            recent_contacts: self.collision_stats.recent_contacts.clone(),
            players,
        }
    }

    /// Sorted list of player IDs present in this checkpoint.
    pub fn roster(&self) -> Vec<PlayerId> {
        let mut ids: Vec<PlayerId> = self.players.iter().map(|p| p.id).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Recomputes canonical `state_hash` and `extended_state_hash` from the checkpoint contents.
    pub fn recompute_hashes(&mut self) {
        self.players.sort_unstable_by_key(|p| p.id);
        for (idx, player) in self.players.iter_mut().enumerate() {
            player.slot = u8::try_from(idx).expect("arena supports up to 256 deterministic slots");
        }
        self.state_hash = canonical_snapshot_hash_hex(&self.to_arena_snapshot());
        self.extended_state_hash = canonical_extended_snapshot_hash_hex(&self.to_extended_snapshot());
    }

    /// Verifies that embedded `state_hash` and `extended_state_hash` match the checkpoint data
    /// and that all player IDs are unique and finite.
    pub fn verify_integrity(&self) -> Result<(), String> {
        if self.tick_rate_hz == 0 || !self.arena_half_extent.is_finite() || self.arena_half_extent <= 0.0 {
            return Err(format!(
                "invalid checkpoint config: tick_rate_hz={} arena_half_extent={}",
                self.tick_rate_hz, self.arena_half_extent
            ));
        }
        let mut seen = BTreeSet::new();
        for p in &self.players {
            if !seen.insert(p.id) {
                return Err(format!("duplicate player_id {} in checkpoint", p.id));
            }
            let all_finite = p.position.iter().all(|v| v.is_finite())
                && p.rotation.iter().all(|v| v.is_finite())
                && p.linear_velocity.iter().all(|v| v.is_finite())
                && p.angular_velocity.iter().all(|v| v.is_finite())
                && p.yaw.is_finite()
                && p.body_yaw.is_finite()
                && p.aim_target_yaw.is_finite()
                && p.move_target
                    .is_none_or(|[x, z]| x.is_finite() && z.is_finite());
            if !all_finite {
                return Err(format!("non-finite numeric state for player {} in checkpoint", p.id));
            }
        }
        let expected_state = canonical_snapshot_hash_hex(&self.to_arena_snapshot());
        if self.state_hash != expected_state {
            return Err(format!(
                "checkpoint state_hash mismatch at tick {}: embedded={} computed={}",
                self.tick, self.state_hash, expected_state
            ));
        }
        let expected_ext = canonical_extended_snapshot_hash_hex(&self.to_extended_snapshot());
        if self.extended_state_hash != expected_ext {
            return Err(format!(
                "checkpoint extended_state_hash mismatch at tick {}: embedded={} computed={}",
                self.tick, self.extended_state_hash, expected_ext
            ));
        }
        Ok(())
    }
}

/// Captures a complete, self-verifying [`ArenaWorldCheckpoint`] from the live Bevy ECS + Avian world.
pub fn capture_world_checkpoint(world: &mut World, tick: u64) -> ArenaWorldCheckpoint {
    let config = *world.resource::<ArenaAvianConfig>();
    let stats = world
        .get_resource::<ArenaCollisionStats>()
        .cloned()
        .unwrap_or_default();
    let snap = project_arena_snapshot(world, tick);
    let ext = project_extended_arena_snapshot(world, tick);
    let state_hash = canonical_snapshot_hash_hex(&snap);
    let extended_state_hash = canonical_extended_snapshot_hash_hex(&ext);

    let players = ext
        .players
        .into_iter()
        .map(|p| CheckpointPlayerState {
            id: p.id,
            slot: p.slot,
            color_index: p.color_index,
            position: p.position,
            rotation: p.rotation,
            linear_velocity: p.linear_velocity,
            angular_velocity: p.angular_velocity,
            yaw: p.yaw,
            body_yaw: p.body_yaw,
            aim_target_yaw: p.aim_target_yaw,
            input: p.input,
            move_target: p.move_target,
            last_applied_order_id: p.last_applied_order_id,
            recent_order_ids: p.recent_order_ids,
            colliding_with_players: p.colliding_with_players,
        })
        .collect();

    ArenaWorldCheckpoint {
        tick,
        tick_rate_hz: config.tick_rate_hz,
        room_seed: config.room_seed,
        arena_half_extent: config.arena_half_extent,
        collision_stats: stats,
        players,
        state_hash,
        extended_state_hash,
    }
}

/// Picks the lowest unused palette color index, falling back to `fallback_slot % palette_len`.
pub fn pick_unused_color_index(existing_colors: &[u8], fallback_slot: usize) -> u8 {
    let used: BTreeSet<u8> = existing_colors.iter().copied().collect();
    for idx in 0..PLAYER_COLOR_PALETTE.len() {
        let candidate = idx as u8;
        if !used.contains(&candidate) {
            return candidate;
        }
    }
    (fallback_slot % PLAYER_COLOR_PALETTE.len()) as u8
}

/// Computes a deterministic non-overlapping spawn pose for a late-joining or rejoining player,
/// preserving all existing players' positions and colors.
pub fn compute_dynamic_join_spawn_pose(
    room_seed: u64,
    arena_half_extent: f32,
    epoch: u64,
    new_player_id: PlayerId,
    existing_players: &[CheckpointPlayerState],
) -> SpawnPose {
    let spawn_span = (arena_half_extent - 5.0).max(4.0);
    let min_dist_sq = 3.5 * 3.5;
    let contract_target = [8.0f32, -6.0f32];
    let contract_clearance_sq = 2.5 * 2.5;

    let seed = room_seed
        .wrapping_add(new_player_id.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .wrapping_add(epoch.wrapping_mul(0xBF58_476D_1CE4_E5B9));
    let mut rng = ChaCha8Rng::seed_from_u64(seed);

    let mut best = (0.0f32, 0.0f32);
    for _ in 0..64 {
        let rx = ((rng.next_u32() % 2001) as i32 - 1000) as f32 / 1000.0;
        let rz = ((rng.next_u32() % 2001) as i32 - 1000) as f32 / 1000.0;
        let x = rx * spawn_span;
        let z = rz * spawn_span;
        best = (x, z);

        let too_close_to_player = existing_players.iter().any(|p| {
            let dx = p.position[0] - x;
            let dz = p.position[2] - z;
            dx * dx + dz * dz < min_dist_sq
        });
        let c_dx = x - contract_target[0];
        let c_dz = z - contract_target[1];
        let too_close_to_contract = c_dx * c_dx + c_dz * c_dz < contract_clearance_sq;

        if !too_close_to_player && !too_close_to_contract {
            break;
        }
    }

    let yaw = if best.0 * best.0 + best.1 * best.1 > 0.25 {
        libm::atan2f(best.0, best.1)
    } else {
        0.0
    };

    let existing_colors: Vec<u8> = existing_players.iter().map(|p| p.color_index).collect();
    let color_index = pick_unused_color_index(&existing_colors, existing_players.len());
    let slot = u8::try_from(existing_players.len()).expect("arena supports up to 256 slots");

    SpawnPose {
        id: new_player_id,
        slot,
        color_index,
        position: [best.0, PLAYER_CUBE_HALF_EXTENT, best.1],
        yaw: wrap_angle(yaw),
    }
}

/// Applies deterministic membership additions and removals to a confirmed checkpoint for
/// transitioning into `target_epoch`, preserving existing players' physics, orders, dedup
/// rings, and colors, then recomputing canonical hashes.
pub fn apply_roster_changes_to_checkpoint(
    base: &ArenaWorldCheckpoint,
    target_epoch: u64,
    added_players: &[PlayerId],
    removed_players: &[PlayerId],
) -> ArenaWorldCheckpoint {
    let mut next = base.clone();
    let removed_set: BTreeSet<PlayerId> = removed_players.iter().copied().collect();

    if !removed_set.is_empty() {
        next.players.retain(|p| !removed_set.contains(&p.id));
        for p in &mut next.players {
            p.colliding_with_players
                .retain(|other| !removed_set.contains(other));
        }
    }

    let mut sorted_added: Vec<PlayerId> = added_players.to_vec();
    sorted_added.sort_unstable();
    sorted_added.dedup();
    for new_id in sorted_added {
        if next.players.iter().any(|p| p.id == new_id) {
            continue;
        }
        let pose = compute_dynamic_join_spawn_pose(
            next.room_seed,
            next.arena_half_extent,
            target_epoch,
            new_id,
            &next.players,
        );
        let spawn_rot = Rotation(quat_from_yaw(pose.yaw));
        next.players.push(CheckpointPlayerState {
            id: pose.id,
            slot: pose.slot,
            color_index: pose.color_index,
            position: pose.position,
            rotation: canonical_quat_xyzw(&spawn_rot),
            linear_velocity: [0.0, 0.0, 0.0],
            angular_velocity: [0.0, 0.0, 0.0],
            yaw: pose.yaw,
            body_yaw: pose.yaw,
            aim_target_yaw: pose.yaw,
            input: MoveInput::default(),
            move_target: None,
            last_applied_order_id: None,
            recent_order_ids: Vec::new(),
            colliding_with_players: Vec::new(),
        });
    }

    next.recompute_hashes();
    next
}

/// Builds the full Bevy ECS + Avian 3D robot bundle restored from a [`CheckpointPlayerState`]
/// using the exact same shared factory as initial spawn.
pub fn player_unit_bundle_from_checkpoint(state: &CheckpointPlayerState) -> impl Bundle {
    let params = RobotChassisParams::default();
    let pos_vec = Vec3::from_array(state.position);
    let rot_quat = Quat::from_xyzw(
        state.rotation[0],
        state.rotation[1],
        state.rotation[2],
        state.rotation[3],
    );
    let len_sq = rot_quat.length_squared();
    let rot = if (len_sq - 1.0).abs() < 1e-4 {
        Rotation(rot_quat)
    } else if len_sq > 1e-6 {
        Rotation(rot_quat.normalize())
    } else {
        Rotation(quat_from_yaw(state.yaw))
    };
    let physical_yaw = heading_yaw_from_rotation(&rot);

    let mut control = UnitControlState {
        input: state.input,
        yaw: physical_yaw,
        body_yaw: wrap_angle(state.body_yaw),
        aim_target_yaw: wrap_angle(state.aim_target_yaw),
        move_target: state.move_target,
        ..UnitControlState::default()
    };
    for &oid in &state.recent_order_ids {
        control.record_applied_order(oid);
    }
    if let Some(last_oid) = state.last_applied_order_id {
        control.last_applied_order_id = Some(last_oid);
    }

    build_robot_unit_bundle(
        PlayerUnit {
            id: state.id,
            slot: state.slot,
            color_index: state.color_index,
        },
        control,
        pos_vec,
        rot,
        LinearVelocity(Vec3::from_array(state.linear_velocity)),
        AngularVelocity(Vec3::from_array(state.angular_velocity)),
        params,
    )
}

/// Restores static arena geometry, `ArenaCollisionStats`, `ArenaStepTick`, and all player units
/// from an [`ArenaWorldCheckpoint`] into a fresh Bevy ECS + Avian world (sorted by `PlayerId`).
pub fn restore_world_from_checkpoint(
    world: &mut World,
    checkpoint: &ArenaWorldCheckpoint,
) -> Vec<(PlayerId, Entity)> {
    world.insert_resource(ArenaAvianConfig {
        tick_rate_hz: checkpoint.tick_rate_hz,
        room_seed: checkpoint.room_seed,
        arena_half_extent: checkpoint.arena_half_extent,
    });
    world.insert_resource(ArenaStepTick(checkpoint.tick));
    world.insert_resource(checkpoint.collision_stats.clone());

    let mut ordered = checkpoint.players.clone();
    ordered.sort_unstable_by_key(|p| p.id);

    let mut spawned = Vec::with_capacity(ordered.len());
    {
        let mut commands = world.commands();
        spawn_arena_static_geometry(&mut commands, checkpoint.arena_half_extent);
        for player in &ordered {
            let e = commands.spawn(player_unit_bundle_from_checkpoint(player)).id();
            spawned.push((player.id, e));
        }
    }
    world.flush();
    spawned
}

#[cfg(test)]
mod tests {
    mod chassis;

    use std::time::Duration;

    use bevy_app::App;
    use bevy_time::{Fixed, Time, TimeUpdateStrategy};
    use sr2_protocol::{TickInput, TickOrder};

    use super::*;
    use crate::{
        AppliedOrderLog, ArenaAvianPlugin, ArenaUnitInput, compute_spawn_poses, player_unit_bundle,
    };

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

    fn set_inputs(app: &mut App, inputs: &[(PlayerId, TickInput)]) {
        let mut q = app.world_mut().query::<(&PlayerUnit, &mut ArenaUnitInput)>();
        for (u, mut inp) in q.iter_mut(app.world_mut()) {
            if let Some((_, ti)) = inputs.iter().find(|(id, _)| *id == u.id) {
                inp.tick_input = ti.clone();
            } else {
                inp.tick_input = TickInput::empty();
            }
        }
    }

    #[test]
    fn checkpoint_restore_and_dynamic_join_leave_are_bit_exact() {
        let seed = 0xCAFE_1630;
        let hz = 30;
        let mut app_a = build_standalone_app(hz, seed);
        let poses = compute_spawn_poses(seed, crate::ARENA_HALF_EXTENT, &[1001, 1002]);
        {
            let mut commands = app_a.world_mut().commands();
            spawn_arena_static_geometry(&mut commands, crate::ARENA_HALF_EXTENT);
            for p in &poses {
                commands.spawn(player_unit_bundle(p));
            }
        }
        app_a.world_mut().flush();

        // Advance 25 ticks with active RTS move orders so both players are moving & colliding.
        for t in 1..=25u64 {
            let mut in_a = TickInput::empty();
            let mut in_b = TickInput::empty();
            if t == 2 {
                in_a.orders.push(TickOrder::move_primary(101, [0.0, 0.0]));
                in_b.orders.push(TickOrder::move_primary(201, [0.0, 0.0]));
            }
            set_inputs(&mut app_a, &[(1001, in_a), (1002, in_b)]);
            app_a.update();
        }

        let cp = capture_world_checkpoint(app_a.world_mut(), 25);
        cp.verify_integrity().expect("checkpoint integrity");
        assert_eq!(cp.roster(), vec![1001, 1002]);

        // Tamper detection must catch any modified field.
        let mut tampered = cp.clone();
        tampered.players[0].linear_velocity[0] += 0.5;
        assert!(tampered.verify_integrity().is_err());

        // Dynamic join of player 1003 in epoch 2 preserves 1001 & 1002 exact state & colors.
        let cp_epoch2 = apply_roster_changes_to_checkpoint(&cp, 2, &[1003], &[]);
        cp_epoch2.verify_integrity().expect("epoch 2 checkpoint integrity");
        assert_eq!(cp_epoch2.roster(), vec![1001, 1002, 1003]);
        let colors: BTreeSet<u8> = cp_epoch2.players.iter().map(|p| p.color_index).collect();
        assert_eq!(colors.len(), 3, "all 3 players must have distinct colors");

        // Restore two independent worlds from cp_epoch2 and step 20 more ticks including re-sending
        // old order 101 (must be deduplicated because recent_order_ids was restored!).
        let mut world_1 = build_standalone_app(hz, seed);
        let mut world_2 = build_standalone_app(hz, seed);
        restore_world_from_checkpoint(world_1.world_mut(), &cp_epoch2);
        restore_world_from_checkpoint(world_2.world_mut(), &cp_epoch2);

        for step in 1..=20u64 {
            let mut in_a = TickInput::empty();
            let mut in_c = TickInput::empty();
            // Frame 1 in Bevy TimePlugin initializes delta=0; submit orders on step 2 so
            // step_arena_units executes with dt > 0.
            if step == 2 {
                // Re-inject already applied order 101: must be ignored via restored dedup ring!
                in_a.orders.push(TickOrder::move_primary(101, [5.0, 5.0]));
                in_c.orders.push(TickOrder::move_primary(301, [-2.0, 3.0]));
            }
            set_inputs(&mut world_1, &[(1001, in_a.clone()), (1003, in_c.clone())]);
            set_inputs(&mut world_2, &[(1001, in_a), (1003, in_c)]);
            world_1.update();
            world_2.update();

            let tick = 25 + step;
            let s1 = project_arena_snapshot(world_1.world_mut(), tick);
            let s2 = project_arena_snapshot(world_2.world_mut(), tick);
            let e1 = project_extended_arena_snapshot(world_1.world_mut(), tick);
            let e2 = project_extended_arena_snapshot(world_2.world_mut(), tick);
            assert_eq!(canonical_snapshot_hash_hex(&s1), canonical_snapshot_hash_hex(&s2));
            assert_eq!(
                canonical_extended_snapshot_hash_hex(&e1),
                canonical_extended_snapshot_hash_hex(&e2)
            );
        }

        // Order 101 must NOT appear in AppliedOrderLog; only new order 301 was applied.
        let applied_1 = world_1.world_mut().resource_mut::<AppliedOrderLog>().drain_all();
        assert_eq!(applied_1.len(), 1);
        assert_eq!(applied_1[0].order_id, 301);

        // Dynamic removal of host 1001 in epoch 3 preserves 1002 & 1003 cleanly.
        let cp_after = capture_world_checkpoint(world_1.world_mut(), 45);
        let cp_epoch3 = apply_roster_changes_to_checkpoint(&cp_after, 3, &[], &[1001]);
        cp_epoch3.verify_integrity().expect("epoch 3 checkpoint integrity");
        assert_eq!(cp_epoch3.roster(), vec![1002, 1003]);
    }

    #[test]
    fn checkpoint_restore_is_bit_exact_during_active_wall_and_unit_contacts() {
        let seed = 0x5741_4C4C;
        let hz = 30;
        let mut live = build_standalone_app(hz, seed);

        // Place cube 1002 right beside the +X perimeter wall (x=24.0, cube half=0.6 => contact at x=23.4)
        // and cube 1001 right behind it so both press into each other and bounce off the +X wall.
        let poses = [
            SpawnPose {
                id: 1001,
                slot: 0,
                color_index: 0,
                position: [21.6, crate::PLAYER_CUBE_HALF_EXTENT, 0.0],
                yaw: 0.0,
            },
            SpawnPose {
                id: 1002,
                slot: 1,
                color_index: 1,
                position: [23.0, crate::PLAYER_CUBE_HALF_EXTENT, 0.0],
                yaw: 0.0,
            },
        ];
        {
            let mut commands = live.world_mut().commands();
            spawn_arena_static_geometry(&mut commands, crate::ARENA_HALF_EXTENT);
            for p in &poses {
                commands.spawn(player_unit_bundle(p));
            }
        }
        live.world_mut().flush();

        let press_right = TickInput {
            held: MoveInput {
                forward: 0,
                strafe: 1,
                turn: 0,
                world_relative: true,
                aim_yaw_q: None,
            },
            orders: Vec::new(),
        };

        // Prime Bevy TimePlugin frame 0 (dt=0, does not step FixedUpdate) so ArenaStepTick == t,
        // then drive both cubes hard into the +X wall and into each other.
        live.update();
        let mut snapshots_by_tick: Vec<(u64, ArenaWorldCheckpoint)> = Vec::new();
        for t in 1..=25u64 {
            set_inputs(
                &mut live,
                &[(1001, press_right.clone()), (1002, press_right.clone())],
            );
            live.update();
            let cp = capture_world_checkpoint(live.world_mut(), t);
            snapshots_by_tick.push((t, cp));
        }

        let live_stats = live.world().resource::<ArenaCollisionStats>().clone();
        assert!(
            live_stats.unit_contact_ticks > 0,
            "test must actually exercise active unit-vs-unit + wall contact"
        );

        // For every tick during active contact/bounce (ticks 5..=20), restoring the checkpoint
        // into a completely fresh App and stepping 5 ticks MUST match the live continuous world
        // bit-for-bit on BOTH state_hash and extended_state_hash!
        for base_idx in 4..20usize {
            let (base_tick, ref base_cp) = snapshots_by_tick[base_idx];
            let mut fresh = build_standalone_app(hz, seed);
            restore_world_from_checkpoint(fresh.world_mut(), base_cp);
            // Prime TimePlugin frame 0 (dt=0, does not step FixedUpdate).
            fresh.update();

            for offset in 1..=5usize {
                let (expected_tick, ref expected_cp) = snapshots_by_tick[base_idx + offset];
                set_inputs(
                    &mut fresh,
                    &[(1001, press_right.clone()), (1002, press_right.clone())],
                );
                fresh.update();
                let replayed_cp = capture_world_checkpoint(fresh.world_mut(), expected_tick);
                assert_eq!(
                    replayed_cp.state_hash, expected_cp.state_hash,
                    "state_hash diverged replaying from base_tick={base_tick} to tick={expected_tick}: replayed={:?} expected={:?}",
                    replayed_cp.players, expected_cp.players
                );
                assert_eq!(
                    replayed_cp.extended_state_hash, expected_cp.extended_state_hash,
                    "extended_state_hash diverged replaying from base_tick={base_tick} to tick={expected_tick}: replayed={:?} expected={:?}",
                    replayed_cp.to_extended_snapshot(),
                    expected_cp.to_extended_snapshot()
                );
            }
        }
    }
}
