use std::collections::BTreeMap;
use std::f32::consts::{PI, TAU};

use rand_chacha::{
    ChaCha8Rng,
    rand_core::{Rng, SeedableRng},
};
use sha2::{Digest, Sha256};
use sr2_protocol::{
    ArenaSnapshot, MoveInput, PLAYER_COLOR_PALETTE, PlayerCubeState, PlayerId, fnv1a_64,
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

/// Deterministic, headless Phase 1 Walking Cube arena simulation.
///
/// Strict determinism invariants:
/// - Uses `BTreeMap<PlayerId, PlayerCubeState>` (never `HashMap`).
/// - Uses `libm` math (`sinf`, `cosf`, `atan2f`, `sqrtf`) instead of `std` float trig.
/// - Uses `ChaCha8Rng` with integer-derived coordinates for cross-platform spawns.
/// - No hard cap on player count (supports 6+ peers seamlessly).
#[derive(Debug, Clone)]
pub struct ArenaSim {
    pub tick: u64,
    pub tick_rate_hz: u32,
    pub dt: f32,
    pub room_seed: u64,
    pub arena_half_extent: f32,
    players: BTreeMap<PlayerId, PlayerCubeState>,
}

impl ArenaSim {
    pub fn new(tick_rate_hz: u32, room_seed: u64) -> Self {
        let clamped_hz = tick_rate_hz.clamp(1, 240);
        Self {
            tick: 0,
            tick_rate_hz: clamped_hz,
            dt: 1.0 / clamped_hz as f32,
            room_seed,
            arena_half_extent: ARENA_HALF_EXTENT,
            players: BTreeMap::new(),
        }
    }

    pub fn for_room(tick_rate_hz: u32, room_id: &str) -> Self {
        Self::new(tick_rate_hz, fnv1a_64(room_id.as_bytes()))
    }

    pub fn set_tick_rate(&mut self, tick_rate_hz: u32) {
        let clamped_hz = tick_rate_hz.clamp(1, 240);
        self.tick_rate_hz = clamped_hz;
        self.dt = 1.0 / clamped_hz as f32;
    }

    pub fn players(&self) -> &BTreeMap<PlayerId, PlayerCubeState> {
        &self.players
    }

    pub fn player(&self, id: PlayerId) -> Option<&PlayerCubeState> {
        self.players.get(&id)
    }

    pub fn player_count(&self) -> usize {
        self.players.len()
    }

    /// Deterministically spawns a player cube with a unique color (cycling past palette size)
    /// at a random non-overlapping position inside the square arena.
    ///
    /// If the player already exists, returns a reference to their existing state.
    pub fn spawn_player(&mut self, id: PlayerId) -> &PlayerCubeState {
        if self.players.contains_key(&id) {
            return self.players.get(&id).expect("checked contains_key");
        }

        let color_index = self.next_color_index();
        let (x, z, yaw) = self.pick_spawn_pose(id);

        let state = PlayerCubeState {
            id,
            color_index,
            position: [x, PLAYER_CUBE_HALF_EXTENT, z],
            velocity: [0.0, 0.0, 0.0],
            yaw,
            input: MoveInput::default(),
            move_target: None,
        };
        self.players.insert(id, state);
        self.players.get(&id).expect("just inserted")
    }

    /// Removes a player cube from the arena (e.g. on peer disconnect).
    pub fn remove_player(&mut self, id: PlayerId) -> bool {
        self.players.remove(&id).is_some()
    }

    /// Sets the active movement input for `id`. Non-zero manual input cancels an active RTS move target.
    pub fn set_player_input(&mut self, id: PlayerId, input: MoveInput) {
        if let Some(player) = self.players.get_mut(&id) {
            let clamped = input.clamped();
            player.input = clamped;
            if !clamped.is_zero() {
                player.move_target = None;
            }
        }
    }

    /// Assigns an RTS click-to-move destination clamped to the playable square arena.
    pub fn set_move_target(&mut self, id: PlayerId, target_x: f32, target_z: f32) {
        let limit = self.arena_half_extent - PLAYER_CUBE_HALF_EXTENT - 0.25;
        if let Some(player) = self.players.get_mut(&id) {
            player.move_target = Some([target_x.clamp(-limit, limit), target_z.clamp(-limit, limit)]);
        }
    }

    /// Test-only hook (compiled solely when `feature = "test-hooks"` is enabled by harnesses)
    /// that injects a controlled local XZ position perturbation to verify divergence detection.
    #[cfg(feature = "test-hooks")]
    pub fn test_inject_player_position_delta(&mut self, id: PlayerId, dx: f32, dz: f32) -> bool {
        let limit = self.arena_half_extent - PLAYER_CUBE_HALF_EXTENT;
        if let Some(player) = self.players.get_mut(&id) {
            player.position[0] = (player.position[0] + dx).clamp(-limit, limit);
            player.position[2] = (player.position[2] + dz).clamp(-limit, limit);
            true
        } else {
            false
        }
    }

    /// Reconciles a remote peer's input and pose hint received over WebRTC.
    ///
    /// Keeps remote movement smooth at 15 Hz while preventing permanent drift caused by packet latency.
    pub fn apply_remote_input_update(
        &mut self,
        id: PlayerId,
        input: MoveInput,
        position: [f32; 3],
        velocity: [f32; 3],
        yaw: f32,
    ) {
        if !self.players.contains_key(&id) {
            self.spawn_player(id);
        }
        let limit = self.arena_half_extent - PLAYER_CUBE_HALF_EXTENT;
        if let Some(player) = self.players.get_mut(&id) {
            let clamped = input.clamped();
            player.input = clamped;
            if !clamped.is_zero() {
                player.move_target = None;
            }

            let target_x = position[0].clamp(-limit, limit);
            let target_z = position[2].clamp(-limit, limit);
            let dx = target_x - player.position[0];
            let dz = target_z - player.position[2];
            let err_sq = dx * dx + dz * dz;
            let dyaw = wrap_angle(yaw - player.yaw);

            if err_sq > 6.25 {
                // Large divergence (> 2.5 m): snap cleanly to authoritative remote pose
                player.position = [target_x, PLAYER_CUBE_HALF_EXTENT, target_z];
                player.velocity = [velocity[0], 0.0, velocity[2]];
                player.yaw = wrap_angle(yaw);
            } else if err_sq > 0.0025 || dyaw.abs() > 0.005 {
                // Small latency jitter: blend smoothly toward remote pose
                let blend = 0.45;
                player.position[0] += dx * blend;
                player.position[2] += dz * blend;
                player.position[1] = PLAYER_CUBE_HALF_EXTENT;
                player.velocity[0] += (velocity[0] - player.velocity[0]) * 0.5;
                player.velocity[2] += (velocity[2] - player.velocity[2]) * 0.5;
                player.yaw = wrap_angle(player.yaw + dyaw * 0.5);
            }
        }
    }

    /// Advances the arena by exactly one fixed simulation tick (`self.dt`).
    pub fn step(&mut self) {
        let dt = self.dt;
        let max_delta_v = PLAYER_ACCEL * dt;
        let limit = self.arena_half_extent - PLAYER_CUBE_HALF_EXTENT;

        for player in self.players.values_mut() {
            let input = player.input.clamped();
            let mut desired_vx = 0.0f32;
            let mut desired_vz = 0.0f32;

            if !input.is_zero() {
                if input.world_relative {
                    // Strategic RTS view: W/S -> -Z/+Z, D/A -> +X/-X
                    let mut dx = input.strafe as f32;
                    let mut dz = -(input.forward as f32);
                    let len = libm::sqrtf(dx * dx + dz * dz);
                    if len > 1e-4 {
                        dx /= len;
                        dz /= len;
                        desired_vx = dx * PLAYER_MOVE_SPEED;
                        desired_vz = dz * PLAYER_MOVE_SPEED;

                        let target_yaw = libm::atan2f(-dx, -dz);
                        player.yaw = step_angle_toward(
                            player.yaw,
                            target_yaw,
                            PLAYER_AUTO_ALIGN_SPEED * dt,
                        );
                    }
                } else {
                    // First-Person view: A/D turn yaw, W/S move along yaw, Q/E strafe
                    if input.turn != 0 {
                        player.yaw =
                            wrap_angle(player.yaw + (input.turn as f32) * PLAYER_TURN_SPEED * dt);
                    }
                    let sin_y = libm::sinf(player.yaw);
                    let cos_y = libm::cosf(player.yaw);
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
            } else if let Some([tx, tz]) = player.move_target {
                let dx = tx - player.position[0];
                let dz = tz - player.position[2];
                let dist = libm::sqrtf(dx * dx + dz * dz);
                if dist <= MOVE_TARGET_ARRIVAL_RADIUS {
                    player.move_target = None;
                } else {
                    let nx = dx / dist;
                    let nz = dz / dist;
                    // Gentle slow-down on final approach
                    let speed = if dist < 1.5 {
                        PLAYER_MOVE_SPEED * (dist / 1.5).max(0.25)
                    } else {
                        PLAYER_MOVE_SPEED
                    };
                    desired_vx = nx * speed;
                    desired_vz = nz * speed;

                    let target_yaw = libm::atan2f(-nx, -nz);
                    player.yaw =
                        step_angle_toward(player.yaw, target_yaw, PLAYER_AUTO_ALIGN_SPEED * dt);
                }
            }

            // Deterministic velocity step toward desired velocity
            let dvx = desired_vx - player.velocity[0];
            let dvz = desired_vz - player.velocity[2];
            let dv_len = libm::sqrtf(dvx * dvx + dvz * dvz);
            if dv_len <= max_delta_v || dv_len <= 1e-6 {
                player.velocity[0] = desired_vx;
                player.velocity[2] = desired_vz;
            } else {
                let scale = max_delta_v / dv_len;
                player.velocity[0] += dvx * scale;
                player.velocity[2] += dvz * scale;
            }
            player.velocity[1] = 0.0;

            player.position[0] += player.velocity[0] * dt;
            player.position[1] = PLAYER_CUBE_HALF_EXTENT;
            player.position[2] += player.velocity[2] * dt;
        }

        // Deterministic pairwise cube-to-cube separation in sorted PlayerId order
        let ids: Vec<PlayerId> = self.players.keys().copied().collect();
        let min_sep = PLAYER_CUBE_HALF_EXTENT * 2.05;
        let min_sep_sq = min_sep * min_sep;

        for i in 0..ids.len() {
            for j in (i + 1)..ids.len() {
                let id_a = ids[i];
                let id_b = ids[j];
                let pos_a = self.players[&id_a].position;
                let pos_b = self.players[&id_b].position;
                let dx = pos_b[0] - pos_a[0];
                let dz = pos_b[2] - pos_a[2];
                let dist_sq = dx * dx + dz * dz;
                if dist_sq < min_sep_sq {
                    let (nx, nz, overlap) = if dist_sq > 1e-8 {
                        let dist = libm::sqrtf(dist_sq);
                        (dx / dist, dz / dist, (min_sep - dist) * 0.5)
                    } else {
                        (1.0, 0.0, min_sep * 0.5)
                    };
                    if let Some(a) = self.players.get_mut(&id_a) {
                        a.position[0] -= nx * overlap;
                        a.position[2] -= nz * overlap;
                    }
                    if let Some(b) = self.players.get_mut(&id_b) {
                        b.position[0] += nx * overlap;
                        b.position[2] += nz * overlap;
                    }
                }
            }
        }

        // Clamp every cube cleanly inside the square test arena walls
        for player in self.players.values_mut() {
            if player.position[0] < -limit {
                player.position[0] = -limit;
                if player.velocity[0] < 0.0 {
                    player.velocity[0] = 0.0;
                }
            } else if player.position[0] > limit {
                player.position[0] = limit;
                if player.velocity[0] > 0.0 {
                    player.velocity[0] = 0.0;
                }
            }

            if player.position[2] < -limit {
                player.position[2] = -limit;
                if player.velocity[2] < 0.0 {
                    player.velocity[2] = 0.0;
                }
            } else if player.position[2] > limit {
                player.position[2] = limit;
                if player.velocity[2] > 0.0 {
                    player.velocity[2] = 0.0;
                }
            }
            player.position[1] = PLAYER_CUBE_HALF_EXTENT;
        }

        self.tick += 1;
    }

    /// Exports a full deterministic snapshot for late joiners (`join-in-progress`).
    pub fn to_snapshot(&self) -> ArenaSnapshot {
        ArenaSnapshot {
            tick: self.tick,
            tick_rate_hz: self.tick_rate_hz,
            room_seed: self.room_seed,
            arena_half_extent: self.arena_half_extent,
            players: self.players.values().cloned().collect(),
        }
    }

    /// Restores full arena state from a host `ArenaSnapshot`.
    pub fn apply_snapshot(&mut self, snapshot: &ArenaSnapshot) {
        self.tick = snapshot.tick;
        self.set_tick_rate(snapshot.tick_rate_hz);
        self.room_seed = snapshot.room_seed;
        self.arena_half_extent = snapshot.arena_half_extent;
        self.players.clear();
        for p in &snapshot.players {
            self.players.insert(p.id, p.clone());
        }
    }

    /// Constructs a new `ArenaSim` directly from a snapshot.
    pub fn from_snapshot(snapshot: &ArenaSnapshot) -> Self {
        let mut sim = Self::new(snapshot.tick_rate_hz, snapshot.room_seed);
        sim.apply_snapshot(snapshot);
        sim
    }

    /// Computes a cross-platform bit-exact canonical SHA-256 hash of all `ArenaSnapshot` and
    /// `PlayerCubeState` fields in ascending `PlayerId` order, including `tick_rate_hz`,
    /// `arena_half_extent`, `input`, and `move_target`.
    pub fn state_hash_hex(&self) -> String {
        hash_arena_fields(
            self.tick,
            self.tick_rate_hz,
            self.room_seed,
            self.arena_half_extent,
            self.players.values(),
        )
    }

    fn next_color_index(&self) -> u8 {
        let palette_len = PLAYER_COLOR_PALETTE.len();
        let mut used = vec![false; palette_len];
        for p in self.players.values() {
            used[(p.color_index as usize) % palette_len] = true;
        }
        for (idx, is_used) in used.iter().enumerate() {
            if !*is_used {
                return idx as u8;
            }
        }
        (self.players.len() % palette_len) as u8
    }

    fn pick_spawn_pose(&self, id: PlayerId) -> (f32, f32, f32) {
        let seed = self
            .room_seed
            .wrapping_add(id.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let spawn_span = (self.arena_half_extent - 5.0).max(4.0);
        let min_dist_sq = 3.5 * 3.5;

        let mut best = (0.0f32, 0.0f32);
        for _ in 0..24 {
            // Integer-derived coordinates in [-spawn_span, +spawn_span]
            let rx = ((rng.next_u32() % 2001) as i32 - 1000) as f32 / 1000.0;
            let rz = ((rng.next_u32() % 2001) as i32 - 1000) as f32 / 1000.0;
            let x = rx * spawn_span;
            let z = rz * spawn_span;
            best = (x, z);

            let too_close = self.players.values().any(|p| {
                let dx = p.position[0] - x;
                let dz = p.position[2] - z;
                dx * dx + dz * dz < min_dist_sq
            });
            if !too_close {
                break;
            }
        }

        // Face roughly toward arena center on spawn
        let yaw = if best.0 * best.0 + best.1 * best.1 > 0.25 {
            libm::atan2f(best.0, best.1)
        } else {
            0.0
        };
        (best.0, best.1, wrap_angle(yaw))
    }
}

/// Canonical IEEE-754 little-endian bit representation for deterministic hashing:
/// collapses `-0.0` into `+0.0` and normalizes any `NaN` to a single quiet NaN bit pattern.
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

fn hash_arena_fields<'a>(
    tick: u64,
    tick_rate_hz: u32,
    room_seed: u64,
    arena_half_extent: f32,
    ordered_players: impl ExactSizeIterator<Item = &'a PlayerCubeState>,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(tick.to_le_bytes());
    hasher.update(tick_rate_hz.to_le_bytes());
    hasher.update(room_seed.to_le_bytes());
    hasher.update(canonical_f32_le_bytes(arena_half_extent));
    hasher.update((ordered_players.len() as u32).to_le_bytes());

    for player in ordered_players {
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
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Computes the canonical SHA-256 hash of any [`ArenaSnapshot`], sorting players by `PlayerId`
/// so snapshot order cannot cause spurious hash differences.
pub fn canonical_snapshot_hash_hex(snapshot: &ArenaSnapshot) -> String {
    let ordered: BTreeMap<PlayerId, &PlayerCubeState> =
        snapshot.players.iter().map(|p| (p.id, p)).collect();
    hash_arena_fields(
        snapshot.tick,
        snapshot.tick_rate_hz,
        snapshot.room_seed,
        snapshot.arena_half_extent,
        ordered.values().copied(),
    )
}

/// Wraps an angle in radians into `[-PI, PI]`.
pub fn wrap_angle(mut angle: f32) -> f32 {
    while angle > PI {
        angle -= TAU;
    }
    while angle < -PI {
        angle += TAU;
    }
    angle
}

fn step_angle_toward(current: f32, target: f32, max_step: f32) -> f32 {
    let diff = wrap_angle(target - current);
    if diff.abs() <= max_step {
        wrap_angle(target)
    } else if diff > 0.0 {
        wrap_angle(current + max_step)
    } else {
        wrap_angle(current - max_step)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DEFAULT_TICK_RATE_HZ;

    #[test]
    fn arena_multiplayer_movement_is_deterministic() {
        let mut a = ArenaSim::for_room(DEFAULT_TICK_RATE_HZ, "arena-1");
        let mut b = ArenaSim::for_room(DEFAULT_TICK_RATE_HZ, "arena-1");

        for sim in [&mut a, &mut b] {
            sim.spawn_player(101);
            sim.spawn_player(202);
            sim.set_player_input(
                101,
                MoveInput {
                    forward: 1,
                    strafe: 1,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                },
            );
            sim.set_player_input(
                202,
                MoveInput {
                    forward: 1,
                    strafe: 0,
                    turn: 1,
                    world_relative: false,
                    aim_yaw_q: None,
                },
            );
        }

        for _ in 0..90 {
            a.step();
            b.step();
        }

        assert_eq!(a.tick, 90);
        assert_eq!(a.state_hash_hex(), b.state_hash_hex());
        assert_ne!(
            a.player(101).unwrap().color_index,
            a.player(202).unwrap().color_index
        );
    }

    #[test]
    fn arena_late_join_snapshot_matches_bit_for_bit() {
        let mut host = ArenaSim::for_room(DEFAULT_TICK_RATE_HZ, "room-alpha");
        host.spawn_player(1);
        host.set_player_input(
            1,
            MoveInput {
                forward: 1,
                strafe: 0,
                turn: 0,
                world_relative: true,
                aim_yaw_q: None,
            },
        );
        for _ in 0..30 {
            host.step();
        }

        // Player 2 joins mid-match
        host.spawn_player(2);
        let snapshot = host.to_snapshot();
        let mut late_joiner = ArenaSim::from_snapshot(&snapshot);
        assert_eq!(host.state_hash_hex(), late_joiner.state_hash_hex());

        // Both step together after sync
        let p2_input = MoveInput {
            forward: -1,
            strafe: 1,
            turn: 0,
            world_relative: true,
            aim_yaw_q: None,
        };
        host.set_player_input(2, p2_input);
        late_joiner.set_player_input(2, p2_input);
        for _ in 0..45 {
            host.step();
            late_joiner.step();
        }

        assert_eq!(host.state_hash_hex(), late_joiner.state_hash_hex());
    }

    #[test]
    fn arena_respects_bounds_and_separates_colliding_cubes() {
        let mut sim = ArenaSim::for_room(DEFAULT_TICK_RATE_HZ, "bounds-test");
        sim.spawn_player(1);
        sim.set_player_input(
            1,
            MoveInput {
                forward: 1,
                strafe: 1,
                turn: 0,
                world_relative: true,
                aim_yaw_q: None,
            },
        );

        for _ in 0..150 {
            sim.step();
        }

        let limit = ARENA_HALF_EXTENT - PLAYER_CUBE_HALF_EXTENT;
        let p1 = sim.player(1).unwrap();
        assert!(p1.position[0] <= limit + 1e-4 && p1.position[0] >= -limit - 1e-4);
        assert!(p1.position[2] <= limit + 1e-4 && p1.position[2] >= -limit - 1e-4);

        // Place two cubes on the exact same spot inside the arena and ensure step separates them
        sim.spawn_player(2);
        sim.players.get_mut(&1).unwrap().position = [0.0, PLAYER_CUBE_HALF_EXTENT, 0.0];
        sim.players.get_mut(&2).unwrap().position = [0.0, PLAYER_CUBE_HALF_EXTENT, 0.0];
        sim.players.get_mut(&1).unwrap().velocity = [0.0, 0.0, 0.0];
        sim.players.get_mut(&2).unwrap().velocity = [0.0, 0.0, 0.0];
        sim.set_player_input(1, MoveInput::default());
        sim.set_player_input(2, MoveInput::default());
        sim.step();

        let p1 = sim.player(1).unwrap().position;
        let p2 = sim.player(2).unwrap().position;
        let dist = libm::sqrtf((p2[0] - p1[0]).powi(2) + (p2[2] - p1[2]).powi(2));
        assert!(dist >= PLAYER_CUBE_HALF_EXTENT * 2.0 - 1e-3);
    }

    #[test]
    fn arena_supports_more_than_six_players_without_hard_cap() {
        let mut sim = ArenaSim::for_room(DEFAULT_TICK_RATE_HZ, "crowd-test");
        for id in 1..=12u64 {
            sim.spawn_player(id);
        }
        assert_eq!(sim.player_count(), 12);
        for _ in 0..15 {
            sim.step();
        }
        assert_eq!(sim.tick, 15);
    }

    #[test]
    fn arena_rts_move_target_navigates_to_destination() {
        let mut sim = ArenaSim::for_room(DEFAULT_TICK_RATE_HZ, "rts-order");
        sim.spawn_player(7);
        sim.players.get_mut(&7).unwrap().position = [0.0, PLAYER_CUBE_HALF_EXTENT, 0.0];
        sim.set_move_target(7, 6.0, -4.0);

        for _ in 0..45 {
            sim.step();
        }

        let p = sim.player(7).unwrap();
        let dx = p.position[0] - 6.0;
        let dz = p.position[2] - (-4.0);
        let dist = libm::sqrtf(dx * dx + dz * dz);
        assert!(dist <= MOVE_TARGET_ARRIVAL_RADIUS + 0.1, "dist={dist}");
        assert!(p.move_target.is_none());
    }

    #[test]
    fn canonical_hash_detects_every_snapshot_and_player_field() {
        let mut sim = ArenaSim::for_room(DEFAULT_TICK_RATE_HZ, "hash-fields");
        sim.spawn_player(10);
        sim.spawn_player(20);
        sim.set_move_target(20, 3.5, -2.5);
        sim.step();

        let base_snap = sim.to_snapshot();
        let base_hash = sim.state_hash_hex();
        assert_eq!(base_hash, canonical_snapshot_hash_hex(&base_snap));
        assert_eq!(base_hash, ArenaSim::from_snapshot(&base_snap).state_hash_hex());

        // Player ordering in snapshot vector must not change canonical hash
        let mut reordered = base_snap.clone();
        reordered.players.reverse();
        assert_eq!(canonical_snapshot_hash_hex(&reordered), base_hash);

        // Signed zero (-0.0) must hash identically to +0.0
        let mut neg_zero = base_snap.clone();
        neg_zero.players[0].velocity = [-0.0, -0.0, -0.0];
        let mut pos_zero = base_snap.clone();
        pos_zero.players[0].velocity = [0.0, 0.0, 0.0];
        assert_eq!(
            canonical_snapshot_hash_hex(&neg_zero),
            canonical_snapshot_hash_hex(&pos_zero)
        );

        // Mutating each arena-level and player-level field individually must change the hash,
        // including identical coordinates with different future commands (`input` / `move_target`).
        let mut mutations: Vec<(&str, ArenaSnapshot)> = Vec::new();

        let mut s = base_snap.clone();
        s.tick += 1;
        mutations.push(("tick", s));

        let mut s = base_snap.clone();
        s.tick_rate_hz = 60;
        mutations.push(("tick_rate_hz", s));

        let mut s = base_snap.clone();
        s.room_seed ^= 1;
        mutations.push(("room_seed", s));

        let mut s = base_snap.clone();
        s.arena_half_extent += 1.0;
        mutations.push(("arena_half_extent", s));

        let mut s = base_snap.clone();
        s.players[0].color_index = s.players[0].color_index.wrapping_add(1);
        mutations.push(("color_index", s));

        let mut s = base_snap.clone();
        s.players[0].position[0] += 0.001;
        mutations.push(("position", s));

        let mut s = base_snap.clone();
        s.players[0].velocity[2] += 0.001;
        mutations.push(("velocity", s));

        let mut s = base_snap.clone();
        s.players[0].yaw += 0.001;
        mutations.push(("yaw", s));

        let mut s = base_snap.clone();
        s.players[0].input.forward = 1;
        mutations.push(("input.forward", s));

        let mut s = base_snap.clone();
        s.players[0].input.strafe = -1;
        mutations.push(("input.strafe", s));

        let mut s = base_snap.clone();
        s.players[0].input.turn = 1;
        mutations.push(("input.turn", s));

        let mut s = base_snap.clone();
        s.players[0].input.world_relative = !s.players[0].input.world_relative;
        mutations.push(("input.world_relative", s));

        let mut s = base_snap.clone();
        s.players[0].move_target = Some([5.0, -5.0]);
        mutations.push(("move_target None->Some", s));

        let mut s = base_snap.clone();
        s.players[1].move_target = None;
        mutations.push(("move_target Some->None", s));

        let mut s = base_snap.clone();
        s.players[1].move_target = Some([3.5, -2.6]);
        mutations.push(("move_target coords", s));

        for (label, mutated) in mutations {
            assert_ne!(
                canonical_snapshot_hash_hex(&mutated),
                base_hash,
                "canonical hash failed to detect mutation in field '{label}'"
            );
        }
    }
}
