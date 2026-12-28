//! Headless deterministic Bevy ECS + Avian 3D arena simulation (Phase 1.6).
//!
//! This crate owns the Avian 3D physics world, player unit components, deterministic
//! spawn layout, movement/RTS-order execution, projection to `sr2_protocol::ArenaSnapshot`,
//! and canonical state hashing. It has zero rendering, `winit`, Lightyear, or Matchbox
//! dependencies.
