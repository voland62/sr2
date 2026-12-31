use bevy::input::keyboard::{Key, KeyboardInput};
use bevy::input_focus::tab_navigation::{TabIndex, TabNavigationPlugin};
use bevy::input_focus::{FocusedInput, InputFocus};
use bevy::picking::hover::Hovered;
use bevy::prelude::*;
use bevy::text::{EditableText, LineBreak, TextCursorStyle};
use bevy::ui::{BorderRadius, Pressed, px};
use bevy::ui_widgets::{Activate, Button as WidgetButton, SelectAllOnFocus, TextInput};
use sr2_protocol::{
    CameraMode, DEFAULT_ROOM_ID, DEFAULT_SIGNALING_URL, HudSnapshot, NetConnectionState,
    PlayerHudInfo, UiCommand, player_color_rgb,
};

/// Initial configuration for the unified `bevy_ui` HUD.
#[derive(Resource, Clone)]
pub struct HudUiConfig {
    pub initial_room_id: String,
    pub signaling_url: String,
    pub enabled: bool,
}

impl Default for HudUiConfig {
    fn default() -> Self {
        Self {
            initial_room_id: DEFAULT_ROOM_ID.to_string(),
            signaling_url: DEFAULT_SIGNALING_URL.to_string(),
            enabled: true,
        }
    }
}

/// Latest telemetry snapshot pushed by `sr2-client-bevy` for the HUD to display.
#[derive(Resource, Default)]
pub struct HudUiState {
    pub snapshot: HudSnapshot,
}

/// Queue of `UiCommand`s emitted by HUD buttons/inputs and consumed by `sr2-client-bevy`.
#[derive(Resource, Default)]
pub struct HudUiCommands {
    pub pending: Vec<UiCommand>,
}

/// Fine-grained input capture flags reported by the HUD to prevent gameplay input bleed-through.
#[derive(Resource, Default, Debug, Clone, Copy)]
pub struct HudInputCapture {
    /// True when the `Room ID` `TextInput` currently holds keyboard focus.
    pub keyboard_captured: bool,
    /// True when the mouse pointer is hovering over the HUD panel.
    pub pointer_captured: bool,
}

impl HudInputCapture {
    pub fn any(self) -> bool {
        self.keyboard_captured || self.pointer_captured
    }
}

/// Unified cross-platform `bevy_ui` + `bevy_ui_widgets` HUD plugin (Web, Linux, Android).
pub struct Sr2HudPlugin;

impl Plugin for Sr2HudPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<HudUiConfig>()
            .init_resource::<HudUiState>()
            .init_resource::<HudUiCommands>()
            .init_resource::<HudInputCapture>()
            .init_resource::<HudTextSubmitLatch>()
            .init_resource::<RenderedRosterCache>()
            .add_plugins(TabNavigationPlugin)
            .add_systems(Startup, setup_hud)
            .add_systems(
                Update,
                (
                    update_input_capture,
                    style_interactive_widgets,
                    sync_hud_text_and_roster,
                ),
            );
    }
}

#[derive(Resource, Default)]
struct HudTextSubmitLatch(bool);

#[derive(Component)]
struct HudPanelRoot;

#[derive(Component)]
struct RoomIdInputBox;

#[derive(Component)]
struct RoomIdInput;

#[derive(Component, Clone, Copy)]
enum HudActionButton {
    Join,
    Leave,
    ToggleCamera,
}

#[derive(Component)]
struct NetStatusBadgeText;

#[derive(Component)]
struct NetStatusBadgeNode;

#[derive(Component)]
struct CameraButtonText;

#[derive(Component)]
struct TelemetryText;

#[derive(Component)]
struct ErrorText;

#[derive(Component)]
struct PlayerRosterContainer;

#[derive(Resource, Default)]
struct RenderedRosterCache {
    last_players: Vec<PlayerHudInfo>,
}

const BG_PANEL: Color = Color::srgba(0.05, 0.08, 0.13, 0.88);
const BORDER_PANEL: Color = Color::srgba(0.35, 0.62, 0.96, 0.42);
const BG_INPUT: Color = Color::srgba(0.03, 0.05, 0.09, 0.95);
const BORDER_INPUT: Color = Color::srgba(0.35, 0.62, 0.96, 0.35);
const BORDER_INPUT_FOCUS: Color = Color::srgb(0.22, 0.74, 0.97);
const BG_BTN: Color = Color::srgba(0.16, 0.36, 0.66, 0.65);
const BG_BTN_HOVER: Color = Color::srgba(0.22, 0.48, 0.84, 0.82);
const BG_BTN_PRESSED: Color = Color::srgba(0.14, 0.32, 0.58, 0.95);
const BG_BTN_PRIMARY: Color = Color::srgba(0.12, 0.52, 0.76, 0.85);
const BG_BTN_PRIMARY_HOVER: Color = Color::srgba(0.18, 0.65, 0.92, 0.95);
const TEXT_PRIMARY: Color = Color::srgb(0.90, 0.94, 0.98);
const TEXT_ACCENT: Color = Color::srgb(0.49, 0.77, 0.98);
const TEXT_MUTED: Color = Color::srgb(0.58, 0.66, 0.75);
const TEXT_ERROR: Color = Color::srgb(1.0, 0.48, 0.45);

fn setup_hud(mut commands: Commands, config: Res<HudUiConfig>) {
    if !config.enabled {
        return;
    }

    let initial_room = if config.initial_room_id.trim().is_empty() {
        DEFAULT_ROOM_ID.to_string()
    } else {
        config.initial_room_id.trim().to_string()
    };

    commands
        .spawn((
            Node {
                position_type: PositionType::Absolute,
                top: px(14.0),
                left: px(14.0),
                width: px(328.0),
                padding: UiRect::all(px(12.0)),
                flex_direction: FlexDirection::Column,
                row_gap: px(8.0),
                border: UiRect::all(px(1.0)),
                border_radius: BorderRadius::all(px(8.0)),
                ..default()
            },
            BackgroundColor(BG_PANEL),
            BorderColor::all(BORDER_PANEL),
            Hovered::default(),
            HudPanelRoot,
        ))
        .with_children(|panel| {
            // Header row: title + network state badge
            panel
                .spawn(Node {
                    width: Val::Percent(100.0),
                    justify_content: JustifyContent::SpaceBetween,
                    align_items: AlignItems::Center,
                    column_gap: px(8.0),
                    ..default()
                })
                .with_children(|header| {
                    header.spawn((
                        Text::new("SR2 ARENA | P2P"),
                        TextFont::from_font_size(14.0),
                        TextColor(TEXT_ACCENT),
                    ));
                    header
                        .spawn((
                            Node {
                                padding: UiRect::axes(px(7.0), px(2.0)),
                                border: UiRect::all(px(1.0)),
                                border_radius: BorderRadius::all(px(999.0)),
                                ..default()
                            },
                            BackgroundColor(Color::srgba(0.22, 0.74, 0.97, 0.14)),
                            BorderColor::all(Color::srgba(0.49, 0.77, 0.98, 0.45)),
                            NetStatusBadgeNode,
                        ))
                        .with_children(|badge| {
                            badge.spawn((
                                Text::new("SOLO"),
                                TextFont::from_font_size(11.0),
                                TextColor(TEXT_ACCENT),
                                NetStatusBadgeText,
                            ));
                        });
                });

            // Room ID input row
            panel
                .spawn(Node {
                    width: Val::Percent(100.0),
                    align_items: AlignItems::Center,
                    column_gap: px(8.0),
                    ..default()
                })
                .with_children(|row| {
                    row.spawn((
                        Text::new("Room:"),
                        TextFont::from_font_size(12.0),
                        TextColor(TEXT_MUTED),
                    ));

                    row.spawn((
                        Node {
                            flex_grow: 1.0,
                            height: px(28.0),
                            padding: UiRect::axes(px(8.0), px(4.0)),
                            align_items: AlignItems::Center,
                            border: UiRect::all(px(1.0)),
                            border_radius: BorderRadius::all(px(5.0)),
                            overflow: Overflow::clip(),
                            ..default()
                        },
                        BackgroundColor(BG_INPUT),
                        BorderColor::all(BORDER_INPUT),
                        RoomIdInputBox,
                    ))
                    .with_children(|input_box| {
                        let mut editable = EditableText::new(&initial_room);
                        editable.max_characters = Some(32);
                        editable.cursor_width = 0.25;

                        input_box
                            .spawn((
                                Node {
                                    width: Val::Percent(100.0),
                                    ..default()
                                },
                                TextInput,
                                editable,
                                SelectAllOnFocus,
                                TabIndex(0),
                                TextFont::from_font_size(13.0),
                                TextColor(TEXT_PRIMARY),
                                TextLayout {
                                    linebreak: LineBreak::NoWrap,
                                    ..default()
                                },
                                TextCursorStyle {
                                    color: Color::srgb(0.22, 0.74, 0.97),
                                    selection_color: Color::srgba(0.22, 0.74, 0.97, 0.35),
                                    unfocused_selection_color: Color::NONE,
                                    ..default()
                                },
                                RoomIdInput,
                            ))
                            .observe(on_room_input_enter);
                    });
                });

            // Action buttons row: Join, Leave/Solo, Camera mode toggle
            panel
                .spawn(Node {
                    width: Val::Percent(100.0),
                    column_gap: px(6.0),
                    ..default()
                })
                .with_children(|row| {
                    spawn_action_button(row, "Join", HudActionButton::Join, true);
                    spawn_action_button(row, "Solo", HudActionButton::Leave, false);
                    spawn_camera_button(row);
                });

            // Error / connection note line (collapsed when empty)
            panel.spawn((
                Text::new(""),
                TextFont::from_font_size(11.0),
                TextColor(TEXT_ERROR),
                Node {
                    display: Display::None,
                    ..default()
                },
                ErrorText,
            ));

            // Compact telemetry block
            panel.spawn((
                Text::new("FPS: -- | Tick: 0 (15 Hz) | Peers: 0"),
                TextFont::from_font_size(11.5),
                TextColor(TEXT_PRIMARY),
                TelemetryText,
            ));

            // Players header
            panel.spawn((
                Text::new("Players:"),
                TextFont::from_font_size(11.0),
                TextColor(TEXT_MUTED),
            ));

            // Dynamic player roster list
            panel.spawn((
                Node {
                    width: Val::Percent(100.0),
                    flex_direction: FlexDirection::Column,
                    row_gap: px(4.0),
                    padding: UiRect::all(px(6.0)),
                    border: UiRect::all(px(1.0)),
                    border_radius: BorderRadius::all(px(5.0)),
                    ..default()
                },
                BackgroundColor(Color::srgba(0.03, 0.05, 0.09, 0.70)),
                BorderColor::all(Color::srgba(0.35, 0.62, 0.96, 0.20)),
                PlayerRosterContainer,
            ));

            // Controls hint (Classic SR2 default profile)
            panel.spawn((
                Text::new(
                    "RTS: WASD/Arr pan | Wheel tilt | Ctrl+Whl zoom | Home/End/[ ] rot | \\ reset\nLMB sel | M+LMB / RMB move | Space/Enter: Pilot | Pilot Whl: zoom->1st | V: 3rd/1st",
                ),
                TextFont::from_font_size(10.0),
                TextColor(TEXT_MUTED),
            ));
        });
}

fn spawn_action_button(
    parent: &mut ChildSpawnerCommands,
    label: &str,
    action: HudActionButton,
    primary: bool,
) {
    let bg = if primary { BG_BTN_PRIMARY } else { BG_BTN };
    parent
        .spawn((
            Node {
                height: px(27.0),
                padding: UiRect::axes(px(10.0), px(4.0)),
                justify_content: JustifyContent::Center,
                align_items: AlignItems::Center,
                border: UiRect::all(px(1.0)),
                border_radius: BorderRadius::all(px(5.0)),
                ..default()
            },
            BackgroundColor(bg),
            BorderColor::all(BORDER_PANEL),
            WidgetButton,
            Hovered::default(),
            action,
        ))
        .observe(on_action_button_activated)
        .with_children(|btn| {
            btn.spawn((
                Text::new(label),
                TextFont::from_font_size(12.0),
                TextColor(TEXT_PRIMARY),
            ));
        });
}

fn spawn_camera_button(parent: &mut ChildSpawnerCommands) {
    parent
        .spawn((
            Node {
                flex_grow: 1.0,
                height: px(27.0),
                padding: UiRect::axes(px(8.0), px(4.0)),
                justify_content: JustifyContent::Center,
                align_items: AlignItems::Center,
                border: UiRect::all(px(1.0)),
                border_radius: BorderRadius::all(px(5.0)),
                ..default()
            },
            BackgroundColor(BG_BTN),
            BorderColor::all(BORDER_PANEL),
            WidgetButton,
            Hovered::default(),
            HudActionButton::ToggleCamera,
        ))
        .observe(on_action_button_activated)
        .with_children(|btn| {
            btn.spawn((
                Text::new("Cam: RTS"),
                TextFont::from_font_size(12.0),
                TextColor(TEXT_PRIMARY),
                CameraButtonText,
            ));
        });
}

fn on_room_input_enter(
    mut event: On<FocusedInput<KeyboardInput>>,
    config: Res<HudUiConfig>,
    room_query: Query<&EditableText, With<RoomIdInput>>,
    mut commands_queue: ResMut<HudUiCommands>,
    mut input_focus: ResMut<InputFocus>,
    mut submit_latch: ResMut<HudTextSubmitLatch>,
) {
    if !event.input.state.is_pressed() {
        return;
    }
    if matches!(event.input.logical_key, Key::Enter) {
        event.propagate(false);
        let room_id = room_query
            .single()
            .map(|e| e.value().to_string())
            .unwrap_or_else(|_| DEFAULT_ROOM_ID.to_string());
        commands_queue.pending.push(UiCommand::JoinRoom {
            room_id,
            signaling_url: config.signaling_url.clone(),
        });
        submit_latch.0 = true;
        input_focus.clear();
    }
}

fn on_action_button_activated(
    trigger: On<Activate>,
    actions: Query<&HudActionButton>,
    room_query: Query<&EditableText, With<RoomIdInput>>,
    config: Res<HudUiConfig>,
    mut commands_queue: ResMut<HudUiCommands>,
    mut input_focus: ResMut<InputFocus>,
) {
    let Ok(action) = actions.get(trigger.entity) else {
        return;
    };

    match action {
        HudActionButton::Join => {
            let room_id = room_query
                .single()
                .map(|e| e.value().to_string())
                .unwrap_or_else(|_| DEFAULT_ROOM_ID.to_string());
            commands_queue.pending.push(UiCommand::JoinRoom {
                room_id,
                signaling_url: config.signaling_url.clone(),
            });
            input_focus.clear();
        }
        HudActionButton::Leave => {
            commands_queue.pending.push(UiCommand::LeaveRoom);
            input_focus.clear();
        }
        HudActionButton::ToggleCamera => {
            commands_queue.pending.push(UiCommand::ToggleCameraMode);
            input_focus.clear();
        }
    }
}

fn update_input_capture(
    input_focus: Res<InputFocus>,
    room_input: Query<Entity, With<RoomIdInput>>,
    panel_hover: Query<&Hovered, With<HudPanelRoot>>,
    button_hovers: Query<&Hovered, With<HudActionButton>>,
    mut submit_latch: ResMut<HudTextSubmitLatch>,
    mut capture: ResMut<HudInputCapture>,
) {
    let text_focused = room_input
        .single()
        .ok()
        .is_some_and(|ent| input_focus.get() == Some(ent));
    let consumed_enter_this_frame = std::mem::take(&mut submit_latch.0);

    let panel_hovered = panel_hover.single().is_ok_and(|h| h.get());
    let any_btn_hovered = button_hovers.iter().any(|h| h.get());

    capture.keyboard_captured = text_focused || consumed_enter_this_frame;
    capture.pointer_captured = panel_hovered || any_btn_hovered || text_focused;
}

fn style_interactive_widgets(
    capture: Res<HudInputCapture>,
    mut input_box_q: Query<&mut BorderColor, With<RoomIdInputBox>>,
    mut buttons_q: Query<(&HudActionButton, &Hovered, Has<Pressed>, &mut BackgroundColor)>,
) {
    if let Ok(mut border) = input_box_q.single_mut() {
        *border = if capture.keyboard_captured {
            BorderColor::all(BORDER_INPUT_FOCUS)
        } else {
            BorderColor::all(BORDER_INPUT)
        };
    }

    for (action, hovered, pressed, mut bg) in &mut buttons_q {
        let primary = matches!(action, HudActionButton::Join);
        *bg = BackgroundColor(match (primary, pressed, hovered.get()) {
            (_, true, _) => BG_BTN_PRESSED,
            (true, false, true) => BG_BTN_PRIMARY_HOVER,
            (true, false, false) => BG_BTN_PRIMARY,
            (false, false, true) => BG_BTN_HOVER,
            (false, false, false) => BG_BTN,
        });
    }
}

fn sync_hud_text_and_roster(
    mut commands: Commands,
    hud_state: Res<HudUiState>,
    mut roster_cache: ResMut<RenderedRosterCache>,
    mut badge_text_q: Query<&mut Text, With<NetStatusBadgeText>>,
    mut badge_node_q: Query<(&mut BackgroundColor, &mut BorderColor), With<NetStatusBadgeNode>>,
    mut cam_btn_text_q: Query<&mut Text, (With<CameraButtonText>, Without<NetStatusBadgeText>)>,
    mut telemetry_q: Query<
        &mut Text,
        (
            With<TelemetryText>,
            Without<NetStatusBadgeText>,
            Without<CameraButtonText>,
        ),
    >,
    mut error_q: Query<
        (&mut Text, &mut Node),
        (
            With<ErrorText>,
            Without<NetStatusBadgeText>,
            Without<CameraButtonText>,
            Without<TelemetryText>,
        ),
    >,
    roster_container_q: Query<Entity, With<PlayerRosterContainer>>,
    children_q: Query<&Children>,
) {
    let snap = &hud_state.snapshot;

    if let Ok(mut badge_text) = badge_text_q.single_mut() {
        badge_text.0 = snap.net_state.label().to_string();
    }
    if let Ok((mut bg, mut border)) = badge_node_q.single_mut() {
        let (fill, stroke) = match snap.net_state {
            NetConnectionState::Solo => (
                Color::srgba(0.22, 0.74, 0.97, 0.14),
                Color::srgba(0.49, 0.77, 0.98, 0.45),
            ),
            NetConnectionState::Connecting => (
                Color::srgba(0.96, 0.74, 0.18, 0.18),
                Color::srgba(0.96, 0.74, 0.18, 0.65),
            ),
            NetConnectionState::Connected => (
                Color::srgba(0.16, 0.84, 0.48, 0.18),
                Color::srgba(0.22, 0.88, 0.54, 0.65),
            ),
            NetConnectionState::Error => (
                Color::srgba(0.95, 0.28, 0.28, 0.20),
                Color::srgba(0.98, 0.40, 0.40, 0.70),
            ),
        };
        *bg = BackgroundColor(fill);
        *border = BorderColor::all(stroke);
    }

    if let Ok(mut cam_text) = cam_btn_text_q.single_mut() {
        cam_text.0 = match snap.camera_mode {
            CameraMode::Strategic => "Cam: RTS".to_string(),
            CameraMode::ThirdPerson => "Cam: 3rd".to_string(),
            CameraMode::FirstPerson => "Cam: 1st".to_string(),
        };
    }

    if let Ok(mut telemetry) = telemetry_q.single_mut() {
        let hash_short = if snap.state_hash.len() >= 10 {
            &snap.state_hash[..10]
        } else {
            "--"
        };
        let sync_tag = match snap.net_provider {
            sr2_protocol::NetProvider::Reference => snap.sync_status.label(),
            sr2_protocol::NetProvider::Lightyear => "local",
        };
        let conf_str = snap
            .confirmed_tick
            .map_or_else(|| "--".to_string(), |c| c.to_string());
        let mode_line = match snap.net_provider {
            sr2_protocol::NetProvider::Lightyear => format!(
                "{}/{} {}Hz d{} W{} H{}",
                snap.net_provider.label(),
                snap.net_sync_mode.label(),
                snap.tick_rate_hz,
                snap.input_delay_ticks,
                snap.prediction_window_ticks,
                snap.history_window_ticks,
            ),
            sr2_protocol::NetProvider::Reference => format!(
                "{}/{} ({}Hz)",
                snap.net_provider.label(),
                snap.net_sync_mode.label(),
                snap.tick_rate_hz,
            ),
        };
        telemetry.0 = format!(
            "{mode_line}\nFPS: {:.0} | Frame: {} | Peers: {}\nEpoch: {} | Calc: {} | Conf: {}\nHash {} [{}]\nRollbacks: {} | Orders: {}",
            snap.fps,
            snap.frame_count,
            snap.peer_count,
            snap.session_epoch,
            snap.calculated_tick,
            conf_str,
            hash_short,
            sync_tag,
            snap.rollback_count,
            snap.orders_applied_count,
        );
    }

    if let Ok((mut err_text, mut err_node)) = error_q.single_mut() {
        if let Some(err) = &snap.net_error {
            err_text.0 = format!("Error: {err}");
            err_node.display = Display::Flex;
        } else if snap.signaling_status == sr2_protocol::SignalingStatus::Lost {
            err_text.0 = "Signaling lost (active P2P continues; new joins unavailable)".to_string();
            err_node.display = Display::Flex;
        } else {
            err_text.0.clear();
            err_node.display = Display::None;
        }
    }

    if roster_cache.last_players != snap.players
        && let Ok(container) = roster_container_q.single()
    {
        roster_cache.last_players = snap.players.clone();
        if let Ok(children) = children_q.get(container) {
            for child in children.iter() {
                commands.entity(child).despawn();
            }
        }

        commands.entity(container).with_children(|list| {
            if snap.players.is_empty() {
                list.spawn((
                    Text::new("(no cubes spawned)"),
                    TextFont::from_font_size(11.0),
                    TextColor(TEXT_MUTED),
                ));
                return;
            }

            for player in &snap.players {
                let rgb = player_color_rgb(player.color_index);
                let swatch = Color::srgb(rgb[0], rgb[1], rgb[2]);
                let short_id = format!("{:04X}", (player.id & 0xFFFF) as u16);
                let mut label = format!("Robot #{short_id}");
                if player.is_local {
                    label.push_str(" (YOU)");
                }
                if player.is_host {
                    label.push_str(" [HOST]");
                }

                list.spawn(Node {
                    width: Val::Percent(100.0),
                    align_items: AlignItems::Center,
                    column_gap: px(7.0),
                    ..default()
                })
                .with_children(|row| {
                    row.spawn((
                        Node {
                            width: px(11.0),
                            height: px(11.0),
                            border_radius: BorderRadius::all(px(3.0)),
                            ..default()
                        },
                        BackgroundColor(swatch),
                    ));
                    row.spawn((
                        Text::new(label),
                        TextFont::from_font_size(11.5),
                        TextColor(if player.is_local {
                            TEXT_PRIMARY
                        } else {
                            TEXT_MUTED
                        }),
                    ));
                });
            }
        });
    }
}
