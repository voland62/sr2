pub mod arena;
pub mod bench_cubes;

pub use arena::{
    ARENA_HALF_EXTENT, ArenaSim, MOVE_TARGET_ARRIVAL_RADIUS, PLAYER_CUBE_HALF_EXTENT,
    PLAYER_MOVE_SPEED, canonical_snapshot_hash_hex, wrap_angle,
};
pub use bench_cubes::{
    BodyTransform, CUBE_HALF_EXTENT, DEFAULT_CUBE_COUNT, DEFAULT_SEED, DEFAULT_TICK_RATE_HZ,
    SimSummary, SimWorld,
};
