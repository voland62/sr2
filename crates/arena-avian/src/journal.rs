//! Deterministic command-journal replay & controlled extra-unit spawning (Phase 1.6 Task 1.6.6).
//!
//! Used to verify bit-exact SHA-256 parity across platforms (Native Linux x86_64 vs Browser WASM)
//! from the exact same saved command journal, and to scale simulated Avian unit count
//! independently of peer count.

use std::collections::BTreeMap;
use std::time::Duration;

use bevy_app::App;
use bevy_ecs::prelude::*;
use bevy_time::{Fixed, Time, TimeUpdateStrategy};
use rand_chacha::{
    ChaCha8Rng,
    rand_core::{Rng, SeedableRng},
};
use serde::{Deserialize, Serialize};
use sr2_protocol::{PLAYER_COLOR_PALETTE, PlayerId, TickInput};

use crate::{
    ARENA_HALF_EXTENT, ArenaAvianConfig, ArenaAvianPlugin, ArenaCollisionStats, ArenaUnitInput,
    PLAYER_CUBE_HALF_EXTENT, PlayerUnit, SpawnPose, canonical_extended_snapshot_hash_hex,
    canonical_snapshot_hash_hex, compute_spawn_poses, player_unit_bundle, project_arena_snapshot,
    project_extended_arena_snapshot, spawn_arena_static_geometry, wrap_angle,
};

/// Base gameplay ID for deterministic extra controlled units (`id = EXTRA_UNIT_ID_BASE + idx`).
/// Separated cleanly from human player IDs so player count and unit count scale independently.
pub const EXTRA_UNIT_ID_BASE: PlayerId = 10_000_000;

/// Links an extra simulated dynamic unit cube to the owning player whose `TickInput` drives it.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtraUnitOwner(pub PlayerId);

/// Computes deterministic non-overlapping spawn poses for `extra_units` additional controlled
/// Avian cubes owned cyclically by `owner_ids` (sorted ascending).
pub fn compute_extra_unit_poses(
    room_seed: u64,
    arena_half_extent: f32,
    owner_ids: &[PlayerId],
    existing_poses: &[SpawnPose],
    extra_units: usize,
) -> Vec<(PlayerId, SpawnPose)> {
    if extra_units == 0 || owner_ids.is_empty() {
        return Vec::new();
    }
    let mut owners = owner_ids.to_vec();
    owners.sort_unstable();
    owners.dedup();

    let spawn_span = (arena_half_extent - 2.5).max(4.0);
    let min_dist_sq = 1.65 * 1.65;

    let mut occupied: Vec<(f32, f32)> = existing_poses
        .iter()
        .map(|p| (p.position[0], p.position[2]))
        .collect();
    let mut out = Vec::with_capacity(extra_units);

    for idx in 0..extra_units {
        let unit_id = EXTRA_UNIT_ID_BASE + (idx as u64);
        let owner_id = owners[idx % owners.len()];
        let owner_idx = idx % owners.len();
        let seed = room_seed
            .wrapping_add(unit_id.wrapping_mul(0xD1B5_4A32_D192_ED03))
            .wrapping_add((idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut rng = ChaCha8Rng::seed_from_u64(seed);

        let mut best = (0.0f32, 0.0f32);
        for _ in 0..48 {
            let rx = ((rng.next_u32() % 2001) as i32 - 1000) as f32 / 1000.0;
            let rz = ((rng.next_u32() % 2001) as i32 - 1000) as f32 / 1000.0;
            let x = rx * spawn_span;
            let z = rz * spawn_span;
            best = (x, z);

            let too_close = occupied.iter().any(|&(ox, oz)| {
                let dx = ox - x;
                let dz = oz - z;
                dx * dx + dz * dz < min_dist_sq
            });
            if !too_close {
                break;
            }
        }
        occupied.push(best);
        let yaw = if best.0 * best.0 + best.1 * best.1 > 0.25 {
            libm::atan2f(best.0, best.1)
        } else {
            0.0
        };
        let slot = ((existing_poses.len() + idx) % 256) as u8;
        let color_index = (owner_idx % PLAYER_COLOR_PALETTE.len()) as u8;
        out.push((
            owner_id,
            SpawnPose {
                id: unit_id,
                slot,
                color_index,
                position: [best.0, PLAYER_CUBE_HALF_EXTENT, best.1],
                yaw: wrap_angle(yaw),
            },
        ));
    }
    out
}

/// Serializable command journal specification replayed identically on Native Linux and WebAssembly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArenaJournalSpec {
    pub room_seed: u64,
    pub tick_rate_hz: u32,
    #[serde(default = "default_arena_half_extent")]
    pub arena_half_extent: f32,
    pub roster: Vec<PlayerId>,
    #[serde(default)]
    pub extra_units: usize,
    pub end_tick: u64,
    /// Per-tick per-player canonical inputs (missing ticks/players default to `TickInput::empty()`).
    pub inputs_by_tick: BTreeMap<u64, BTreeMap<PlayerId, TickInput>>,
}

fn default_arena_half_extent() -> f32 {
    ARENA_HALF_EXTENT
}

impl ArenaJournalSpec {
    /// Check the bounded replay format before allocating the ECS world and per-tick traces.
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=240).contains(&self.tick_rate_hz) || !(1..=100_000).contains(&self.end_tick) {
            return Err("invalid tick rate or replay length".into());
        }
        if self.roster.is_empty()
            || self.roster.len().saturating_add(self.extra_units) > 256
            || self.roster.windows(2).any(|p| p[0] >= p[1])
            || self.roster.iter().any(|&id| {
                (EXTRA_UNIT_ID_BASE..EXTRA_UNIT_ID_BASE + self.extra_units as u64).contains(&id)
            })
        {
            return Err("expected sorted unique player IDs and 1..=256 distinct units".into());
        }
        if !self.arena_half_extent.is_finite() || self.arena_half_extent <= PLAYER_CUBE_HALF_EXTENT
        {
            return Err("invalid arena extent".into());
        }
        for (tick, players) in &self.inputs_by_tick {
            if *tick == 0
                || *tick > self.end_tick
                || players.keys().any(|id| !self.roster.contains(id))
            {
                return Err(format!("unexpected input tick or player at tick {tick}"));
            }
        }
        Ok(())
    }
}

/// Per-tick canonical digest produced by [`replay_arena_journal`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArenaJournalTickDigest {
    pub tick: u64,
    pub state_hash: String,
    pub extended_state_hash: String,
    pub unit_contact_ticks: u64,
}

/// Full output of replaying an [`ArenaJournalSpec`] on a target platform (Linux x86_64 or WASM).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArenaJournalReplayResult {
    pub platform: String,
    pub tick_rate_hz: u32,
    pub room_seed: u64,
    pub end_tick: u64,
    pub unit_count: usize,
    pub ticks: Vec<ArenaJournalTickDigest>,
    pub final_state_hash: String,
    pub final_extended_state_hash: String,
}

/// Replays a saved command journal deterministically in a standalone headless Bevy ECS + Avian 3D
/// world (identical code path on Native Linux and `wasm32-unknown-unknown`).
pub fn replay_arena_journal(platform: &str, spec: &ArenaJournalSpec) -> ArenaJournalReplayResult {
    let hz = spec.tick_rate_hz.clamp(1, 240);
    let mut app = App::new();
    app.insert_resource(ArenaAvianConfig {
        tick_rate_hz: hz,
        room_seed: spec.room_seed,
        arena_half_extent: spec.arena_half_extent,
    });
    app.insert_resource(Time::<Fixed>::from_hz(f64::from(hz)));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / f64::from(hz),
    )));
    app.add_plugins(ArenaAvianPlugin::standalone());
    app.finish();
    app.cleanup();

    let poses = compute_spawn_poses(spec.room_seed, spec.arena_half_extent, &spec.roster);
    let extra = compute_extra_unit_poses(
        spec.room_seed,
        spec.arena_half_extent,
        &spec.roster,
        &poses,
        spec.extra_units,
    );
    let unit_count = poses.len() + extra.len();
    {
        let mut commands = app.world_mut().commands();
        spawn_arena_static_geometry(&mut commands, spec.arena_half_extent);
        for pose in &poses {
            commands.spawn(player_unit_bundle(pose));
        }
        for (owner, pose) in &extra {
            commands.spawn((player_unit_bundle(pose), ExtraUnitOwner(*owner)));
        }
    }
    app.world_mut().flush();

    // Prime Bevy TimePlugin frame 0 (dt=0, does not step FixedUpdate) so ArenaStepTick == tick.
    app.update();

    let mut ticks = Vec::with_capacity(spec.end_tick as usize);
    for tick in 1..=spec.end_tick {
        let tick_inputs = spec.inputs_by_tick.get(&tick);
        {
            let world = app.world_mut();
            let mut q =
                world.query::<(&PlayerUnit, Option<&ExtraUnitOwner>, &mut ArenaUnitInput)>();
            for (unit, owner, mut arena_inp) in q.iter_mut(world) {
                let driver = owner.map_or(unit.id, |o| o.0);
                let mut resolved = tick_inputs
                    .and_then(|m| m.get(&driver))
                    .cloned()
                    .unwrap_or_else(TickInput::empty);
                // Re-target owner orders onto extra controlled units so all player units respond.
                if owner.is_some() {
                    for order in &mut resolved.orders {
                        if order.units.is_empty() || order.units.contains(&driver) {
                            order.units = vec![unit.id];
                        }
                    }
                }
                arena_inp.tick_input = resolved;
            }
        }
        app.update();

        assert_eq!(app.world().resource::<crate::ArenaStepTick>().0, tick);
        let snap = project_arena_snapshot(app.world_mut(), tick);
        let ext = project_extended_arena_snapshot(app.world_mut(), tick);
        let state_hash = canonical_snapshot_hash_hex(&snap);
        let extended_state_hash = canonical_extended_snapshot_hash_hex(&ext);
        let unit_contact_ticks = app
            .world()
            .get_resource::<ArenaCollisionStats>()
            .map_or(0, |s| s.unit_contact_ticks);
        ticks.push(ArenaJournalTickDigest {
            tick,
            state_hash,
            extended_state_hash,
            unit_contact_ticks,
        });
    }

    let final_state_hash = ticks
        .last()
        .map(|t| t.state_hash.clone())
        .unwrap_or_default();
    let final_extended_state_hash = ticks
        .last()
        .map(|t| t.extended_state_hash.clone())
        .unwrap_or_default();

    ArenaJournalReplayResult {
        platform: platform.to_string(),
        tick_rate_hz: hz,
        room_seed: spec.room_seed,
        end_tick: spec.end_tick,
        unit_count,
        ticks,
        final_state_hash,
        final_extended_state_hash,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sr2_protocol::{MoveInput, TickOrder};

    #[test]
    fn journal_replay_is_bit_exact_and_scales_extra_units_deterministically() {
        let mut inputs = BTreeMap::new();
        let mut t2 = BTreeMap::new();
        t2.insert(
            1001,
            TickInput {
                held: MoveInput::default(),
                orders: vec![TickOrder::move_primary(101, [0.0, 0.0])],
            },
        );
        t2.insert(
            1002,
            TickInput {
                held: MoveInput {
                    forward: 1,
                    strafe: 0,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
                orders: Vec::new(),
            },
        );
        inputs.insert(2, t2);
        let mut t10 = BTreeMap::new();
        t10.insert(
            1001,
            TickInput {
                held: MoveInput::default(),
                orders: vec![TickOrder::cancel_primary(102)],
            },
        );
        inputs.insert(10, t10);

        let spec = ArenaJournalSpec {
            room_seed: 12345,
            tick_rate_hz: 30,
            arena_half_extent: ARENA_HALF_EXTENT,
            roster: vec![1001, 1002],
            extra_units: 14,
            end_tick: 25,
            inputs_by_tick: inputs,
        };

        let run1 = replay_arena_journal("linux-a", &spec);
        let run2 = replay_arena_journal("linux-b", &spec);
        assert_eq!(run1.unit_count, 16);
        assert_eq!(run1.ticks.len(), 25);
        assert_eq!(run1.ticks, run2.ticks);
        assert_eq!(run1.final_state_hash, run2.final_state_hash);
        assert_eq!(
            run1.final_extended_state_hash,
            run2.final_extended_state_hash
        );
    }
}
