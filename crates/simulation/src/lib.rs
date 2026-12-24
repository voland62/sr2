use rand_chacha::{
    ChaCha8Rng,
    rand_core::{Rng, SeedableRng},
};
use rapier3d::prelude::*;
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Fixed simulation tick rate (Hz) used for deterministic physics stepping.
pub const DEFAULT_TICK_RATE_HZ: u32 = 60;

#[derive(Debug, Clone, Serialize)]
pub struct SimSummary {
    pub tick: u64,
    pub tick_rate_hz: u32,
    pub body_count: usize,
    pub state_hash: String,
}

/// Minimal deterministic physics world placeholder for Phase 0.1.
/// Will be expanded in Phase 0.2 / 0.3 with 300 falling cubes and full telemetry.
pub struct SimWorld {
    pub tick: u64,
    pub tick_rate_hz: u32,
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
}

impl SimWorld {
    pub fn new(tick_rate_hz: u32) -> Self {
        Self::new_with_seed(tick_rate_hz, 0x5EED_0001)
    }

    pub fn new_with_seed(tick_rate_hz: u32, seed: u64) -> Self {
        let dt = 1.0 / tick_rate_hz as f32;
        let mut integration_parameters = IntegrationParameters::default();
        integration_parameters.dt = dt;

        let mut rigid_body_set = RigidBodySet::new();
        let mut collider_set = ColliderSet::new();
        let mut rng = ChaCha8Rng::seed_from_u64(seed);

        // Ground plane collider
        let ground = ColliderBuilder::cuboid(50.0, 0.5, 50.0)
            .translation(Vector::new(0.0, -0.5, 0.0))
            .build();
        collider_set.insert(ground);

        // Single seeded test cube so Phase 0.1 smoke test exercises Rapier3D + ChaCha8Rng
        let jitter_x = ((rng.next_u32() % 200) as f32 - 100.0) * 0.01;
        let body = RigidBodyBuilder::dynamic()
            .translation(Vector::new(jitter_x, 5.0, 0.0))
            .build();
        let handle = rigid_body_set.insert(body);
        let collider = ColliderBuilder::cuboid(0.5, 0.5, 0.5).restitution(0.3).build();
        collider_set.insert_with_parent(collider, handle, &mut rigid_body_set);

        Self {
            tick: 0,
            tick_rate_hz,
            dt,
            gravity: Vector::new(0.0, -9.81, 0.0),
            integration_parameters,
            physics_pipeline: PhysicsPipeline::new(),
            island_manager: IslandManager::new(),
            broad_phase: DefaultBroadPhase::new(),
            narrow_phase: NarrowPhase::new(),
            rigid_body_set,
            collider_set,
            impulse_joint_set: ImpulseJointSet::new(),
            multibody_joint_set: MultibodyJointSet::new(),
            soft_body_set: SoftBodySet::new(),
            ccd_solver: CCDSolver::new(),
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

    /// Computes a deterministic SHA-256 hash of all dynamic rigid body transforms & velocities.
    pub fn state_hash_hex(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.tick.to_le_bytes());

        for (_, body) in self.rigid_body_set.iter() {
            let t = body.translation();
            let r = body.rotation();
            let lv = body.linvel();
            let av = body.angvel();

            for v in [
                t.x, t.y, t.z, r.x, r.y, r.z, r.w, lv.x, lv.y, lv.z, av.x, av.y, av.z,
            ] {
                // Canonicalize -0.0 to +0.0 for deterministic hashing
                let bits = if v == 0.0 { 0.0f32.to_bits() } else { v.to_bits() };
                hasher.update(bits.to_le_bytes());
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
        self.rigid_body_set.len()
    }

    pub fn summary(&self) -> SimSummary {
        SimSummary {
            tick: self.tick,
            tick_rate_hz: self.tick_rate_hz,
            body_count: self.body_count(),
            state_hash: self.state_hash_hex(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_deterministic_stepping() {
        let mut sim_a = SimWorld::new(DEFAULT_TICK_RATE_HZ);
        let mut sim_b = SimWorld::new(DEFAULT_TICK_RATE_HZ);

        for _ in 0..120 {
            sim_a.step();
            sim_b.step();
        }

        assert_eq!(sim_a.tick, 120);
        assert_eq!(sim_a.state_hash_hex(), sim_b.state_hash_hex());
    }
}
