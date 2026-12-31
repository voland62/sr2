//! Semantic action input abstraction (Phase 2 · Task 2.1.1) built on `leafwing-input-manager`.
//!
//! Separates physical input bindings from gameplay/camera actions, supports runtime
//! context switching (`Rts`, `DirectControl`, `UiCapture`), and loads user-editable
//! control/sensitivity profiles without recompiling (default: SR2 Classic Planetary Battle).

use bevy::prelude::*;
use leafwing_input_manager::prelude::*;
use serde::{Deserialize, Serialize};

/// Semantic actions for the SR2 Walking Cube arena.
///
/// Physical keys, mouse buttons, wheels, and future gamepad/touch controls are bound
/// exclusively via [`ControlsProfile`] into [`InputMap<ArenaAction>`].
#[derive(Actionlike, PartialEq, Eq, Clone, Copy, Hash, Debug, Reflect)]
pub enum ArenaAction {
    /// RTS horizontal camera pan (WASD / Arrows by default; future gamepad stick / touch drag).
    #[actionlike(DualAxis)]
    CameraPan,
    /// RTS yaw rotation via discrete keys (Home/End and `[` / `]` by default).
    #[actionlike(Axis)]
    CameraRotateYaw,
    /// Optional modifier button to orbit RTS camera with mouse motion (Middle Mouse by default).
    CameraRotateHold,
    /// Camera tilt/pitch via discrete keys (PageUp/PageDown by default; RTS & Pilot).
    #[actionlike(Axis)]
    CameraTiltKeys,
    /// Camera tilt/pitch via mouse wheel (unmodified scroll wheel by default; RTS & Pilot).
    #[actionlike(Axis)]
    CameraTiltWheel,
    /// Camera zoom via discrete keys (optional, customizable in user profile).
    #[actionlike(Axis)]
    CameraZoomKeys,
    /// Camera zoom via modifier + mouse wheel (`Ctrl + Wheel` by default; never triggers tilt).
    #[actionlike(Axis)]
    CameraZoomWheel,
    /// Modifier button held to switch scroll wheel from tilt to zoom (`ControlLeft`/`ControlRight`).
    CameraZoomModifier,
    /// Reset RTS camera orientation and zoom to defaults (`\` / Backslash by default).
    CameraReset,

    /// Select own cube in RTS mode, or confirm target ground point during MoveOrder mode (LMB).
    PrimarySelect,
    /// Arm explicit MoveTo ground-target order mode in RTS (`M` by default; cancel with `Esc`).
    EnterMoveOrderMode,
    /// Quick direct MoveTo order in RTS (RMB by default).
    QuickMoveOrder,

    /// Direct pilot planar movement (WASD / Arrows by default; future gamepad stick / virtual pad).
    #[actionlike(DualAxis)]
    PilotMove,
    /// Direct pilot aim / camera look delta (Mouse motion by default; future right stick / touch).
    #[actionlike(DualAxis)]
    PilotAim,
    /// Continuous Pilot camera zoom along the 3rd-person -> 1st-person boom trajectory (Mouse wheel by default).
    #[actionlike(Axis)]
    PilotZoomWheel,
    /// Optional discrete keys for continuous Pilot camera zoom.
    #[actionlike(Axis)]
    PilotZoomKeys,
    /// Semantic fire action in Pilot mode (LMB by default; action-only placeholder until Task 2.2).
    Fire,

    /// Toggle between RTS and Pilot control modes (`Space` / `Enter` by default).
    ToggleControlMode,
    /// Toggle between Third-Person and First-Person views in Pilot mode (`V` by default).
    TogglePilotView,
    /// Cancel active RTS order mode or exit Pilot mode back to RTS (`Esc` by default).
    CancelAction,
}

/// Active input routing context.
#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum InputContext {
    #[default]
    Rts,
    DirectControl,
    UiCapture,
}

/// Marker component for the singleton entity holding [`InputMap<ArenaAction>`] and [`ActionState<ArenaAction>`].
#[derive(Component)]
pub struct ArenaInputController;

/// Tracks purely local input-layer transition state to prevent stuck buttons and UI key leaks.
#[derive(Resource, Debug, Default)]
pub struct InputContextGuard {
    pub prev_context: InputContext,
    pub was_window_focused: bool,
    /// Suppresses one-shot triggers for a single frame immediately after leaving UI capture
    /// so `Enter` submitting the room field never leaks into gameplay mode toggles.
    pub ui_exit_grace_frames: u8,
}

/// Purely local telemetry/debug state for semantic actions that do not yet have Task 2.2 combat effects.
#[derive(Resource, Debug, Default, Clone, Copy)]
pub struct InputDebugState {
    pub fire_pressed: bool,
    pub fire_just_pressed: bool,
    pub fire_count: u64,
}

/// Configurable edge-scrolling policy for RTS mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeScrollMode {
    /// Edge scrolling disabled.
    Off,
    /// Edge scrolling active only when the game window/canvas is genuinely fullscreen (default).
    #[default]
    FullscreenOnly,
    /// Edge scrolling active whenever the cursor is inside the focused RTS window/canvas.
    Always,
}

impl EdgeScrollMode {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "disabled" | "false" | "0" => Some(Self::Off),
            "fullscreen" | "fullscreen_only" | "fullscreen-only" => Some(Self::FullscreenOnly),
            "always" | "on" | "true" | "1" => Some(Self::Always),
            _ => None,
        }
    }
}

/// Edge-scrolling settings for RTS mode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EdgeScrollSettings {
    pub mode: EdgeScrollMode,
    /// Pan speed in arena meters per second at the screen edge.
    pub speed: f32,
    /// Active border width in logical pixels from each edge of the window/canvas.
    pub margin_px: f32,
}

impl Default for EdgeScrollSettings {
    fn default() -> Self {
        Self {
            mode: EdgeScrollMode::FullscreenOnly,
            speed: 22.0,
            margin_px: 20.0,
        }
    }
}

/// Camera and aiming sensitivities customizable without recompiling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SensitivitySettings {
    pub rts_pan_speed: f32,
    pub rts_rotate_key_speed: f32,
    pub rts_rotate_mouse_sensitivity: f32,
    pub rts_tilt_key_speed: f32,
    pub rts_tilt_wheel_sensitivity: f32,
    pub rts_zoom_key_speed: f32,
    pub rts_zoom_wheel_sensitivity: f32,
    pub pilot_aim_sensitivity: f32,
    pub pilot_aim_invert_y: bool,
    pub pilot_tilt_key_speed: f32,
    pub pilot_zoom_wheel_sensitivity: f32,
    pub pilot_zoom_key_speed: f32,
    pub pilot_third_person_distance: f32,
    pub camera_transition_duration_secs: f32,
}

impl Default for SensitivitySettings {
    fn default() -> Self {
        Self {
            rts_pan_speed: 24.0,
            rts_rotate_key_speed: 1.85,
            rts_rotate_mouse_sensitivity: 0.0055,
            rts_tilt_key_speed: 1.25,
            rts_tilt_wheel_sensitivity: 0.085,
            rts_zoom_key_speed: 22.0,
            rts_zoom_wheel_sensitivity: 3.2,
            pilot_aim_sensitivity: 0.0032,
            pilot_aim_invert_y: false,
            pilot_tilt_key_speed: 1.15,
            pilot_zoom_wheel_sensitivity: 1.15,
            pilot_zoom_key_speed: 8.0,
            pilot_third_person_distance: 7.0,
            camera_transition_duration_secs: 0.26,
        }
    }
}

/// User-editable physical key/mouse bindings (defaults follow SR2 Classic Planetary Battle §4.4–4.5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyBindingsConfig {
    pub pan_up: Vec<String>,
    pub pan_down: Vec<String>,
    pub pan_left: Vec<String>,
    pub pan_right: Vec<String>,
    pub camera_rotate_left: Vec<String>,
    pub camera_rotate_right: Vec<String>,
    pub camera_rotate_hold: Vec<String>,
    pub camera_tilt_up: Vec<String>,
    pub camera_tilt_down: Vec<String>,
    pub camera_tilt_wheel: bool,
    pub camera_zoom_modifier: Vec<String>,
    pub camera_zoom_wheel_with_modifier: bool,
    pub camera_zoom_in: Vec<String>,
    pub camera_zoom_out: Vec<String>,
    pub camera_reset: Vec<String>,
    pub primary_select: Vec<String>,
    pub move_order_mode: Vec<String>,
    pub quick_move_order: Vec<String>,
    pub pilot_forward: Vec<String>,
    pub pilot_backward: Vec<String>,
    pub pilot_left: Vec<String>,
    pub pilot_right: Vec<String>,
    pub pilot_zoom_wheel: bool,
    pub pilot_zoom_in: Vec<String>,
    pub pilot_zoom_out: Vec<String>,
    pub fire: Vec<String>,
    pub toggle_control_mode: Vec<String>,
    pub toggle_pilot_view: Vec<String>,
    pub cancel: Vec<String>,
}

impl Default for KeyBindingsConfig {
    fn default() -> Self {
        Self::classic()
    }
}

impl KeyBindingsConfig {
    /// Default SR2 "Classic" Planetary Battle profile (§4.4–4.5).
    pub fn classic() -> Self {
        Self {
            pan_up: vec!["KeyW".into(), "ArrowUp".into()],
            pan_down: vec!["KeyS".into(), "ArrowDown".into()],
            pan_left: vec!["KeyA".into(), "ArrowLeft".into()],
            pan_right: vec!["KeyD".into(), "ArrowRight".into()],
            camera_rotate_left: vec!["Home".into(), "BracketLeft".into()],
            camera_rotate_right: vec!["End".into(), "BracketRight".into()],
            camera_rotate_hold: vec!["MouseMiddle".into()],
            camera_tilt_up: vec!["PageUp".into()],
            camera_tilt_down: vec!["PageDown".into()],
            camera_tilt_wheel: true,
            camera_zoom_modifier: vec!["ControlLeft".into(), "ControlRight".into()],
            camera_zoom_wheel_with_modifier: true,
            camera_zoom_in: Vec::new(),
            camera_zoom_out: Vec::new(),
            camera_reset: vec!["Backslash".into()],
            primary_select: vec!["MouseLeft".into()],
            move_order_mode: vec!["KeyM".into()],
            quick_move_order: vec!["MouseRight".into()],
            pilot_forward: vec!["KeyW".into(), "ArrowUp".into()],
            pilot_backward: vec!["KeyS".into(), "ArrowDown".into()],
            pilot_left: vec!["KeyA".into(), "ArrowLeft".into()],
            pilot_right: vec!["KeyD".into(), "ArrowRight".into()],
            pilot_zoom_wheel: true,
            pilot_zoom_in: Vec::new(),
            pilot_zoom_out: Vec::new(),
            fire: vec!["MouseLeft".into()],
            toggle_control_mode: vec!["Space".into(), "Enter".into(), "NumpadEnter".into()],
            toggle_pilot_view: vec!["KeyV".into()],
            cancel: vec!["Escape".into()],
        }
    }
}

/// Complete user-editable controls profile persisted as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ControlsProfile {
    pub profile_name: String,
    pub bindings: KeyBindingsConfig,
    pub sensitivity: SensitivitySettings,
    pub edge_scroll: EdgeScrollSettings,
}

impl Default for ControlsProfile {
    fn default() -> Self {
        Self::classic()
    }
}

impl ControlsProfile {
    pub fn classic() -> Self {
        Self {
            profile_name: "classic".to_string(),
            bindings: KeyBindingsConfig::classic(),
            sensitivity: SensitivitySettings::default(),
            edge_scroll: EdgeScrollSettings::default(),
        }
    }

    pub fn to_pretty_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }

    /// Parses a JSON profile with safe clamping and fallback to `"classic"` defaults on any error.
    pub fn from_json_with_fallback(raw: &str) -> (Self, Vec<String>) {
        match serde_json::from_str::<ControlsProfile>(raw) {
            Ok(mut profile) => {
                let warnings = profile.sanitize();
                (profile, warnings)
            }
            Err(err) => (
                Self::classic(),
                vec![format!(
                    "Invalid controls profile JSON ({err}); falling back to 'classic' defaults"
                )],
            ),
        }
    }

    /// Clamps numeric fields to safe finite ranges so malformed values never break camera or movement.
    pub fn sanitize(&mut self) -> Vec<String> {
        let mut warnings = Vec::new();
        let def = Self::classic();

        if self.profile_name.trim().is_empty() {
            self.profile_name = def.profile_name;
        }

        sanitize_f32(
            &mut self.sensitivity.rts_pan_speed,
            def.sensitivity.rts_pan_speed,
            2.0,
            120.0,
            "sensitivity.rts_pan_speed",
            &mut warnings,
        );
        sanitize_f32(
            &mut self.sensitivity.rts_rotate_key_speed,
            def.sensitivity.rts_rotate_key_speed,
            0.2,
            8.0,
            "sensitivity.rts_rotate_key_speed",
            &mut warnings,
        );
        sanitize_f32(
            &mut self.sensitivity.rts_rotate_mouse_sensitivity,
            def.sensitivity.rts_rotate_mouse_sensitivity,
            0.0005,
            0.05,
            "sensitivity.rts_rotate_mouse_sensitivity",
            &mut warnings,
        );
        sanitize_f32(
            &mut self.sensitivity.rts_tilt_key_speed,
            def.sensitivity.rts_tilt_key_speed,
            0.2,
            6.0,
            "sensitivity.rts_tilt_key_speed",
            &mut warnings,
        );
        sanitize_f32(
            &mut self.sensitivity.rts_tilt_wheel_sensitivity,
            def.sensitivity.rts_tilt_wheel_sensitivity,
            0.005,
            0.5,
            "sensitivity.rts_tilt_wheel_sensitivity",
            &mut warnings,
        );
        sanitize_f32(
            &mut self.sensitivity.rts_zoom_key_speed,
            def.sensitivity.rts_zoom_key_speed,
            2.0,
            120.0,
            "sensitivity.rts_zoom_key_speed",
            &mut warnings,
        );
        sanitize_f32(
            &mut self.sensitivity.rts_zoom_wheel_sensitivity,
            def.sensitivity.rts_zoom_wheel_sensitivity,
            0.2,
            20.0,
            "sensitivity.rts_zoom_wheel_sensitivity",
            &mut warnings,
        );
        sanitize_f32(
            &mut self.sensitivity.pilot_aim_sensitivity,
            def.sensitivity.pilot_aim_sensitivity,
            0.0003,
            0.03,
            "sensitivity.pilot_aim_sensitivity",
            &mut warnings,
        );
        sanitize_f32(
            &mut self.sensitivity.pilot_tilt_key_speed,
            def.sensitivity.pilot_tilt_key_speed,
            0.2,
            6.0,
            "sensitivity.pilot_tilt_key_speed",
            &mut warnings,
        );
        sanitize_f32(
            &mut self.sensitivity.pilot_zoom_wheel_sensitivity,
            def.sensitivity.pilot_zoom_wheel_sensitivity,
            0.15,
            8.0,
            "sensitivity.pilot_zoom_wheel_sensitivity",
            &mut warnings,
        );
        sanitize_f32(
            &mut self.sensitivity.pilot_zoom_key_speed,
            def.sensitivity.pilot_zoom_key_speed,
            1.0,
            30.0,
            "sensitivity.pilot_zoom_key_speed",
            &mut warnings,
        );
        sanitize_f32(
            &mut self.sensitivity.pilot_third_person_distance,
            def.sensitivity.pilot_third_person_distance,
            2.15,
            14.0,
            "sensitivity.pilot_third_person_distance",
            &mut warnings,
        );
        sanitize_f32(
            &mut self.sensitivity.camera_transition_duration_secs,
            def.sensitivity.camera_transition_duration_secs,
            0.05,
            1.5,
            "sensitivity.camera_transition_duration_secs",
            &mut warnings,
        );
        sanitize_f32(
            &mut self.edge_scroll.speed,
            def.edge_scroll.speed,
            2.0,
            120.0,
            "edge_scroll.speed",
            &mut warnings,
        );
        sanitize_f32(
            &mut self.edge_scroll.margin_px,
            def.edge_scroll.margin_px,
            4.0,
            160.0,
            "edge_scroll.margin_px",
            &mut warnings,
        );

        warnings
    }

    /// Loads the controls profile on native desktop targets without failing startup on invalid files.
    ///
    /// Search order:
    /// 1. Explicit CLI path (`--controls <PATH>`)
    /// 2. `SR2_CONTROLS_PATH` environment variable
    /// 3. `./sr2-controls.json` in the current working directory
    /// 4. `$XDG_CONFIG_HOME/sr2/controls.json` (or `$HOME/.config/sr2/controls.json`)
    /// 5. Built-in `"classic"` defaults
    #[cfg(not(target_arch = "wasm32"))]
    pub fn load_native(explicit_path: Option<&str>) -> (Self, String, Vec<String>) {
        use std::path::PathBuf;

        let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
        if let Some(p) = explicit_path.filter(|s| !s.trim().is_empty()) {
            candidates.push((PathBuf::from(p), true));
        } else {
            if let Ok(env_path) = std::env::var("SR2_CONTROLS_PATH")
                && !env_path.trim().is_empty()
            {
                candidates.push((PathBuf::from(env_path), true));
            }
            candidates.push((PathBuf::from("sr2-controls.json"), false));
            if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
                && !xdg.trim().is_empty()
            {
                candidates.push((PathBuf::from(xdg).join("sr2").join("controls.json"), false));
            } else if let Ok(home) = std::env::var("HOME")
                && !home.trim().is_empty()
            {
                candidates.push((
                    PathBuf::from(home)
                        .join(".config")
                        .join("sr2")
                        .join("controls.json"),
                    false,
                ));
            }
        }

        for (path, warn_if_missing) in candidates {
            match std::fs::read_to_string(&path) {
                Ok(raw) => {
                    let (profile, warnings) = Self::from_json_with_fallback(&raw);
                    return (profile, path.display().to_string(), warnings);
                }
                Err(err) => {
                    if warn_if_missing {
                        return (
                            Self::classic(),
                            "built-in:classic".to_string(),
                            vec![format!(
                                "Failed to read controls profile '{}' ({err}); falling back to 'classic' defaults",
                                path.display()
                            )],
                        );
                    }
                }
            }
        }

        (Self::classic(), "built-in:classic".to_string(), Vec::new())
    }
}

fn sanitize_f32(
    value: &mut f32,
    default: f32,
    min: f32,
    max: f32,
    field: &str,
    warnings: &mut Vec<String>,
) {
    if !value.is_finite() {
        warnings.push(format!("{field} is not finite; restored default {default}"));
        *value = default;
    } else {
        let clamped = value.clamp(min, max);
        if (clamped - *value).abs() > f32::EPSILON {
            warnings.push(format!(
                "{field}={} out of range [{min}, {max}]; clamped to {clamped}",
                *value
            ));
            *value = clamped;
        }
    }
}

/// Active controls resource inside the Bevy app.
#[derive(Resource, Debug, Clone)]
pub struct ActiveControls {
    pub profile: ControlsProfile,
    pub source_label: String,
    pub warnings: Vec<String>,
    pub dirty: bool,
}

impl ActiveControls {
    pub fn new(profile: ControlsProfile, source_label: String, warnings: Vec<String>) -> Self {
        Self {
            profile,
            source_label,
            warnings,
            dirty: true,
        }
    }
}

impl Default for ActiveControls {
    fn default() -> Self {
        Self::new(
            ControlsProfile::classic(),
            "built-in:classic".to_string(),
            Vec::new(),
        )
    }
}

#[derive(Clone, Copy, Debug)]
enum ParsedButton {
    Key(KeyCode),
    Mouse(MouseButton),
}

impl ParsedButton {
    fn insert_into(self, map: &mut InputMap<ArenaAction>, action: ArenaAction) {
        match self {
            Self::Key(key) => {
                map.insert(action, key);
            }
            Self::Mouse(btn) => {
                map.insert(action, btn);
            }
        }
    }

    fn insert_axis(
        neg: Self,
        pos: Self,
        map: &mut InputMap<ArenaAction>,
        action: ArenaAction,
    ) {
        match (neg, pos) {
            (Self::Key(a), Self::Key(b)) => {
                map.insert_axis(action, VirtualAxis::new(a, b));
            }
            (Self::Mouse(a), Self::Mouse(b)) => {
                map.insert_axis(action, VirtualAxis::new(a, b));
            }
            (Self::Key(a), Self::Mouse(b)) => {
                map.insert_axis(action, VirtualAxis::new(a, b));
            }
            (Self::Mouse(a), Self::Key(b)) => {
                map.insert_axis(action, VirtualAxis::new(a, b));
            }
        }
    }

    fn insert_dpad(
        up: Self,
        down: Self,
        left: Self,
        right: Self,
        map: &mut InputMap<ArenaAction>,
        action: ArenaAction,
    ) {
        match (up, down, left, right) {
            (Self::Key(u), Self::Key(d), Self::Key(l), Self::Key(r)) => {
                map.insert_dual_axis(action, VirtualDPad::new(u, d, l, r));
            }
            _ => {
                // Heterogeneous buttonlike combinations supported via boxed trait objects.
                fn to_box(b: ParsedButton) -> Box<dyn Buttonlike> {
                    match b {
                        ParsedButton::Key(k) => Box::new(k),
                        ParsedButton::Mouse(m) => Box::new(m),
                    }
                }
                map.insert_dual_axis(
                    action,
                    VirtualDPad {
                        up: to_box(up),
                        down: to_box(down),
                        left: to_box(left),
                        right: to_box(right),
                        processors: Vec::new(),
                    },
                );
            }
        }
    }

    fn insert_wheel_chord(self, map: &mut InputMap<ArenaAction>, action: ArenaAction) {
        match self {
            Self::Key(key) => {
                map.insert_axis(action, AxislikeChord::new(key, MouseScrollAxis::Y));
            }
            Self::Mouse(btn) => {
                map.insert_axis(action, AxislikeChord::new(btn, MouseScrollAxis::Y));
            }
        }
    }
}

/// Builds a [`leafwing_input_manager::prelude::InputMap<ArenaAction>`] from a [`ControlsProfile`],
/// safely falling back to `"classic"` bindings for any required action whose custom tokens fail.
pub fn build_input_map(profile: &ControlsProfile) -> (InputMap<ArenaAction>, Vec<String>) {
    let mut map = InputMap::<ArenaAction>::default();
    let mut warnings = Vec::new();
    let defaults = KeyBindingsConfig::classic();
    let b = &profile.bindings;

    // 1. RTS Camera Pan (DualAxis)
    insert_dpad_from_lists(
        &mut map,
        ArenaAction::CameraPan,
        (&b.pan_up, &b.pan_down, &b.pan_left, &b.pan_right),
        (
            &defaults.pan_up,
            &defaults.pan_down,
            &defaults.pan_left,
            &defaults.pan_right,
        ),
        "camera_pan",
        &mut warnings,
    );

    // 2. RTS Camera Rotate Yaw (Axis: negative = left/CCW, positive = right/CW)
    insert_axis_from_lists(
        &mut map,
        ArenaAction::CameraRotateYaw,
        &b.camera_rotate_left,
        &b.camera_rotate_right,
        &defaults.camera_rotate_left,
        &defaults.camera_rotate_right,
        "camera_rotate",
        true,
        &mut warnings,
    );

    // 3. Optional RTS Camera Rotate Drag Hold (empty list allowed so user can disable mouse-drag rotate)
    insert_buttons_from_list(
        &mut map,
        ArenaAction::CameraRotateHold,
        &b.camera_rotate_hold,
        &defaults.camera_rotate_hold,
        "camera_rotate_hold",
        false,
        &mut warnings,
    );

    // 4. Camera Tilt Keys (PageUp / PageDown) & Wheel
    insert_axis_from_lists(
        &mut map,
        ArenaAction::CameraTiltKeys,
        &b.camera_tilt_down,
        &b.camera_tilt_up,
        &defaults.camera_tilt_down,
        &defaults.camera_tilt_up,
        "camera_tilt",
        true,
        &mut warnings,
    );
    if b.camera_tilt_wheel {
        map.insert_axis(ArenaAction::CameraTiltWheel, MouseScrollAxis::Y);
    }

    // 5. Camera Zoom (Ctrl + Wheel + optional keys)
    let zoom_mods = parse_button_list(
        &b.camera_zoom_modifier,
        "camera_zoom_modifier",
        &mut warnings,
    );
    let effective_zoom_mods = if zoom_mods.is_empty() && b.camera_zoom_wheel_with_modifier {
        warnings.push(
            "camera_zoom_modifier parsed empty while wheel zoom is enabled; restored classic Ctrl defaults"
                .to_string(),
        );
        parse_button_list(&defaults.camera_zoom_modifier, "camera_zoom_modifier", &mut Vec::new())
    } else {
        zoom_mods
    };
    for m in &effective_zoom_mods {
        m.insert_into(&mut map, ArenaAction::CameraZoomModifier);
        if b.camera_zoom_wheel_with_modifier {
            m.insert_wheel_chord(&mut map, ArenaAction::CameraZoomWheel);
        }
    }
    insert_axis_from_lists(
        &mut map,
        ArenaAction::CameraZoomKeys,
        &b.camera_zoom_out,
        &b.camera_zoom_in,
        &defaults.camera_zoom_out,
        &defaults.camera_zoom_in,
        "camera_zoom_keys",
        false,
        &mut warnings,
    );

    // 6. Camera Reset (`\`)
    insert_buttons_from_list(
        &mut map,
        ArenaAction::CameraReset,
        &b.camera_reset,
        &defaults.camera_reset,
        "camera_reset",
        true,
        &mut warnings,
    );

    // 7. RTS Selection & Orders
    insert_buttons_from_list(
        &mut map,
        ArenaAction::PrimarySelect,
        &b.primary_select,
        &defaults.primary_select,
        "primary_select",
        true,
        &mut warnings,
    );
    insert_buttons_from_list(
        &mut map,
        ArenaAction::EnterMoveOrderMode,
        &b.move_order_mode,
        &defaults.move_order_mode,
        "move_order_mode",
        true,
        &mut warnings,
    );
    insert_buttons_from_list(
        &mut map,
        ArenaAction::QuickMoveOrder,
        &b.quick_move_order,
        &defaults.quick_move_order,
        "quick_move_order",
        false,
        &mut warnings,
    );

    // 8. Pilot Movement, Aim, Fire
    insert_dpad_from_lists(
        &mut map,
        ArenaAction::PilotMove,
        (
            &b.pilot_forward,
            &b.pilot_backward,
            &b.pilot_left,
            &b.pilot_right,
        ),
        (
            &defaults.pilot_forward,
            &defaults.pilot_backward,
            &defaults.pilot_left,
            &defaults.pilot_right,
        ),
        "pilot_move",
        &mut warnings,
    );
    map.insert_dual_axis(ArenaAction::PilotAim, MouseMove::default());
    if b.pilot_zoom_wheel {
        map.insert_axis(ArenaAction::PilotZoomWheel, MouseScrollAxis::Y);
    }
    insert_axis_from_lists(
        &mut map,
        ArenaAction::PilotZoomKeys,
        &b.pilot_zoom_out,
        &b.pilot_zoom_in,
        &defaults.pilot_zoom_out,
        &defaults.pilot_zoom_in,
        "pilot_zoom_keys",
        false,
        &mut warnings,
    );
    insert_buttons_from_list(
        &mut map,
        ArenaAction::Fire,
        &b.fire,
        &defaults.fire,
        "fire",
        true,
        &mut warnings,
    );

    // 9. Mode Switching & Cancel
    insert_buttons_from_list(
        &mut map,
        ArenaAction::ToggleControlMode,
        &b.toggle_control_mode,
        &defaults.toggle_control_mode,
        "toggle_control_mode",
        true,
        &mut warnings,
    );
    insert_buttons_from_list(
        &mut map,
        ArenaAction::TogglePilotView,
        &b.toggle_pilot_view,
        &defaults.toggle_pilot_view,
        "toggle_pilot_view",
        true,
        &mut warnings,
    );
    insert_buttons_from_list(
        &mut map,
        ArenaAction::CancelAction,
        &b.cancel,
        &defaults.cancel,
        "cancel",
        true,
        &mut warnings,
    );

    (map, warnings)
}

fn parse_button_list(
    tokens: &[String],
    field: &str,
    warnings: &mut Vec<String>,
) -> Vec<ParsedButton> {
    let mut out = Vec::new();
    for tok in tokens {
        if let Some(parsed) = parse_binding_token(tok) {
            out.push(parsed);
        } else {
            warnings.push(format!("Unknown binding token '{tok}' in '{field}' (ignored)"));
        }
    }
    out
}

fn insert_buttons_from_list(
    map: &mut InputMap<ArenaAction>,
    action: ArenaAction,
    tokens: &[String],
    fallback: &[String],
    field: &str,
    required: bool,
    warnings: &mut Vec<String>,
) {
    let mut parsed = parse_button_list(tokens, field, warnings);
    if parsed.is_empty() && required {
        warnings.push(format!(
            "Action '{field}' has no valid bindings; restored classic default"
        ));
        parsed = parse_button_list(fallback, field, &mut Vec::new());
    }
    for btn in parsed {
        btn.insert_into(map, action);
    }
}

#[allow(clippy::too_many_arguments)]
fn insert_axis_from_lists(
    map: &mut InputMap<ArenaAction>,
    action: ArenaAction,
    neg_tokens: &[String],
    pos_tokens: &[String],
    neg_fallback: &[String],
    pos_fallback: &[String],
    field: &str,
    required: bool,
    warnings: &mut Vec<String>,
) {
    let mut negs = parse_button_list(neg_tokens, field, warnings);
    let mut poss = parse_button_list(pos_tokens, field, warnings);
    if (negs.is_empty() || poss.is_empty()) && required {
        warnings.push(format!(
            "Axis '{field}' missing valid negative/positive bindings; restored classic default"
        ));
        negs = parse_button_list(neg_fallback, field, &mut Vec::new());
        poss = parse_button_list(pos_fallback, field, &mut Vec::new());
    }
    let pairs = negs.len().max(poss.len());
    if negs.is_empty() || poss.is_empty() {
        return;
    }
    for i in 0..pairs {
        let neg = negs[i.min(negs.len() - 1)];
        let pos = poss[i.min(poss.len() - 1)];
        ParsedButton::insert_axis(neg, pos, map, action);
    }
}

fn insert_dpad_from_lists(
    map: &mut InputMap<ArenaAction>,
    action: ArenaAction,
    dirs: (&[String], &[String], &[String], &[String]),
    fallback: (&[String], &[String], &[String], &[String]),
    field: &str,
    warnings: &mut Vec<String>,
) {
    let mut ups = parse_button_list(dirs.0, field, warnings);
    let mut downs = parse_button_list(dirs.1, field, warnings);
    let mut lefts = parse_button_list(dirs.2, field, warnings);
    let mut rights = parse_button_list(dirs.3, field, warnings);

    if ups.is_empty() || downs.is_empty() || lefts.is_empty() || rights.is_empty() {
        warnings.push(format!(
            "DualAxis '{field}' missing valid directional bindings; restored classic default"
        ));
        ups = parse_button_list(fallback.0, field, &mut Vec::new());
        downs = parse_button_list(fallback.1, field, &mut Vec::new());
        lefts = parse_button_list(fallback.2, field, &mut Vec::new());
        rights = parse_button_list(fallback.3, field, &mut Vec::new());
    }

    let sets = ups
        .len()
        .max(downs.len())
        .max(lefts.len())
        .max(rights.len());
    for i in 0..sets {
        let u = ups[i.min(ups.len() - 1)];
        let d = downs[i.min(downs.len() - 1)];
        let l = lefts[i.min(lefts.len() - 1)];
        let r = rights[i.min(rights.len() - 1)];
        ParsedButton::insert_dpad(u, d, l, r, map, action);
    }
}

/// Parses human-readable keyboard and mouse binding tokens (case-insensitive with common aliases).
fn parse_binding_token(raw: &str) -> Option<ParsedButton> {
    let norm = raw.trim().to_ascii_lowercase().replace(['-', '_', ' '], "");
    match norm.as_str() {
        // Mouse buttons
        "mouseleft" | "lmb" | "leftmouse" => Some(ParsedButton::Mouse(MouseButton::Left)),
        "mouseright" | "rmb" | "rightmouse" => Some(ParsedButton::Mouse(MouseButton::Right)),
        "mousemiddle" | "mmb" | "middlemouse" => Some(ParsedButton::Mouse(MouseButton::Middle)),
        "mouseback" | "mouse4" => Some(ParsedButton::Mouse(MouseButton::Back)),
        "mouseforward" | "mouse5" => Some(ParsedButton::Mouse(MouseButton::Forward)),

        // Letters
        "keya" | "a" => Some(ParsedButton::Key(KeyCode::KeyA)),
        "keyb" | "b" => Some(ParsedButton::Key(KeyCode::KeyB)),
        "keyc" | "c" => Some(ParsedButton::Key(KeyCode::KeyC)),
        "keyd" | "d" => Some(ParsedButton::Key(KeyCode::KeyD)),
        "keye" | "e" => Some(ParsedButton::Key(KeyCode::KeyE)),
        "keyf" | "f" => Some(ParsedButton::Key(KeyCode::KeyF)),
        "keyg" | "g" => Some(ParsedButton::Key(KeyCode::KeyG)),
        "keyh" | "h" => Some(ParsedButton::Key(KeyCode::KeyH)),
        "keyi" | "i" => Some(ParsedButton::Key(KeyCode::KeyI)),
        "keyj" | "j" => Some(ParsedButton::Key(KeyCode::KeyJ)),
        "keyk" | "k" => Some(ParsedButton::Key(KeyCode::KeyK)),
        "keyl" | "l" => Some(ParsedButton::Key(KeyCode::KeyL)),
        "keym" | "m" => Some(ParsedButton::Key(KeyCode::KeyM)),
        "keyn" | "n" => Some(ParsedButton::Key(KeyCode::KeyN)),
        "keyo" | "o" => Some(ParsedButton::Key(KeyCode::KeyO)),
        "keyp" | "p" => Some(ParsedButton::Key(KeyCode::KeyP)),
        "keyq" | "q" => Some(ParsedButton::Key(KeyCode::KeyQ)),
        "keyr" | "r" => Some(ParsedButton::Key(KeyCode::KeyR)),
        "keys" | "s" => Some(ParsedButton::Key(KeyCode::KeyS)),
        "keyt" | "t" => Some(ParsedButton::Key(KeyCode::KeyT)),
        "keyu" | "u" => Some(ParsedButton::Key(KeyCode::KeyU)),
        "keyv" | "v" => Some(ParsedButton::Key(KeyCode::KeyV)),
        "keyw" | "w" => Some(ParsedButton::Key(KeyCode::KeyW)),
        "keyx" | "x" => Some(ParsedButton::Key(KeyCode::KeyX)),
        "keyy" | "y" => Some(ParsedButton::Key(KeyCode::KeyY)),
        "keyz" | "z" => Some(ParsedButton::Key(KeyCode::KeyZ)),

        // Digits
        "digit0" | "0" => Some(ParsedButton::Key(KeyCode::Digit0)),
        "digit1" | "1" => Some(ParsedButton::Key(KeyCode::Digit1)),
        "digit2" | "2" => Some(ParsedButton::Key(KeyCode::Digit2)),
        "digit3" | "3" => Some(ParsedButton::Key(KeyCode::Digit3)),
        "digit4" | "4" => Some(ParsedButton::Key(KeyCode::Digit4)),
        "digit5" | "5" => Some(ParsedButton::Key(KeyCode::Digit5)),
        "digit6" | "6" => Some(ParsedButton::Key(KeyCode::Digit6)),
        "digit7" | "7" => Some(ParsedButton::Key(KeyCode::Digit7)),
        "digit8" | "8" => Some(ParsedButton::Key(KeyCode::Digit8)),
        "digit9" | "9" => Some(ParsedButton::Key(KeyCode::Digit9)),

        // Navigation & arrows
        "arrowup" | "up" => Some(ParsedButton::Key(KeyCode::ArrowUp)),
        "arrowdown" | "down" => Some(ParsedButton::Key(KeyCode::ArrowDown)),
        "arrowleft" | "left" => Some(ParsedButton::Key(KeyCode::ArrowLeft)),
        "arrowright" | "right" => Some(ParsedButton::Key(KeyCode::ArrowRight)),
        "home" => Some(ParsedButton::Key(KeyCode::Home)),
        "end" => Some(ParsedButton::Key(KeyCode::End)),
        "pageup" | "pgup" => Some(ParsedButton::Key(KeyCode::PageUp)),
        "pagedown" | "pgdn" | "pgdown" => Some(ParsedButton::Key(KeyCode::PageDown)),
        "insert" => Some(ParsedButton::Key(KeyCode::Insert)),
        "delete" | "del" => Some(ParsedButton::Key(KeyCode::Delete)),

        // Punctuation & special keys
        "space" => Some(ParsedButton::Key(KeyCode::Space)),
        "enter" | "return" => Some(ParsedButton::Key(KeyCode::Enter)),
        "numpadenter" => Some(ParsedButton::Key(KeyCode::NumpadEnter)),
        "escape" | "esc" => Some(ParsedButton::Key(KeyCode::Escape)),
        "tab" => Some(ParsedButton::Key(KeyCode::Tab)),
        "backspace" => Some(ParsedButton::Key(KeyCode::Backspace)),
        "bracketleft" | "[" => Some(ParsedButton::Key(KeyCode::BracketLeft)),
        "bracketright" | "]" => Some(ParsedButton::Key(KeyCode::BracketRight)),
        "backslash" | "\\" => Some(ParsedButton::Key(KeyCode::Backslash)),
        "slash" | "/" => Some(ParsedButton::Key(KeyCode::Slash)),
        "minus" | "numpadsubtract" => Some(ParsedButton::Key(KeyCode::Minus)),
        "equal" | "equals" | "+" | "numpadadd" => Some(ParsedButton::Key(KeyCode::Equal)),
        "comma" | "," => Some(ParsedButton::Key(KeyCode::Comma)),
        "period" | "." => Some(ParsedButton::Key(KeyCode::Period)),
        "semicolon" | ";" => Some(ParsedButton::Key(KeyCode::Semicolon)),
        "quote" | "'" => Some(ParsedButton::Key(KeyCode::Quote)),
        "backquote" | "`" => Some(ParsedButton::Key(KeyCode::Backquote)),

        // Modifiers
        "controlleft" | "lctrl" | "ctrl" => Some(ParsedButton::Key(KeyCode::ControlLeft)),
        "controlright" | "rctrl" => Some(ParsedButton::Key(KeyCode::ControlRight)),
        "shiftleft" | "lshift" | "shift" => Some(ParsedButton::Key(KeyCode::ShiftLeft)),
        "shiftright" | "rshift" => Some(ParsedButton::Key(KeyCode::ShiftRight)),
        "altleft" | "lalt" | "alt" => Some(ParsedButton::Key(KeyCode::AltLeft)),
        "altright" | "ralt" => Some(ParsedButton::Key(KeyCode::AltRight)),

        // Function keys
        "f1" => Some(ParsedButton::Key(KeyCode::F1)),
        "f2" => Some(ParsedButton::Key(KeyCode::F2)),
        "f3" => Some(ParsedButton::Key(KeyCode::F3)),
        "f4" => Some(ParsedButton::Key(KeyCode::F4)),
        "f5" => Some(ParsedButton::Key(KeyCode::F5)),
        "f6" => Some(ParsedButton::Key(KeyCode::F6)),
        "f7" => Some(ParsedButton::Key(KeyCode::F7)),
        "f8" => Some(ParsedButton::Key(KeyCode::F8)),
        "f9" => Some(ParsedButton::Key(KeyCode::F9)),
        "f10" => Some(ParsedButton::Key(KeyCode::F10)),
        "f11" => Some(ParsedButton::Key(KeyCode::F11)),
        "f12" => Some(ParsedButton::Key(KeyCode::F12)),

        _ => None,
    }
}
