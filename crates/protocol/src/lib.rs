use serde::{Deserialize, Serialize};

pub mod input;
pub mod session;

pub use input::{
    MAX_ORDERS_PER_TICK, MAX_TICK_INPUT_BYTES, MAX_UNITS_PER_ORDER, OneShotOrderKind, TickInput,
    TickInputError, TickInputOverflowStats, TickInputSlot, TickOrder, UnitId,
};

/// Unique deterministic identifier for a player in a room.
pub type PlayerId = u64;

/// Default local Matchbox signaling WebSocket URL.
pub const DEFAULT_SIGNALING_URL: &str = "ws://127.0.0.1:3536";
/// Default room ID pre-filled in the HUD.
pub const DEFAULT_ROOM_ID: &str = "arena-1";
/// KP-5 approved Lightyear Rollback client simulation tick rate (Hz).
pub const LIGHTYEAR_DEFAULT_TICK_RATE_HZ: u32 = 30;
/// KP-5 approved Lightyear Rollback client input delay (ticks).
pub const LIGHTYEAR_DEFAULT_INPUT_DELAY_TICKS: u16 = 1;
/// KP-5 approved Lightyear Rollback client prediction window (ticks).
pub const LIGHTYEAR_DEFAULT_PREDICTION_WINDOW_TICKS: u16 = 8;
/// KP-5 approved Lightyear Rollback client state/input history window (ticks).
pub const LIGHTYEAR_DEFAULT_HISTORY_WINDOW_TICKS: u16 = 32;

/// Networking backend provider selected explicitly for the game arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetProvider {
    /// Phase 1 / 1.5 reference State Sync (`ArenaNetSession` + `ArenaSim`).
    #[default]
    Reference,
    /// Phase 1.6 deterministic Lightyear + Avian 3D P2P session (`LightyearAvianSession`).
    Lightyear,
}

impl NetProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reference => "reference",
            Self::Lightyear => "lightyear",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Reference => "Reference",
            Self::Lightyear => "Lightyear",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "reference" | "ref" => Ok(Self::Reference),
            "lightyear" | "ly" => Ok(Self::Lightyear),
            other => Err(format!(
                "unknown network provider '{other}' (expected 'reference' or 'lightyear')"
            )),
        }
    }
}

/// Serializable networking synchronization mode for client configuration and HUD telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetSyncMode {
    #[default]
    StateSync,
    Lockstep,
    Rollback,
}

impl NetSyncMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StateSync => "state-sync",
            Self::Lockstep => "lockstep",
            Self::Rollback => "rollback",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::StateSync => "StateSync",
            Self::Lockstep => "Lockstep",
            Self::Rollback => "Rollback",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "state-sync" | "state_sync" | "statesync" => Ok(Self::StateSync),
            "lockstep" => Ok(Self::Lockstep),
            "rollback" => Ok(Self::Rollback),
            other => Err(format!(
                "unknown sync mode '{other}' (expected 'state-sync', 'lockstep', or 'rollback')"
            )),
        }
    }
}

impl From<NetSyncMode> for session::SyncMode {
    fn from(value: NetSyncMode) -> Self {
        match value {
            NetSyncMode::StateSync => Self::StateSync,
            NetSyncMode::Lockstep => Self::Lockstep,
            NetSyncMode::Rollback => Self::Rollback,
        }
    }
}

impl From<session::SyncMode> for NetSyncMode {
    fn from(value: session::SyncMode) -> Self {
        match value {
            session::SyncMode::StateSync => Self::StateSync,
            session::SyncMode::Lockstep => Self::Lockstep,
            session::SyncMode::Rollback => Self::Rollback,
        }
    }
}

/// Distinct RGB colors assigned to player cubes (cycles cleanly if > 8 players connect).
pub const PLAYER_COLOR_PALETTE: [[f32; 3]; 8] = [
    [0.18, 0.78, 0.96], // 0: Cyan
    [0.98, 0.45, 0.18], // 1: Orange
    [0.25, 0.88, 0.45], // 2: Emerald
    [0.95, 0.28, 0.56], // 3: Magenta
    [0.96, 0.82, 0.20], // 4: Amber
    [0.64, 0.44, 0.98], // 5: Violet
    [0.95, 0.30, 0.28], // 6: Crimson
    [0.45, 0.92, 0.86], // 7: Mint
];

/// Returns an RGB color `[r, g, b]` in `0.0..=1.0` for any `color_index`.
pub fn player_color_rgb(color_index: u8) -> [f32; 3] {
    PLAYER_COLOR_PALETTE[(color_index as usize) % PLAYER_COLOR_PALETTE.len()]
}

/// Deterministic FNV-1a 64-bit hash used to derive stable `room_seed` and `PlayerId` across targets.
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut hash = OFFSET_BASIS;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// Requested graphics backend for the Bevy renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RenderBackend {
    #[default]
    Auto,
    Vulkan,
    Gl,
}

impl RenderBackend {
    pub fn short_label(self) -> &'static str {
        match self {
            Self::Auto => "AUTO",
            Self::Vulkan => "VK",
            Self::Gl => "GL",
        }
    }
}

/// Active 3D scene mode inside `sr2-client-bevy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppSceneMode {
    /// Phase 1: Walking Cube P2P Arena (default).
    #[default]
    Arena,
    /// Phase 0.2/0.3: 300 falling cubes benchmark.
    BenchCubes,
}

/// Local camera viewpoint mode in the Walking Cube arena (never transmitted over network).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CameraMode {
    /// Top-down RTS strategic camera with pan, orbit, tilt & zoom.
    #[default]
    Strategic,
    /// Third-person chase camera behind the piloted local cube.
    ThirdPerson,
    /// First-person camera mounted at the local player cube's eye point.
    FirstPerson,
}

impl CameraMode {
    pub fn toggled(self) -> Self {
        match self {
            Self::Strategic => Self::ThirdPerson,
            Self::ThirdPerson | Self::FirstPerson => Self::Strategic,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Strategic => "RTS (Strategic)",
            Self::ThirdPerson => "Third-Person",
            Self::FirstPerson => "First-Person",
        }
    }
}

/// Connection lifecycle for the WebRTC P2P room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetConnectionState {
    #[default]
    Solo,
    Connecting,
    Connected,
    Error,
}

impl NetConnectionState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Solo => "SOLO",
            Self::Connecting => "CONNECTING",
            Self::Connected => "P2P ONLINE",
            Self::Error => "NET ERROR",
        }
    }
}

/// Connection lifecycle of the auxiliary signaling WebSocket, tracked independently from
/// established WebRTC DataChannels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalingStatus {
    /// Offline / Solo mode (no signaling connection active).
    #[default]
    Offline,
    /// Attempting to connect to the signaling server.
    Connecting,
    /// Signaling WebSocket is open and new peers can join the room.
    Connected,
    /// Signaling WebSocket disconnected; established WebRTC DataChannels keep running,
    /// while new peer joins are temporarily unavailable.
    Lost,
}

impl SignalingStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Offline => "OFFLINE",
            Self::Connecting => "CONNECTING",
            Self::Connected => "CONNECTED",
            Self::Lost => "SIGNALING LOST",
        }
    }
}

/// Explicit state-hash synchronization status (Phase 1.5 Task 1.5.5).
///
/// Never reports `Synced` without an actual matched canonical hash comparison in the current epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncStatus {
    /// No valid state-hash comparison has occurred yet in this session/epoch (also used for host role).
    #[default]
    Unknown,
    /// Latest valid host check matched the locally saved canonical hash for that tick.
    Synced,
    /// Latest valid host check disagreed with the locally saved canonical hash for that tick.
    Diverged,
    /// Previously checked or recovering, but no fresh valid check arrived within the staleness window.
    Stale,
    /// Waiting for the first valid check after joining, applying `RoomStateSync`, or host migration.
    Recovering,
}

impl SyncStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "UNKNOWN",
            Self::Synced => "SYNCED",
            Self::Diverged => "DIVERGED",
            Self::Stale => "STALE",
            Self::Recovering => "RECOVERING",
        }
    }
}

/// Detailed built-in state-hash diagnostic counters for a peer session.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SyncDiagnostics {
    pub status: SyncStatus,
    pub epoch: u64,
    pub is_host: bool,
    pub last_checked_tick: Option<u64>,
    pub last_match_tick: Option<u64>,
    pub ticks_since_last_check: Option<u64>,
    pub history_depth: usize,
    pub pending_checks: usize,
    pub checks_sent: u64,
    pub checks_received: u64,
    pub checks_matched: u64,
    pub checks_equal: u64,
    pub checks_mismatched: u64,
    pub checks_duplicated: u64,
    pub checks_expired: u64,
    pub checks_ignored_wrong_host: u64,
    pub checks_ignored_stale_epoch: u64,
}

/// Maximum absolute quantized value for [`MoveInput::aim_yaw_q`] (`-32767..=32767` maps to `(-PI, PI]`).
pub const AIM_YAW_QUANT_MAX: i16 = 32_767;

/// Quantizes a horizontal aim yaw angle in radians into a deterministic signed 16-bit integer.
///
/// Maps `(-PI, PI]` onto `-32767..=32767` (~0.0055° resolution) and collapses `-PI` to `+PI`
/// (`+32767`) so equivalent angles produce identical wire payloads across platforms.
pub fn quantize_aim_yaw(mut rad: f32) -> i16 {
    if !rad.is_finite() {
        return 0;
    }
    let pi = core::f32::consts::PI;
    let tau = core::f32::consts::TAU;
    while rad > pi {
        rad -= tau;
    }
    while rad <= -pi {
        rad += tau;
    }
    let scaled = (rad / pi) * f32::from(AIM_YAW_QUANT_MAX);
    let rounded = if scaled >= 0.0 {
        (scaled + 0.5) as i32
    } else {
        (scaled - 0.5) as i32
    };
    let clamped = rounded.clamp(-i32::from(AIM_YAW_QUANT_MAX), i32::from(AIM_YAW_QUANT_MAX));
    if clamped == -i32::from(AIM_YAW_QUANT_MAX) {
        AIM_YAW_QUANT_MAX
    } else {
        clamped as i16
    }
}

/// Dequantizes a wire [`MoveInput::aim_yaw_q`] value back into radians in `(-PI, PI]`.
pub fn dequantize_aim_yaw(q: i16) -> f32 {
    let clamped = q.clamp(-AIM_YAW_QUANT_MAX, AIM_YAW_QUANT_MAX);
    let normalized = if clamped == -AIM_YAW_QUANT_MAX {
        AIM_YAW_QUANT_MAX
    } else {
        clamped
    };
    let rad = (f32::from(normalized) / f32::from(AIM_YAW_QUANT_MAX)) * core::f32::consts::PI;
    if rad == 0.0 { 0.0 } else { rad }
}

/// Deterministic discrete player movement & aiming input for a single simulation tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MoveInput {
    /// Forward/backward throttle axis (`-1`, `0`, `+1`).
    pub forward: i8,
    /// Left/right axis (`-1`, `0`, `+1`); used only for legacy/harness `world_relative` commands.
    pub strafe: i8,
    /// Yaw steering axis (`-1` right / `+1` left, or `0`). Sign is preserved in reverse.
    pub turn: i8,
    /// If `true` (legacy/harness mode), `forward`/`strafe` are world XZ axes.
    /// If `false` (Pilot chassis mode), `forward` is throttle along chassis and `turn` steers yaw (no strafe).
    #[serde(default)]
    pub world_relative: bool,
    /// Optional quantized horizontal body/upper-hull aim target yaw (`(-PI, PI]` via [`quantize_aim_yaw`]).
    /// Changing aim alone never cancels an active RTS `MoveTo` order.
    #[serde(default)]
    pub aim_yaw_q: Option<i16>,
}

impl MoveInput {
    pub fn clamped(self) -> Self {
        let aim_yaw_q = self.aim_yaw_q.map(|q| {
            let c = q.clamp(-AIM_YAW_QUANT_MAX, AIM_YAW_QUANT_MAX);
            if c == -AIM_YAW_QUANT_MAX {
                AIM_YAW_QUANT_MAX
            } else {
                c
            }
        });
        Self {
            forward: self.forward.clamp(-1, 1),
            strafe: self.strafe.clamp(-1, 1),
            turn: self.turn.clamp(-1, 1),
            world_relative: self.world_relative,
            aim_yaw_q,
        }
    }

    /// Returns `true` when all manual drive/steering axes are neutral (ignoring horizontal aim target).
    pub fn is_zero(self) -> bool {
        self.forward == 0 && self.strafe == 0 && self.turn == 0
    }

    /// Returns `true` when manual chassis drive or steering is active (cancels RTS `MoveTo`).
    /// In Pilot mode (`world_relative == false`) strafe is ignored; horizontal aiming alone never cancels `MoveTo`.
    pub fn has_manual_drive(self) -> bool {
        if self.world_relative {
            self.forward != 0 || self.strafe != 0 || self.turn != 0
        } else {
            self.forward != 0 || self.turn != 0
        }
    }
}

/// Serializable state of a single player cube inside `ArenaSim`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlayerCubeState {
    pub id: PlayerId,
    pub color_index: u8,
    pub position: [f32; 3],
    pub velocity: [f32; 3],
    pub yaw: f32,
    pub input: MoveInput,
    /// Optional RTS click-to-move destination `[x, z]` (Task 1.4).
    #[serde(default)]
    pub move_target: Option<[f32; 2]>,
}

/// Complete deterministic snapshot of the Walking Cube arena (used for join-in-progress sync).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArenaSnapshot {
    pub tick: u64,
    pub tick_rate_hz: u32,
    pub room_seed: u64,
    pub arena_half_extent: f32,
    pub players: Vec<PlayerCubeState>,
}

/// Compact player summary displayed in the HUD roster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerHudInfo {
    pub id: PlayerId,
    pub color_index: u8,
    pub is_local: bool,
    pub is_host: bool,
}

/// Messages exchanged over Matchbox WebRTC DataChannels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NetMessage {
    /// Sent immediately upon peer connection to exchange deterministic `PlayerId` and room age.
    Hello {
        player_id: PlayerId,
        tick: u64,
        has_active_room: bool,
    },
    /// Full authoritative room state sent to late joiners (join-in-progress).
    RoomStateSync { snapshot: ArenaSnapshot },
    /// Live player movement input + latest deterministic pose hint for drift-free P2P sync.
    PlayerInput {
        player_id: PlayerId,
        tick: u64,
        input: MoveInput,
        position: [f32; 3],
        velocity: [f32; 3],
        yaw: f32,
    },
    /// RTS click-to-move order (Task 1.4).
    MoveOrder {
        player_id: PlayerId,
        target: [f32; 2],
    },
    /// Explicit notice when a player disconnects cleanly.
    PlayerLeft { player_id: PlayerId },
    /// Periodic SHA-256 state hash comparison.
    StateHashCheck { tick: u64, state_hash: String },
}

/// Platform-agnostic configuration passed into `sr2_client_bevy::build_app`.
#[derive(Debug, Clone)]
pub struct PlatformConfig {
    pub title: String,
    /// Optional HTML canvas selector (used on Web WASM, `None` on Desktop/Android).
    pub canvas_selector: Option<String>,
    /// Graphics backend preference (Vulkan / OpenGL-GLES / Auto).
    pub render_backend: RenderBackend,
    /// Active scene mode (`Arena` by default, `BenchCubes` for Phase 0.3 benchmarks).
    pub scene_mode: AppSceneMode,
    /// Optional room ID to auto-join on startup (`--room <id>` or `?room=<id>`).
    pub initial_room_id: Option<String>,
    /// Matchbox WebRTC signaling server WebSocket URL.
    pub signaling_url: String,
    /// Networking provider for the Arena scene (`Reference` by default until Task 1.6.7 acceptance).
    pub net_provider: NetProvider,
    /// Synchronization mode for the Arena scene (`StateSync` for Reference, `Rollback`/`Lockstep` for Lightyear).
    pub net_sync_mode: NetSyncMode,
    /// Local input delay in simulation ticks (Lightyear only; 0 for Reference).
    pub input_delay_ticks: u16,
    /// Maximum prediction window in ticks (Lightyear Rollback >= 1; Lockstep/Reference == 0).
    pub prediction_window_ticks: u16,
    /// Rollback/ledger state history horizon in ticks (Lightyear default 32).
    pub history_window_ticks: u16,
    /// Optional explicit room seed override (defaults to room-derived `fnv1a_64`).
    pub room_seed_override: Option<u64>,
    /// Opt-in telemetry capture flag for diagnostic / verification runs (no test-hooks needed).
    pub enable_telemetry_capture: bool,
    /// Optional native output path for opt-in client JSONL telemetry (`--telemetry-jsonl`).
    pub telemetry_jsonl_path: Option<String>,
    /// Optional native input path for opt-in JSONL `UiCommand` control stream (`--control-jsonl`).
    pub control_jsonl_path: Option<String>,
    /// Number of dynamic cubes spawned in the Phase 0 benchmark scene.
    pub cube_count: u32,
    /// Fixed simulation tick rate (Hz), e.g. 15, 30, or 60.
    pub tick_rate_hz: u32,
    /// Whether Rapier3D physics stepping is active (disable with `--no-physics` to isolate render).
    pub enable_physics: bool,
    /// Whether directional light shadow maps are enabled.
    pub enable_shadows: bool,
    /// Whether 4x MSAA is enabled on the 3D camera.
    pub enable_msaa: bool,
    /// Whether VSync (`AutoVsync`) is enabled (`false` requests `AutoNoVsync`).
    pub enable_vsync: bool,
    /// When `Some(n)`, run for `bench_warmup_frames + n` frames, emit a JSON `BenchReport`, and exit.
    pub bench_frames: Option<u32>,
    /// Number of initial warmup frames discarded before recording benchmark metrics.
    pub bench_warmup_frames: u32,
}

impl Default for PlatformConfig {
    fn default() -> Self {
        Self {
            title: "SR2 Clone".to_string(),
            canvas_selector: None,
            render_backend: RenderBackend::Auto,
            scene_mode: AppSceneMode::Arena,
            initial_room_id: None,
            signaling_url: DEFAULT_SIGNALING_URL.to_string(),
            net_provider: NetProvider::Reference,
            net_sync_mode: NetSyncMode::StateSync,
            input_delay_ticks: 0,
            prediction_window_ticks: 0,
            history_window_ticks: LIGHTYEAR_DEFAULT_HISTORY_WINDOW_TICKS,
            room_seed_override: None,
            enable_telemetry_capture: false,
            telemetry_jsonl_path: None,
            control_jsonl_path: None,
            cube_count: 300,
            tick_rate_hz: 15,
            enable_physics: true,
            enable_shadows: true,
            enable_msaa: true,
            enable_vsync: true,
            bench_frames: None,
            bench_warmup_frames: 30,
        }
    }
}

impl PlatformConfig {
    /// Applies KP-5 approved defaults when selecting the Lightyear Rollback provider explicitly.
    pub fn apply_lightyear_rollback_defaults(&mut self) {
        self.net_provider = NetProvider::Lightyear;
        self.net_sync_mode = NetSyncMode::Rollback;
        self.tick_rate_hz = LIGHTYEAR_DEFAULT_TICK_RATE_HZ;
        self.input_delay_ticks = LIGHTYEAR_DEFAULT_INPUT_DELAY_TICKS;
        self.prediction_window_ticks = LIGHTYEAR_DEFAULT_PREDICTION_WINDOW_TICKS;
        self.history_window_ticks = LIGHTYEAR_DEFAULT_HISTORY_WINDOW_TICKS;
    }

    /// Strictly validates provider / sync mode / tick / window compatibility before startup.
    /// Never silently substitutes a fallback provider or incompatible parameter.
    pub fn validate_network_config(&self) -> Result<(), String> {
        if self.tick_rate_hz == 0 || self.tick_rate_hz > 240 {
            return Err(format!(
                "invalid tick_rate_hz={} (expected 1..=240)",
                self.tick_rate_hz
            ));
        }
        match self.net_provider {
            NetProvider::Reference => {
                if self.net_sync_mode != NetSyncMode::StateSync {
                    return Err(format!(
                        "provider 'reference' supports only sync mode 'state-sync', got '{}'",
                        self.net_sync_mode.as_str()
                    ));
                }
                if self.input_delay_ticks != 0 {
                    return Err(format!(
                        "provider 'reference' does not support input_delay_ticks={} (must be 0)",
                        self.input_delay_ticks
                    ));
                }
                if self.prediction_window_ticks != 0 {
                    return Err(format!(
                        "provider 'reference' does not support prediction_window_ticks={} (must be 0)",
                        self.prediction_window_ticks
                    ));
                }
            }
            NetProvider::Lightyear => match self.net_sync_mode {
                NetSyncMode::StateSync => {
                    return Err(
                        "provider 'lightyear' does not support sync mode 'state-sync' (use 'rollback' or 'lockstep')"
                            .to_string(),
                    );
                }
                NetSyncMode::Lockstep => {
                    if self.prediction_window_ticks != 0 {
                        return Err(format!(
                            "lightyear 'lockstep' requires prediction_window_ticks == 0, got {}",
                            self.prediction_window_ticks
                        ));
                    }
                }
                NetSyncMode::Rollback => {
                    if self.prediction_window_ticks == 0 {
                        return Err(
                            "lightyear 'rollback' requires prediction_window_ticks >= 1, got 0"
                                .to_string(),
                        );
                    }
                }
            },
        }
        if self.net_provider == NetProvider::Lightyear {
            if self.history_window_ticks < 16 {
                return Err(format!(
                    "lightyear history_window_ticks must be >= 16, got {}",
                    self.history_window_ticks
                ));
            }
            if self.history_window_ticks < self.prediction_window_ticks {
                return Err(format!(
                    "lightyear history_window_ticks ({}) must be >= prediction_window_ticks ({})",
                    self.history_window_ticks, self.prediction_window_ticks
                ));
            }
        }
        Ok(())
    }
}

/// Commands sent from any UI layer (`bevy_ui` or thin Web bridge) into the game.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiCommand {
    SetPaused { paused: bool },
    RespawnCubes { seed: u64, count: u32 },
    SetUiCapturesInput { captured: bool },
    SetTickRate { tick_rate_hz: u32 },
    JoinRoom {
        room_id: String,
        signaling_url: String,
    },
    LeaveRoom,
    ToggleCameraMode,
    SetCameraMode { mode: CameraMode },
    /// Issues a one-shot RTS MoveTo order for the local cube to world XZ coordinates.
    IssueMoveOrder { target: [f32; 2] },
    /// Overrides held manual movement input (cleared when `input` is `None`, returning control to keyboard).
    SetInputOverride { input: Option<MoveInput> },
}

/// Compact HUD telemetry snapshot emitted from the game at 5-10 Hz.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HudSnapshot {
    pub tick: u64,
    pub tick_rate_hz: u32,
    pub fps: f32,
    pub sim_tick_ms: f32,
    pub body_count: usize,
    pub paused: bool,
    pub ui_captures_input: bool,
    pub camera_distance: f32,
    pub camera_yaw_deg: f32,
    pub seed: u64,
    pub state_hash: String,
    #[serde(default)]
    pub scene_mode: AppSceneMode,
    #[serde(default)]
    pub camera_mode: CameraMode,
    #[serde(default)]
    pub room_id: String,
    #[serde(default)]
    pub signaling_url: String,
    #[serde(default)]
    pub net_state: NetConnectionState,
    #[serde(default)]
    pub net_error: Option<String>,
    #[serde(default)]
    pub signaling_status: SignalingStatus,
    #[serde(default)]
    pub signaling_error: Option<String>,
    #[serde(default)]
    pub local_player_id: Option<PlayerId>,
    #[serde(default)]
    pub host_player_id: Option<PlayerId>,
    #[serde(default)]
    pub is_host: bool,
    #[serde(default)]
    pub peer_count: usize,
    /// `true` strictly when `sync_status == SyncStatus::Synced`.
    #[serde(default)]
    pub sync_ok: bool,
    #[serde(default)]
    pub sync_status: SyncStatus,
    #[serde(default)]
    pub sync_last_checked_tick: Option<u64>,
    #[serde(default)]
    pub players: Vec<PlayerHudInfo>,
    #[serde(default)]
    pub net_provider: NetProvider,
    #[serde(default)]
    pub net_sync_mode: NetSyncMode,
    #[serde(default)]
    pub input_delay_ticks: u16,
    #[serde(default)]
    pub prediction_window_ticks: u16,
    #[serde(default)]
    pub history_window_ticks: u16,
    #[serde(default)]
    pub session_epoch: u64,
    #[serde(default)]
    pub calculated_tick: u64,
    /// `None` when unknown or for `reference/state-sync` (never synthesized).
    #[serde(default)]
    pub confirmed_tick: Option<u64>,
    #[serde(default)]
    pub extended_state_hash: Option<String>,
    #[serde(default)]
    pub rollback_count: u64,
    #[serde(default)]
    pub orders_applied_count: u64,
    /// Rendered Bevy frames observed in the graphical client (separate from simulation ticks).
    #[serde(default)]
    pub frame_count: u64,
    /// Milliseconds from scene startup to first visible rendered frame.
    #[serde(default)]
    pub ttff_ms: Option<f32>,
    #[serde(default)]
    pub local_player_id_str: Option<String>,
    #[serde(default)]
    pub host_player_id_str: Option<String>,
}

impl Default for HudSnapshot {
    fn default() -> Self {
        Self {
            tick: 0,
            tick_rate_hz: 15,
            fps: 0.0,
            sim_tick_ms: 0.0,
            body_count: 0,
            paused: false,
            ui_captures_input: false,
            camera_distance: 28.0,
            camera_yaw_deg: 37.0,
            seed: 0x5EED_0001,
            state_hash: String::new(),
            scene_mode: AppSceneMode::Arena,
            camera_mode: CameraMode::Strategic,
            room_id: DEFAULT_ROOM_ID.to_string(),
            signaling_url: DEFAULT_SIGNALING_URL.to_string(),
            net_state: NetConnectionState::Solo,
            net_error: None,
            signaling_status: SignalingStatus::Offline,
            signaling_error: None,
            local_player_id: None,
            host_player_id: None,
            is_host: true,
            peer_count: 0,
            sync_ok: false,
            sync_status: SyncStatus::Unknown,
            sync_last_checked_tick: None,
            players: Vec::new(),
            net_provider: NetProvider::Reference,
            net_sync_mode: NetSyncMode::StateSync,
            input_delay_ticks: 0,
            prediction_window_ticks: 0,
            history_window_ticks: LIGHTYEAR_DEFAULT_HISTORY_WINDOW_TICKS,
            session_epoch: 0,
            calculated_tick: 0,
            confirmed_tick: None,
            extended_state_hash: None,
            rollback_count: 0,
            orders_applied_count: 0,
            frame_count: 0,
            ttff_ms: None,
            local_player_id_str: None,
            host_player_id_str: None,
        }
    }
}

/// Deterministic headless benchmark & cross-platform hash report (Phase 0.3.2 / 0.3.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeterminismBenchReport {
    pub target: String,
    pub engine: String,
    pub tick_rate_hz: u32,
    pub ticks_executed: u64,
    pub body_count: usize,
    pub total_sim_ms: f32,
    pub avg_tick_ms: f32,
    pub state_hash: String,
}

/// Native/graphical pipeline benchmark report emitted when `--bench-frames <N>` finishes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchReport {
    pub backend: String,
    pub cube_count: u32,
    pub tick_rate_hz: u32,
    pub physics: bool,
    pub shadows: bool,
    pub msaa: bool,
    pub vsync: bool,
    pub ttff_ms: f32,
    pub warmup_frames: u32,
    pub frames_measured: u32,
    pub avg_fps: f32,
    pub one_percent_low_fps: f32,
    pub frame_ms_avg: f32,
    pub frame_ms_p50: f32,
    pub frame_ms_p95: f32,
    pub frame_ms_p99: f32,
    pub frame_ms_max: f32,
    pub sim_ticks_executed: u64,
    pub sim_tick_ms_avg: f32,
    pub sim_tick_ms_p99: f32,
    pub sim_tick_ms_max: f32,
}

/// Legacy Phase 0.1 smoke status alias kept for compatibility.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmokeStatus {
    pub target: String,
    pub engine: String,
    pub tick_rate_hz: u32,
    pub ticks_executed: u64,
    pub body_count: usize,
    pub state_hash: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_command_json_roundtrip() {
        let commands = [
            UiCommand::SetPaused { paused: true },
            UiCommand::RespawnCubes {
                seed: 42,
                count: 300,
            },
            UiCommand::SetUiCapturesInput { captured: true },
            UiCommand::SetTickRate { tick_rate_hz: 15 },
            UiCommand::JoinRoom {
                room_id: "arena-1".to_string(),
                signaling_url: DEFAULT_SIGNALING_URL.to_string(),
            },
            UiCommand::LeaveRoom,
            UiCommand::ToggleCameraMode,
            UiCommand::SetCameraMode {
                mode: CameraMode::FirstPerson,
            },
            UiCommand::IssueMoveOrder {
                target: [4.5, -3.25],
            },
            UiCommand::SetInputOverride {
                input: Some(MoveInput {
                    forward: 1,
                    strafe: 0,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: None,
                }),
            },
            UiCommand::SetInputOverride { input: None },
        ];

        for cmd in commands {
            let json = serde_json::to_string(&cmd).expect("serialize UiCommand");
            let decoded: UiCommand = serde_json::from_str(&json).expect("deserialize UiCommand");
            assert_eq!(decoded, cmd);
        }
    }

    #[test]
    fn platform_config_network_validation_enforces_compatibility() {
        let mut cfg = PlatformConfig::default();
        assert!(cfg.validate_network_config().is_ok());

        cfg.net_sync_mode = NetSyncMode::Rollback;
        assert!(cfg.validate_network_config().is_err());

        cfg.apply_lightyear_rollback_defaults();
        assert_eq!(cfg.net_provider, NetProvider::Lightyear);
        assert_eq!(cfg.net_sync_mode, NetSyncMode::Rollback);
        assert_eq!(cfg.tick_rate_hz, 30);
        assert_eq!(cfg.input_delay_ticks, 1);
        assert_eq!(cfg.prediction_window_ticks, 8);
        assert_eq!(cfg.history_window_ticks, 32);
        assert!(cfg.validate_network_config().is_ok());

        cfg.prediction_window_ticks = 0;
        assert!(cfg.validate_network_config().is_err());

        cfg.net_sync_mode = NetSyncMode::Lockstep;
        assert!(cfg.validate_network_config().is_ok());
        cfg.prediction_window_ticks = 4;
        assert!(cfg.validate_network_config().is_err());
    }

    #[test]
    fn net_message_json_roundtrip() {
        let snapshot = ArenaSnapshot {
            tick: 42,
            tick_rate_hz: 15,
            room_seed: fnv1a_64(b"arena-1"),
            arena_half_extent: 24.0,
            players: vec![PlayerCubeState {
                id: 1001,
                color_index: 2,
                position: [1.5, 0.5, -3.25],
                velocity: [2.0, 0.0, -1.0],
                yaw: 0.75,
                input: MoveInput {
                    forward: 1,
                    strafe: -1,
                    turn: 0,
                    world_relative: true,
                    aim_yaw_q: Some(quantize_aim_yaw(1.25)),
                },
                move_target: Some([10.0, -5.0]),
            }],
        };

        let messages = [
            NetMessage::Hello {
                player_id: 1001,
                tick: 42,
                has_active_room: true,
            },
            NetMessage::RoomStateSync { snapshot },
            NetMessage::PlayerInput {
                player_id: 1001,
                tick: 43,
                input: MoveInput {
                    forward: 1,
                    strafe: 0,
                    turn: -1,
                    world_relative: false,
                    aim_yaw_q: Some(quantize_aim_yaw(-0.75)),
                },
                position: [1.5, 0.5, -3.25],
                velocity: [0.0, 0.0, 0.0],
                yaw: 0.5,
            },
            NetMessage::MoveOrder {
                player_id: 1001,
                target: [4.0, 8.0],
            },
            NetMessage::PlayerLeft { player_id: 1001 },
            NetMessage::StateHashCheck {
                tick: 45,
                state_hash: "0123456789abcdef".to_string(),
            },
        ];

        for msg in messages {
            let json = serde_json::to_string(&msg).expect("serialize NetMessage");
            let decoded: NetMessage = serde_json::from_str(&json).expect("deserialize NetMessage");
            assert_eq!(decoded, msg);
        }
    }

    #[test]
    fn hud_snapshot_json_roundtrip() {
        let snap = HudSnapshot {
            tick: 1000,
            tick_rate_hz: 15,
            fps: 59.9,
            sim_tick_ms: 0.45,
            body_count: 6,
            paused: false,
            ui_captures_input: true,
            camera_distance: 28.5,
            camera_yaw_deg: 45.0,
            seed: 12345,
            state_hash: "deadbeef".to_string(),
            scene_mode: AppSceneMode::Arena,
            camera_mode: CameraMode::FirstPerson,
            room_id: "arena-1".to_string(),
            signaling_url: DEFAULT_SIGNALING_URL.to_string(),
            net_state: NetConnectionState::Connected,
            net_error: None,
            signaling_status: SignalingStatus::Connected,
            signaling_error: None,
            local_player_id: Some(1001),
            host_player_id: Some(1001),
            is_host: true,
            peer_count: 2,
            sync_ok: true,
            sync_status: SyncStatus::Synced,
            sync_last_checked_tick: Some(990),
            players: vec![PlayerHudInfo {
                id: 1001,
                color_index: 0,
                is_local: true,
                is_host: true,
            }],
            net_provider: NetProvider::Lightyear,
            net_sync_mode: NetSyncMode::Rollback,
            input_delay_ticks: 1,
            prediction_window_ticks: 8,
            history_window_ticks: 32,
            session_epoch: 2,
            calculated_tick: 1000,
            confirmed_tick: Some(998),
            extended_state_hash: Some("cafebabe".to_string()),
            rollback_count: 3,
            orders_applied_count: 4,
            frame_count: 1800,
            ttff_ms: Some(42.5),
            local_player_id_str: Some("1001".to_string()),
            host_player_id_str: Some("1001".to_string()),
        };
        let json = serde_json::to_string(&snap).expect("serialize HudSnapshot");
        let decoded: HudSnapshot = serde_json::from_str(&json).expect("deserialize HudSnapshot");
        assert_eq!(decoded.tick, 1000);
        assert_eq!(decoded.body_count, 6);
        assert!(decoded.ui_captures_input);
        assert_eq!(decoded.camera_mode, CameraMode::FirstPerson);
        assert_eq!(decoded.net_state, NetConnectionState::Connected);
        assert_eq!(decoded.players.len(), 1);
        assert_eq!(decoded.net_provider, NetProvider::Lightyear);
        assert_eq!(decoded.net_sync_mode, NetSyncMode::Rollback);
        assert_eq!(decoded.calculated_tick, 1000);
        assert_eq!(decoded.confirmed_tick, Some(998));
        assert_eq!(decoded.frame_count, 1800);
    }

    #[test]
    fn bench_reports_json_roundtrip() {
        let det = DeterminismBenchReport {
            target: "x86_64-linux-native".to_string(),
            engine: "Bevy 0.20 + Rapier3D 0.36".to_string(),
            tick_rate_hz: 60,
            ticks_executed: 1000,
            body_count: 300,
            total_sim_ms: 420.5,
            avg_tick_ms: 0.4205,
            state_hash: "abcdef01".to_string(),
        };
        let json = serde_json::to_string(&det).expect("serialize DeterminismBenchReport");
        let decoded: DeterminismBenchReport =
            serde_json::from_str(&json).expect("deserialize DeterminismBenchReport");
        assert_eq!(decoded, det);

        let bench = BenchReport {
            backend: "GL".to_string(),
            cube_count: 300,
            tick_rate_hz: 60,
            physics: true,
            shadows: false,
            msaa: false,
            vsync: true,
            ttff_ms: 412.0,
            warmup_frames: 30,
            frames_measured: 180,
            avg_fps: 59.8,
            one_percent_low_fps: 55.2,
            frame_ms_avg: 16.7,
            frame_ms_p50: 16.6,
            frame_ms_p95: 17.4,
            frame_ms_p99: 18.1,
            frame_ms_max: 21.0,
            sim_ticks_executed: 180,
            sim_tick_ms_avg: 0.85,
            sim_tick_ms_p99: 1.4,
            sim_tick_ms_max: 1.9,
        };
        let bench_json = serde_json::to_string(&bench).expect("serialize BenchReport");
        let bench_decoded: BenchReport =
            serde_json::from_str(&bench_json).expect("deserialize BenchReport");
        assert_eq!(bench_decoded, bench);
    }

    #[test]
    fn smoke_status_json_roundtrip() {
        let status = SmokeStatus {
            target: "x86_64-linux-native".to_string(),
            engine: "Bevy 0.20 + Rapier3D 0.36".to_string(),
            tick_rate_hz: 60,
            ticks_executed: 120,
            body_count: 300,
            state_hash: "001e9894".to_string(),
        };
        let json = serde_json::to_string(&status).expect("serialize SmokeStatus");
        let decoded: SmokeStatus = serde_json::from_str(&json).expect("deserialize SmokeStatus");
        assert_eq!(decoded, status);
    }

    #[test]
    fn fnv1a_and_color_palette_are_deterministic() {
        assert_eq!(fnv1a_64(b"arena-1"), fnv1a_64(b"arena-1"));
        assert_ne!(fnv1a_64(b"arena-1"), fnv1a_64(b"arena-2"));
        assert_eq!(player_color_rgb(0), player_color_rgb(8));
        assert_ne!(player_color_rgb(0), player_color_rgb(1));
    }
}
