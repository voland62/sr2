//! Separated control mode, local unit selection, and RTS/Pilot camera controller (Phase 2 · Task 2.1.2).
//!
//! All state in this module is strictly local presentation/input logic and NEVER mutates
//! simulation physics, deterministic state hashes, or network protocol messages.

use std::f32::consts::PI;

use bevy::prelude::*;
use bevy::window::{CursorGrabMode, CursorOptions, WindowMode};
use sr2_protocol::{CameraMode, PlayerId};

use crate::input::{ControlsProfile, EdgeScrollMode};

pub const DEFAULT_RTS_YAW: f32 = 0.0;
pub const DEFAULT_RTS_PITCH: f32 = 0.92;
pub const DEFAULT_RTS_DISTANCE: f32 = 34.0;
pub const RTS_MIN_PITCH: f32 = 0.32;
pub const RTS_MAX_PITCH: f32 = 1.48;
pub const RTS_MIN_DISTANCE: f32 = 12.0;
pub const RTS_MAX_DISTANCE: f32 = 75.0;

pub const PILOT_3P_DEFAULT_PITCH: f32 = 0.28;
pub const PILOT_3P_MIN_PITCH: f32 = 0.04;
pub const PILOT_3P_MAX_PITCH: f32 = 1.15;
pub const PILOT_3P_MIN_DISTANCE: f32 = 2.15;
pub const PILOT_3P_MAX_DISTANCE: f32 = 14.0;
pub const CUBE_INTERIOR_HIDE_RADIUS: f32 = 1.45;
const PILOT_ZOOM_SMOOTH_RATE: f32 = 16.0;

pub const PILOT_1P_DEFAULT_PITCH: f32 = -0.05;
pub const PILOT_1P_MIN_PITCH: f32 = -0.65;
pub const PILOT_1P_MAX_PITCH: f32 = 0.65;

const CAMERA_WALL_CLEARANCE: f32 = 0.45;
const CAMERA_FLOOR_CLEARANCE: f32 = 0.45;
const OBSTACLE_CUBE_CLEARANCE: f32 = 1.55;

/// Separated gameplay control mode (independent of specific Pilot camera viewpoint).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ControlMode {
    #[default]
    Rts,
    Pilot,
}

/// Pilot viewpoint mode (remembered across RTS <-> Pilot switches; defaults to ThirdPerson).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PilotView {
    #[default]
    ThirdPerson,
    FirstPerson,
}

impl PilotView {
    pub fn toggled(self) -> Self {
        match self {
            Self::ThirdPerson => Self::FirstPerson,
            Self::FirstPerson => Self::ThirdPerson,
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::ThirdPerson => "3rd",
            Self::FirstPerson => "1st",
        }
    }
}

/// Active sub-mode for RTS ground-click commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RtsOrderMode {
    #[default]
    None,
    /// Armed via `M` (MoveOrderMode): next `LMB` on arena floor issues `MoveTo`, `Esc` cancels.
    MoveTarget,
}

/// Purely local RTS selection & order-mode state.
#[derive(Resource, Debug, Default, Clone)]
pub struct SelectionState {
    pub selected_player: Option<PlayerId>,
    pub order_mode: RtsOrderMode,
    /// Tracks which local player ID has been initialized so default selection runs once per session/epoch.
    pub initialized_for_local: Option<PlayerId>,
}

impl SelectionState {
    pub fn clear_order_mode(&mut self) {
        self.order_mode = RtsOrderMode::None;
    }

    pub fn reset_for_session(&mut self) {
        self.selected_player = None;
        self.order_mode = RtsOrderMode::None;
        self.initialized_for_local = None;
    }
}

/// Saved RTS camera parameters (preserved across Pilot excursions and restored on return).
#[derive(Clone, Copy, Debug)]
pub struct RtsCameraState {
    pub target: Vec3,
    pub yaw: f32,
    pub pitch: f32,
    pub distance: f32,
}

impl Default for RtsCameraState {
    fn default() -> Self {
        Self {
            target: Vec3::ZERO,
            yaw: DEFAULT_RTS_YAW,
            pitch: DEFAULT_RTS_PITCH,
            distance: DEFAULT_RTS_DISTANCE,
        }
    }
}

impl RtsCameraState {
    pub fn clamp(&mut self, arena_half_extent: f32) {
        self.target.x = self.target.x.clamp(-arena_half_extent, arena_half_extent);
        self.target.z = self.target.z.clamp(-arena_half_extent, arena_half_extent);
        self.target.y = 0.0;
        self.pitch = self.pitch.clamp(RTS_MIN_PITCH, RTS_MAX_PITCH);
        self.distance = self.distance.clamp(RTS_MIN_DISTANCE, RTS_MAX_DISTANCE);
        self.yaw = wrap_angle(self.yaw);
    }

    pub fn reset_orientation_and_zoom(&mut self) {
        self.yaw = DEFAULT_RTS_YAW;
        self.pitch = DEFAULT_RTS_PITCH;
        self.distance = DEFAULT_RTS_DISTANCE;
    }

    pub fn compute_transform(&self) -> Transform {
        let horiz = self.distance * self.pitch.cos();
        let offset = Vec3::new(
            horiz * self.yaw.sin(),
            self.distance * self.pitch.sin(),
            horiz * self.yaw.cos(),
        );
        Transform::from_translation(self.target + offset).looking_at(self.target, Vec3::Y)
    }
}

/// Saved Pilot camera parameters (remembers ThirdPerson vs FirstPerson and 3rd-person distance across toggles).
#[derive(Clone, Copy, Debug)]
pub struct PilotCameraState {
    pub view: PilotView,
    pub yaw: f32,
    pub third_person_pitch: f32,
    pub first_person_pitch: f32,
    /// Target distance along the 3rd-person boom (adjusted by user zoom input only, never by obstacles).
    pub third_person_distance: f32,
    /// Smoothed rendered distance along the 3rd-person boom for continuous wheel gliding.
    pub smoothed_third_person_distance: f32,
    /// Remembered 3rd-person distance restored when toggling back from 1st-person with `V`.
    pub saved_third_person_distance: f32,
    /// True when we currently believe the OS/browser has granted pointer lock.
    pub pointer_locked: bool,
    /// Tracks whether we want pointer lock after a user click inside the canvas (Web-safe).
    pub want_pointer_lock: bool,
}

impl PilotCameraState {
    pub fn new(third_person_distance: f32) -> Self {
        let clamped = third_person_distance.clamp(PILOT_3P_MIN_DISTANCE, PILOT_3P_MAX_DISTANCE);
        Self {
            view: PilotView::ThirdPerson,
            yaw: 0.0,
            third_person_pitch: PILOT_3P_DEFAULT_PITCH,
            first_person_pitch: PILOT_1P_DEFAULT_PITCH,
            third_person_distance: clamped,
            smoothed_third_person_distance: clamped,
            saved_third_person_distance: clamped,
            pointer_locked: false,
            want_pointer_lock: false,
        }
    }

    pub fn set_default_distance(&mut self, dist: f32) {
        let clamped = dist.clamp(PILOT_3P_MIN_DISTANCE, PILOT_3P_MAX_DISTANCE);
        self.third_person_distance = clamped;
        self.smoothed_third_person_distance = clamped;
        self.saved_third_person_distance = clamped;
    }

    pub fn adjust_pitch(&mut self, delta: f32) {
        match self.view {
            PilotView::ThirdPerson => {
                self.third_person_pitch =
                    (self.third_person_pitch + delta).clamp(PILOT_3P_MIN_PITCH, PILOT_3P_MAX_PITCH);
            }
            PilotView::FirstPerson => {
                self.first_person_pitch =
                    (self.first_person_pitch + delta).clamp(PILOT_1P_MIN_PITCH, PILOT_1P_MAX_PITCH);
            }
        }
    }

    pub fn tick_distance_smoothing(&mut self, dt: f32) {
        let factor = 1.0 - (-PILOT_ZOOM_SMOOTH_RATE * dt.max(0.0)).exp();
        self.smoothed_third_person_distance +=
            (self.third_person_distance - self.smoothed_third_person_distance) * factor;
    }

    /// Computes camera transform along the continuous 3rd-person -> 1st-person boom trajectory.
    ///
    /// Obstacles only clamp the rendered exterior position and NEVER force a switch to FirstPerson.
    pub fn compute_transform(&self, cube_pos: Vec3, arena_half_extent: f32) -> Transform {
        let eye = Vec3::new(cube_pos.x, cube_pos.y + 0.55, cube_pos.z);
        match self.view {
            PilotView::ThirdPerson => {
                // Blend pivot smoothly toward eye as distance approaches minimum so the zoom
                // trajectory leads directly into the First-Person eye position.
                let close_t = ((self.smoothed_third_person_distance - PILOT_3P_MIN_DISTANCE) / 2.5)
                    .clamp(0.0, 1.0);
                let pivot = eye.lerp(Vec3::new(cube_pos.x, cube_pos.y + 0.95, cube_pos.z), close_t);
                let dist = self
                    .smoothed_third_person_distance
                    .clamp(PILOT_3P_MIN_DISTANCE, PILOT_3P_MAX_DISTANCE);
                let horiz = dist * self.third_person_pitch.cos();
                let desired_offset = Vec3::new(
                    horiz * self.yaw.sin(),
                    dist * self.third_person_pitch.sin(),
                    horiz * self.yaw.cos(),
                );
                let desired_pos = pivot + desired_offset;
                let safe_pos = resolve_arena_camera_obstacles(
                    pivot,
                    cube_pos,
                    desired_pos,
                    arena_half_extent,
                );
                let look_ahead =
                    pivot + Vec3::new(-self.yaw.sin(), -0.05, -self.yaw.cos()) * 4.5;
                Transform::from_translation(safe_pos).looking_at(look_ahead, Vec3::Y)
            }
            PilotView::FirstPerson => {
                let cp = self.first_person_pitch.cos();
                let sp = self.first_person_pitch.sin();
                let forward = Vec3::new(-self.yaw.sin() * cp, sp, -self.yaw.cos() * cp).normalize();
                Transform::from_translation(eye).looking_at(eye + forward * 12.0, Vec3::Y)
            }
        }
    }
}

/// Smooth C0-continuous camera transition sampled from the live rendered transform so rapid
/// re-toggling never causes visual jumps or snaps.
#[derive(Clone, Copy, Debug)]
pub struct CameraTransition {
    pub from_pos: Vec3,
    pub from_rot: Quat,
    pub elapsed: f32,
    pub duration: f32,
}

impl CameraTransition {
    pub fn start(current: &Transform, duration: f32) -> Self {
        Self {
            from_pos: current.translation,
            from_rot: current.rotation,
            elapsed: 0.0,
            duration: duration.max(0.05),
        }
    }

    pub fn sample(&mut self, target: Transform, dt: f32) -> (Transform, bool) {
        self.elapsed += dt.max(0.0);
        let raw_t = (self.elapsed / self.duration).clamp(0.0, 1.0);
        // Smoothstep easing: smooth acceleration & deceleration without overshoot.
        let eased = raw_t * raw_t * (3.0 - 2.0 * raw_t);
        let blended = Transform {
            translation: self.from_pos.lerp(target.translation, eased),
            rotation: self.from_rot.slerp(target.rotation, eased),
            scale: Vec3::ONE,
        };
        (blended, raw_t >= 1.0)
    }
}

/// Primary 3D camera controller component on the arena camera entity.
#[derive(Component, Debug)]
pub struct ArenaCameraController {
    pub control_mode: ControlMode,
    pub rts: RtsCameraState,
    pub pilot: PilotCameraState,
    pub transition: Option<CameraTransition>,
}

impl ArenaCameraController {
    pub fn new(profile: &ControlsProfile) -> Self {
        Self {
            control_mode: ControlMode::Rts,
            rts: RtsCameraState::default(),
            pilot: PilotCameraState::new(profile.sensitivity.pilot_third_person_distance),
            transition: None,
        }
    }

    /// Maps local control & viewpoint state accurately to `sr2_protocol::CameraMode` for HUD/telemetry.
    pub fn protocol_camera_mode(&self) -> CameraMode {
        match (self.control_mode, self.pilot.view) {
            (ControlMode::Rts, _) => CameraMode::Strategic,
            (ControlMode::Pilot, PilotView::ThirdPerson) => CameraMode::ThirdPerson,
            (ControlMode::Pilot, PilotView::FirstPerson) => CameraMode::FirstPerson,
        }
    }

    /// Human-readable mode label for the native window title & local diagnostics.
    pub fn display_label(&self) -> &'static str {
        match (self.control_mode, self.pilot.view) {
            (ControlMode::Rts, _) => "RTS",
            (ControlMode::Pilot, PilotView::ThirdPerson) => "Pilot (3rd)",
            (ControlMode::Pilot, PilotView::FirstPerson) => "Pilot (1st)",
        }
    }

    /// True when the local cube mesh must be hidden so the camera never shows the cube's interior
    /// (in FirstPerson or during the brief close pass of a 3rd <-> 1st transition).
    pub fn should_hide_local_cube(&self, cam_pos: Vec3, cube_pos: Vec3) -> bool {
        self.control_mode == ControlMode::Pilot
            && (self.pilot.view == PilotView::FirstPerson
                || cam_pos.distance(cube_pos) < CUBE_INTERIOR_HIDE_RADIUS)
    }

    /// Switches immediately to Pilot mode (restoring last chosen PilotView) and starts a smooth blend.
    pub fn enter_pilot(
        &mut self,
        current_transform: &Transform,
        cube_yaw: f32,
        transition_duration: f32,
    ) {
        if self.control_mode == ControlMode::Pilot {
            return;
        }
        self.control_mode = ControlMode::Pilot;
        self.pilot.yaw = wrap_angle(cube_yaw);
        self.transition = Some(CameraTransition::start(current_transform, transition_duration));
    }

    /// Switches immediately back to RTS mode, restoring saved RTS yaw/pitch/distance centered over `cube_pos`.
    pub fn exit_pilot_to_rts(
        &mut self,
        current_transform: &Transform,
        cube_pos: Option<Vec3>,
        arena_half_extent: f32,
        transition_duration: f32,
    ) {
        if self.control_mode == ControlMode::Rts {
            return;
        }
        self.control_mode = ControlMode::Rts;
        self.pilot.want_pointer_lock = false;
        self.pilot.pointer_locked = false;
        if let Some(pos) = cube_pos {
            self.rts.target = Vec3::new(pos.x, 0.0, pos.z);
            self.rts.clamp(arena_half_extent);
        }
        self.transition = Some(CameraTransition::start(current_transform, transition_duration));
    }

    /// Fast `V` toggle between ThirdPerson and FirstPerson, restoring the remembered 3rd-person distance.
    pub fn toggle_pilot_view(&mut self, current_transform: &Transform, transition_duration: f32) {
        if self.control_mode != ControlMode::Pilot {
            return;
        }
        match self.pilot.view {
            PilotView::ThirdPerson => {
                self.pilot.saved_third_person_distance = self
                    .pilot
                    .third_person_distance
                    .clamp(PILOT_3P_MIN_DISTANCE, PILOT_3P_MAX_DISTANCE);
                self.pilot.view = PilotView::FirstPerson;
            }
            PilotView::FirstPerson => {
                let restored = self
                    .pilot
                    .saved_third_person_distance
                    .clamp(PILOT_3P_MIN_DISTANCE, PILOT_3P_MAX_DISTANCE);
                self.pilot.third_person_distance = restored;
                self.pilot.smoothed_third_person_distance = restored;
                self.pilot.view = PilotView::ThirdPerson;
            }
        }
        self.transition = Some(CameraTransition::start(current_transform, transition_duration));
    }

    /// Explicitly sets Pilot viewpoint (e.g. from `UiCommand::SetCameraMode`).
    pub fn set_pilot_view(
        &mut self,
        target_view: PilotView,
        current_transform: &Transform,
        transition_duration: f32,
    ) {
        if self.pilot.view == target_view {
            return;
        }
        match target_view {
            PilotView::FirstPerson => {
                self.pilot.saved_third_person_distance = self
                    .pilot
                    .third_person_distance
                    .clamp(PILOT_3P_MIN_DISTANCE, PILOT_3P_MAX_DISTANCE);
                self.pilot.view = PilotView::FirstPerson;
            }
            PilotView::ThirdPerson => {
                let restored = self
                    .pilot
                    .saved_third_person_distance
                    .clamp(PILOT_3P_MIN_DISTANCE, PILOT_3P_MAX_DISTANCE);
                self.pilot.third_person_distance = restored;
                self.pilot.smoothed_third_person_distance = restored;
                self.pilot.view = PilotView::ThirdPerson;
            }
        }
        self.transition = Some(CameraTransition::start(current_transform, transition_duration));
    }

    /// Applies continuous user zoom input in Pilot mode (`delta_in > 0` zooms closer toward eyes,
    /// `delta_in < 0` zooms back out into ThirdPerson). Returns `true` if `PilotView` changed.
    pub fn apply_pilot_zoom(
        &mut self,
        delta_in: f32,
        current_transform: &Transform,
        transition_duration: f32,
    ) -> bool {
        if self.control_mode != ControlMode::Pilot || delta_in.abs() <= f32::EPSILON {
            return false;
        }

        match self.pilot.view {
            PilotView::ThirdPerson => {
                if delta_in > 0.0 {
                    let next = self.pilot.third_person_distance - delta_in;
                    // Compare against the clamp itself so small trackpad/key increments
                    // can reach first person even at high frame rates.
                    if next <= PILOT_3P_MIN_DISTANCE {
                        // Crossed close limit by explicit user zoom-in -> smoothly enter FirstPerson.
                        if self.pilot.saved_third_person_distance < PILOT_3P_MIN_DISTANCE {
                            self.pilot.saved_third_person_distance = 5.0;
                        }
                        self.pilot.third_person_distance = PILOT_3P_MIN_DISTANCE;
                        self.pilot.view = PilotView::FirstPerson;
                        self.transition = Some(CameraTransition::start(
                            current_transform,
                            (transition_duration * 0.75).max(0.12),
                        ));
                        return true;
                    } else {
                        let clamped = next.clamp(PILOT_3P_MIN_DISTANCE, PILOT_3P_MAX_DISTANCE);
                        self.pilot.third_person_distance = clamped;
                        if clamped >= PILOT_3P_MIN_DISTANCE + 0.35 {
                            self.pilot.saved_third_person_distance = clamped;
                        }
                    }
                } else {
                    let next = (self.pilot.third_person_distance - delta_in)
                        .clamp(PILOT_3P_MIN_DISTANCE, PILOT_3P_MAX_DISTANCE);
                    self.pilot.third_person_distance = next;
                    self.pilot.saved_third_person_distance = next;
                }
                false
            }
            PilotView::FirstPerson => {
                if delta_in < 0.0 {
                    // Explicit user zoom-out from FirstPerson -> smoothly return to ThirdPerson.
                    let out_dist = (PILOT_3P_MIN_DISTANCE + (-delta_in).min(1.8))
                        .clamp(PILOT_3P_MIN_DISTANCE, PILOT_3P_MAX_DISTANCE);
                    self.pilot.view = PilotView::ThirdPerson;
                    self.pilot.third_person_distance = out_dist;
                    self.pilot.smoothed_third_person_distance = out_dist;
                    self.transition = Some(CameraTransition::start(
                        current_transform,
                        (transition_duration * 0.75).max(0.12),
                    ));
                    return true;
                }
                false
            }
        }
    }
}

/// Marker for the purely local primitive direction/aim indicator rendered in front of the piloted cube.
#[derive(Component)]
pub struct PilotDirectionMarkerVisual;

/// Marker for the purely local ground cursor shown while RTS `M` MoveTo order mode is armed.
#[derive(Component)]
pub struct RtsOrderCursorVisual;

/// Marker for the local cube's selection ring child mesh so its visibility reflects [`SelectionState`].
#[derive(Component)]
pub struct LocalSelectionRingVisual;

/// Resolves Third-Person camera boom against the static arena floor and four perimeter walls.
///
/// Guarantees the rendered camera never clips outside the arena walls/floor AND never gets
/// squeezed inside the player's own cube (elevating slightly above the cube when backed into
/// a wall, without ever switching into First-Person automatically).
pub fn resolve_arena_camera_obstacles(
    pivot: Vec3,
    cube_pos: Vec3,
    desired_pos: Vec3,
    arena_half_extent: f32,
) -> Vec3 {
    let dir = desired_pos - pivot;
    let wall_limit = (arena_half_extent - CAMERA_WALL_CLEARANCE).max(1.0);
    let mut t_max = 1.0_f32;

    // X walls: x <= +wall_limit and x >= -wall_limit
    if dir.x.abs() > 1e-5 {
        if desired_pos.x > wall_limit {
            t_max = t_max.min(((wall_limit - pivot.x) / dir.x).clamp(0.05, 1.0));
        } else if desired_pos.x < -wall_limit {
            t_max = t_max.min(((-wall_limit - pivot.x) / dir.x).clamp(0.05, 1.0));
        }
    }
    // Z walls: z <= +wall_limit and z >= -wall_limit
    if dir.z.abs() > 1e-5 {
        if desired_pos.z > wall_limit {
            t_max = t_max.min(((wall_limit - pivot.z) / dir.z).clamp(0.05, 1.0));
        } else if desired_pos.z < -wall_limit {
            t_max = t_max.min(((-wall_limit - pivot.z) / dir.z).clamp(0.05, 1.0));
        }
    }
    // Floor plane: y >= CAMERA_FLOOR_CLEARANCE
    if dir.y < -1e-5 && desired_pos.y < CAMERA_FLOOR_CLEARANCE {
        t_max = t_max.min(((CAMERA_FLOOR_CLEARANCE - pivot.y) / dir.y).clamp(0.05, 1.0));
    }

    let mut pos = pivot + dir * t_max;
    pos.x = pos.x.clamp(-wall_limit, wall_limit);
    pos.z = pos.z.clamp(-wall_limit, wall_limit);
    pos.y = pos.y.max(CAMERA_FLOOR_CLEARANCE);

    // If a wall forces the boom too close to the cube, elevate above the cube roof so the
    // camera never enters the cube interior and never switches to First-Person due to obstacles.
    let to_cam = pos - cube_pos;
    let dist = to_cam.length();
    if dist < OBSTACLE_CUBE_CLEARANCE {
        let lift = (OBSTACLE_CUBE_CLEARANCE - dist).max(0.0);
        pos.y = pos.y.max(cube_pos.y + 1.25 + lift * 0.6);
    }

    pos
}

/// Computes normalized RTS edge-scroll vector `(right, up)` in `[-1..1]` if edge scroll is permitted.
///
/// Respects:
/// - Configured [`EdgeScrollMode`] (`Off` / `FullscreenOnly` / `Always`)
/// - Real fullscreen state (native [`WindowMode`] or browser `document.fullscreenElement`)
/// - Window focus, cursor inside window/canvas bounds, and absence of UI capture.
pub fn compute_edge_scroll_input(
    window: &Window,
    profile: &ControlsProfile,
    web_fullscreen: bool,
    pointer_blocked: bool,
) -> Vec2 {
    if pointer_blocked || !window.focused {
        return Vec2::ZERO;
    }

    let is_fullscreen = is_window_really_fullscreen(window, web_fullscreen);
    let allowed = match profile.edge_scroll.mode {
        EdgeScrollMode::Off => false,
        EdgeScrollMode::FullscreenOnly => is_fullscreen,
        EdgeScrollMode::Always => true,
    };
    if !allowed {
        return Vec2::ZERO;
    }

    let Some(cursor) = window.cursor_position() else {
        return Vec2::ZERO;
    };

    let width = window.width();
    let height = window.height();
    if width <= 1.0 || height <= 1.0 {
        return Vec2::ZERO;
    }

    // Strict bounds check: cursor outside window/canvas never scrolls.
    if cursor.x < 0.0 || cursor.y < 0.0 || cursor.x > width || cursor.y > height {
        return Vec2::ZERO;
    }

    let margin = profile.edge_scroll.margin_px.min(width * 0.25).min(height * 0.25);
    if margin <= 0.0 {
        return Vec2::ZERO;
    }

    let mut x = 0.0_f32;
    let mut y = 0.0_f32;

    if cursor.x <= margin {
        x = -((margin - cursor.x) / margin).clamp(0.0, 1.0);
    } else if cursor.x >= width - margin {
        x = ((cursor.x - (width - margin)) / margin).clamp(0.0, 1.0);
    }

    // Window Y=0 is top edge (pan forward/+Y), Y=height is bottom edge (pan backward/-Y).
    if cursor.y <= margin {
        y = ((margin - cursor.y) / margin).clamp(0.0, 1.0);
    } else if cursor.y >= height - margin {
        y = -((cursor.y - (height - margin)) / margin).clamp(0.0, 1.0);
    }

    let v = Vec2::new(x, y);
    if v.length_squared() > 1.0 {
        v.normalize()
    } else {
        v
    }
}

/// Checks real fullscreen state across both native OS windows and browser canvas fullscreen.
pub fn is_window_really_fullscreen(window: &Window, web_fullscreen: bool) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = window;
        web_fullscreen
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = web_fullscreen;
        matches!(
            window.mode,
            WindowMode::Fullscreen(..) | WindowMode::BorderlessFullscreen(..)
        )
    }
}

/// Applies cursor grab/visibility cleanly, respecting Web Pointer Lock constraints.
pub fn sync_pointer_lock(
    cursor_options: &mut CursorOptions,
    window_focused: bool,
    ui_captured: bool,
    controller: &mut ArenaCameraController,
) {
    let should_lock = controller.control_mode == ControlMode::Pilot
        && controller.pilot.want_pointer_lock
        && window_focused
        && !ui_captured;

    if should_lock {
        if cursor_options.grab_mode != CursorGrabMode::Locked {
            cursor_options.grab_mode = CursorGrabMode::Locked;
        }
        cursor_options.visible = false;
        controller.pilot.pointer_locked = true;
    } else {
        if cursor_options.grab_mode != CursorGrabMode::None {
            cursor_options.grab_mode = CursorGrabMode::None;
        }
        if !cursor_options.visible {
            cursor_options.visible = true;
        }
        controller.pilot.pointer_locked = false;
    }
}

/// Ray-box intersection test in world space for selecting a cube in RTS mode.
pub fn ray_intersects_cube(ray: Ray3d, center: Vec3, half_extent: f32) -> Option<f32> {
    // Slightly generous pick box (1.18x) so selecting a moving cube feels crisp without misclicks.
    let h = half_extent * 1.18;
    let min = center - Vec3::splat(h);
    let max = center + Vec3::splat(h);

    let mut tmin = f32::NEG_INFINITY;
    let mut tmax = f32::INFINITY;

    let origin = ray.origin;
    let dir = *ray.direction;

    for axis in 0..3 {
        let o = origin[axis];
        let d = dir[axis];
        let bmin = min[axis];
        let bmax = max[axis];
        if d.abs() < 1e-6 {
            if o < bmin || o > bmax {
                return None;
            }
        } else {
            let inv_d = 1.0 / d;
            let mut t1 = (bmin - o) * inv_d;
            let mut t2 = (bmax - o) * inv_d;
            if t1 > t2 {
                std::mem::swap(&mut t1, &mut t2);
            }
            tmin = tmin.max(t1);
            tmax = tmax.min(t2);
            if tmin > tmax {
                return None;
            }
        }
    }

    if tmax >= 0.0 {
        Some(tmin.max(0.0))
    } else {
        None
    }
}

pub fn wrap_angle(mut rad: f32) -> f32 {
    while rad > PI {
        rad -= 2.0 * PI;
    }
    while rad < -PI {
        rad += 2.0 * PI;
    }
    rad
}
