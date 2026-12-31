//! Phase 2.2.1. Exercise the actual fixed step and the checkpoint boundary.
use super::*;

fn robot(yaw: f32) -> App {
    let mut app = build_standalone_app(30, 42);
    let mut commands = app.world_mut().commands();
    spawn_arena_static_geometry(&mut commands, crate::ARENA_HALF_EXTENT);
    commands.spawn(player_unit_bundle(&SpawnPose {
        id: 1,
        slot: 0,
        color_index: 0,
        position: [0.0, 0.6, 0.0],
        yaw,
    }));
    app.world_mut().flush();
    app.update(); // TimePlugin primes at dt=0.
    app
}

fn drive(app: &mut App, forward: i8, turn: i8) {
    let mut input = TickInput::empty();
    input.held.world_relative = false;
    input.held.forward = forward;
    input.held.turn = turn;
    set_inputs(app, &[(1, input)]);
    app.update();
}

fn assert_heading(p: &CheckpointPlayerState) {
    let nose = Quat::from_array(p.rotation) * Vec3::NEG_Z;
    let expected = Vec3::new(-p.yaw.sin(), 0.0, -p.yaw.cos());
    assert!(
        (nose - expected).length() < 1e-5,
        "physical nose {nose:?}, projected {expected:?}"
    );
}

#[test]
fn forward_follows_nonzero_physical_spawn_heading() {
    let mut app = robot(std::f32::consts::FRAC_PI_2);
    for _ in 0..6 {
        drive(&mut app, 1, 0);
    }
    let cp = capture_world_checkpoint(app.world_mut(), 6);
    let p = &cp.players[0];
    assert_heading(p);
    assert!(p.position[0] < -0.001 && p.position[2].abs() < 1e-4);
}

#[test]
fn steering_in_place_rotates_the_body_without_strafing() {
    for sign in [-1, 1] {
        let mut app = robot(0.0);
        for _ in 0..5 {
            drive(&mut app, 0, sign);
        }
        let cp = capture_world_checkpoint(app.world_mut(), 5);
        let p = &cp.players[0];
        assert!(p.angular_velocity[1] * f32::from(sign) > 0.0);
        assert!(p.yaw * f32::from(sign) > 0.0);
        assert_heading(p);
        assert!(p.position[0].abs() + p.position[2].abs() < 1e-5);
    }
}

#[test]
fn restoring_a_moving_turn_replays_reversal_and_braking_exactly() {
    let mut live = robot(0.0);
    for _ in 0..8 {
        drive(&mut live, 1, 1);
    }
    let base = capture_world_checkpoint(live.world_mut(), 8);
    let p = &base.players[0];
    assert!(
        p.angular_velocity[1].abs() > 1e-5 && Vec3::from_array(p.linear_velocity).length() > 1e-5
    );
    let mut replay = build_standalone_app(30, 42);
    restore_world_from_checkpoint(replay.world_mut(), &base);
    replay.update();
    for tick in 9..=32 {
        let (gas, turn) = if tick <= 18 { (-1, -1) } else { (0, 0) };
        drive(&mut live, gas, turn);
        drive(&mut replay, gas, turn);
        let expected = capture_world_checkpoint(live.world_mut(), tick);
        let actual = capture_world_checkpoint(replay.world_mut(), tick);
        assert_eq!(actual.state_hash, expected.state_hash, "tick {tick}");
        assert_eq!(
            actual.extended_state_hash, expected.extended_state_hash,
            "tick {tick}"
        );
    }
}
