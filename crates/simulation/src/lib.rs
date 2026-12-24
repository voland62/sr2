use rand_chacha::{
    ChaCha8Rng,
    rand_core::{Rng, SeedableRng},
};
use rapier3d::prelude::*;
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Fixed simulation tick rate (Hz) used for deterministic physics stepping.
pub const DEFAULT_TICK_RATE_HZ: u32 = 15;
/// Default RNG seed for Phase 0 falling cubes scene.
pub const DEFAULT_SEED: u64 = 0x5EED_0001;
/// Default number of dynamic physical cubes for Phase 0.2/0.3 benchmark.
pub const DEFAULT_CUBE_COUNT: u32 = 300;
/// Half-extent of each falling cube in world meters.
pub const CUBE_HALF_EXTENT: f32 = 0.45;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BodyTransform {
    pub id: u32,
    pub translation: [f32; 3],
    /// Quaternion `[x, y, z, w]`.
    pub rotation: [f32; 4],
}

#[derive(Debug, Clone, Serialize)]
pub struct SimSummary {
    pub tick: u64,
    pub tick_rate_hz: u32,
    pub seed: u64,
    pub body_count: usize,
    pub state_hash: String,
}

/// Headless deterministic Rapier3D physics world (zero rendering/DOM dependencies).
pub struct SimWorld {
    pub tick: u64,
    pub tick_rate_hz: u32,
    pub seed: u64,
    pub dt: f32,
    gravity: Vector,
    integration_parameters: IntegrationParameters,
    physics_pipeline: PhysicsPipeline,
    island_manager: IslandManager,
    broad_phase: DefaultBroadPhase,
    narrow_phase: NarrowPhase,
    pub rigid_body_set: RigidBodySet,
    collider_set: ColliderSet,
    impulse_joint_set: ImpulseJointSet,
    multibody_joint_set: MultibodyJointSet,
    soft_body_set: SoftBodySet,
    ccd_solver: CCDSolver,
    /// Dynamic bodies strictly ordered by deterministic `UnitId` (`0..count`).
    ordered_bodies: Vec<(u32, RigidBodyHandle)>,
}

impl SimWorld {
    pub fn new(tick_rate_hz: u32) -> Self {
        Self::new_with_config(tick_rate_hz, DEFAULT_SEED, DEFAULT_CUBE_COUNT)
    }

    pub fn new_with_seed(tick_rate_hz: u32, seed: u64) -> Self {
        Self::new_with_config(tick_rate_hz, seed, DEFAULT_CUBE_COUNT)
    }

    pub fn new_with_config(tick_rate_hz: u32, seed: u64, cube_count: u32) -> Self {
        let clamped_hz = tick_rate_hz.clamp(1, 240);
        let dt = 1.0 / clamped_hz as f32;
        let mut integration_parameters = IntegrationParameters::default();
        integration_parameters.dt = dt;

        let mut world = Self {
            tick: 0,
            tick_rate_hz: clamped_hz,
            seed,
            dt,
            gravity: Vector::new(0.0, -9.81, 0.0),
            integration_parameters,
            physics_pipeline: PhysicsPipeline::new(),
            island_manager: IslandManager::new(),
            broad_phase: DefaultBroadPhase::new(),
            narrow_phase: NarrowPhase::new(),
            rigid_body_set: RigidBodySet::new(),
            collider_set: ColliderSet::new(),
            impulse_joint_set: ImpulseJointSet::new(),
            multibody_joint_set: MultibodyJointSet::new(),
            soft_body_set: SoftBodySet::new(),
            ccd_solver: CCDSolver::new(),
            ordered_bodies: Vec::with_capacity(cube_count as usize),
        };
        world.populate(seed, cube_count);
        world
    }

    /// Resets the simulation to tick 0 and respawns `cube_count` cubes deterministically.
    pub fn respawn(&mut self, seed: u64, cube_count: u32) {
        self.tick = 0;
        self.seed = seed;
        self.physics_pipeline = PhysicsPipeline::new();
        self.island_manager = IslandManager::new();
        self.broad_phase = DefaultBroadPhase::new();
        self.narrow_phase = NarrowPhase::new();
        self.rigid_body_set = RigidBodySet::new();
        self.collider_set = ColliderSet::new();
        self.impulse_joint_set = ImpulseJointSet::new();
        self.multibody_joint_set = MultibodyJointSet::new();
        self.soft_body_set = SoftBodySet::new();
        self.ccd_solver = CCDSolver::new();
        self.ordered_bodies.clear();
        self.ordered_bodies.reserve(cube_count as usize);
        self.populate(seed, cube_count);
    }

    /// Updates fixed simulation tick rate (e.g. 15 Hz or 60 Hz).
    pub fn set_tick_rate(&mut self, tick_rate_hz: u32) {
        let clamped_hz = tick_rate_hz.clamp(1, 240);
        self.tick_rate_hz = clamped_hz;
        self.dt = 1.0 / clamped_hz as f32;
        self.integration_parameters.dt = self.dt;
    }

    fn populate(&mut self, seed: u64, cube_count: u32) {
        // Static ground plane collider (`100 x 1 x 100`, top surface at y = 0.0)
        let ground = ColliderBuilder::cuboid(50.0, 0.5, 50.0)
            .translation(Vector::new(0.0, -0.5, 0.0))
            .friction(0.7)
            .restitution(0.2)
            .build();
        self.collider_set.insert(ground);

        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let cols: u32 = 6;
        let rows: u32 = 6;
        let per_layer: u32 = cols * rows;
        let spacing: f32 = 1.25;
        let half_span_x = ((cols - 1) as f32 * spacing) * 0.5;
        let half_span_z = ((rows - 1) as f32 * spacing) * 0.5;

        for id in 0..cube_count {
            let layer = id / per_layer;
            let in_layer = id % per_layer;
            let col = in_layer % cols;
            let row = in_layer / cols;

            // Deterministic integer-derived jitter (avoids any platform float RNG variance)
            let jx = ((rng.next_u32() % 201) as i32 - 100) as f32 * 0.0025;
            let jz = ((rng.next_u32() % 201) as i32 - 100) as f32 * 0.0025;
            let vx = ((rng.next_u32() % 201) as i32 - 100) as f32 * 0.01;
            let vz = ((rng.next_u32() % 201) as i32 - 100) as f32 * 0.01;

            let x = col as f32 * spacing - half_span_x + jx;
            let y = 2.5 + layer as f32 * 1.35;
            let z = row as f32 * spacing - half_span_z + jz;

            let body = RigidBodyBuilder::dynamic()
                .translation(Vector::new(x, y, z))
                .linvel(Vector::new(vx, 0.0, vz))
                .build();
            let handle = self.rigid_body_set.insert(body);
            let collider = ColliderBuilder::cuboid(
                CUBE_HALF_EXTENT,
                CUBE_HALF_EXTENT,
                CUBE_HALF_EXTENT,
            )
            .restitution(0.25)
            .friction(0.55)
            .build();
            self.collider_set
                .insert_with_parent(collider, handle, &mut self.rigid_body_set);

            self.ordered_bodies.push((id, handle));
        }
    }

    pub fn step(&mut self) {
        self.physics_pipeline.step(
            self.gravity,
            &self.integration_parameters,
            &mut self.island_manager,
            &mut self.broad_phase,
            &mut self.narrow_phase,
            &mut self.rigid_body_set,
            &mut self.collider_set,
            &mut self.impulse_joint_set,
            &mut self.multibody_joint_set,
            &mut self.soft_body_set,
            &mut self.ccd_solver,
            &(),
            &(),
        );
        self.tick += 1;
    }

    /// Reads all dynamic body transforms in strict ascending `UnitId` order.
    pub fn snapshot_transforms(&self, out: &mut Vec<BodyTransform>) {
        out.clear();
        out.reserve(self.ordered_bodies.len());
        for &(id, handle) in &self.ordered_bodies {
            if let Some(body) = self.rigid_body_set.get(handle) {
                let t = body.translation();
                let r = body.rotation();
                out.push(BodyTransform {
                    id,
                    translation: [t.x, t.y, t.z],
                    rotation: [r.x, r.y, r.z, r.w],
                });
            }
        }
    }

    /// Computes a deterministic SHA-256 hash of all dynamic rigid bodies in strict `UnitId` order.
    pub fn state_hash_hex(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.tick.to_le_bytes());
        hasher.update((self.ordered_bodies.len() as u32).to_le_bytes());

        for &(id, handle) in &self.ordered_bodies {
            if let Some(body) = self.rigid_body_set.get(handle) {
                hasher.update(id.to_le_bytes());
                let t = body.translation();
                let r = body.rotation();
                let lv = body.linvel();
                let av = body.angvel();

                for v in [
                    t.x, t.y, t.z, r.x, r.y, r.z, r.w, lv.x, lv.y, lv.z, av.x, av.y, av.z,
                ] {
                    // Canonicalize -0.0 to +0.0 for cross-platform bit-exact hashing
                    let bits = if v == 0.0 { 0.0f32.to_bits() } else { v.to_bits() };
                    hasher.update(bits.to_le_bytes());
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

    pub fn body_count(&self) -> usize {
        self.ordered_bodies.len()
    }

    pub fn summary(&self) -> SimSummary {
        SimSummary {
            tick: self.tick,
            tick_rate_hz: self.tick_rate_hz,
            seed: self.seed,
            body_count: self.body_count(),
            state_hash: self.state_hash_hex(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_deterministic_300_cubes_stepping() {
        let mut sim_a = SimWorld::new(DEFAULT_TICK_RATE_HZ);
        let mut sim_b = SimWorld::new(DEFAULT_TICK_RATE_HZ);

        assert_eq!(sim_a.body_count(), DEFAULT_CUBE_COUNT as usize);

        for _ in 0..120 {
            sim_a.step();
            sim_b.step();
        }

        assert_eq!(sim_a.tick, 120);
        assert_eq!(sim_a.state_hash_hex(), sim_b.state_hash_hex());
    }

    #[test]
    fn respawn_reproduces_identical_state() {
        let mut fresh = SimWorld::new_with_config(60, 0xABCD, 64);
        let mut reused = SimWorld::new_with_config(60, 0x1111, 100);

        for _ in 0..30 {
            reused.step();
        }
        reused.respawn(0xABCD, 64);

        for _ in 0..60 {
            fresh.step();
            reused.step();
        }

        assert_eq!(fresh.state_hash_hex(), reused.state_hash_hex());
    }

    #[test]
    fn different_seeds_produce_different_hashes() {
        let mut sim_a = SimWorld::new_with_config(60, 1, 32);
        let mut sim_b = SimWorld::new_with_config(60, 2, 32);

        for _ in 0..30 {
            sim_a.step();
            sim_b.step();
        }

        assert_ne!(sim_a.state_hash_hex(), sim_b.state_hash_hex());
    }

    #[test]
    fn tick_rate_switching_15hz_and_60hz() {
        let mut sim = SimWorld::new_with_config(15, DEFAULT_SEED, 32);
        assert_eq!(sim.tick_rate_hz, 15);
        assert!((sim.dt - (1.0 / 15.0)).abs() < 1e-6);

        for _ in 0..15 {
            sim.step();
        }
        assert_eq!(sim.tick, 15);

        sim.set_tick_rate(60);
        assert_eq!(sim.tick_rate_hz, 60);
        assert!((sim.dt - (1.0 / 60.0)).abs() < 1e-6);
    }
}
