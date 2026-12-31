import { create } from "zustand";

export type CameraMode = "strategic" | "third_person" | "first_person";
export type NetConnectionState = "solo" | "connecting" | "connected" | "error";
export type SignalingStatus = "offline" | "connecting" | "connected" | "lost";
export type SyncStatus = "unknown" | "synced" | "diverged" | "stale" | "recovering";
export type NetProvider = "reference" | "lightyear";
export type NetSyncMode = "state_sync" | "lockstep" | "rollback";

export interface PlayerHudInfo {
  id: number;
  color_index: number;
  is_local: boolean;
  is_host: boolean;
}

export interface MoveInput {
  forward: number;
  strafe: number;
  turn: number;
  world_relative?: boolean;
}

export interface HudSnapshot {
  tick: number;
  tick_rate_hz: number;
  fps: number;
  sim_tick_ms: number;
  body_count: number;
  paused: boolean;
  ui_captures_input: boolean;
  camera_distance: number;
  camera_yaw_deg: number;
  seed: number;
  state_hash: string;
  scene_mode?: "arena" | "bench_cubes";
  camera_mode?: CameraMode;
  room_id?: string;
  signaling_url?: string;
  net_provider?: NetProvider;
  net_sync_mode?: NetSyncMode;
  input_delay_ticks?: number;
  prediction_window_ticks?: number;
  history_window_ticks?: number;
  net_state?: NetConnectionState;
  net_error?: string | null;
  signaling_status?: SignalingStatus;
  signaling_error?: string | null;
  local_player_id?: number | null;
  local_player_id_str?: string | null;
  host_player_id?: number | null;
  host_player_id_str?: string | null;
  is_host?: boolean;
  peer_count?: number;
  session_epoch?: number;
  calculated_tick?: number;
  confirmed_tick?: number | null;
  extended_state_hash?: string | null;
  rollback_count?: number;
  orders_applied_count?: number;
  frame_count?: number;
  ttff_ms?: number | null;
  sync_ok?: boolean;
  sync_status?: SyncStatus;
  sync_last_checked_tick?: number | null;
  players?: PlayerHudInfo[];
}

export type UiCommand =
  | { type: "set_paused"; paused: boolean }
  | { type: "respawn_cubes"; seed: number; count: number }
  | { type: "set_ui_captures_input"; captured: boolean }
  | { type: "set_tick_rate"; tick_rate_hz: number }
  | { type: "join_room"; room_id: string; signaling_url: string }
  | { type: "leave_room" }
  | { type: "toggle_camera_mode" }
  | { type: "set_camera_mode"; mode: CameraMode }
  | { type: "issue_move_order"; target: [number, number] }
  | { type: "set_input_override"; input: MoveInput | null };

interface HudState {
  engineReady: boolean;
  error: string | null;
  snapshot: HudSnapshot;
  setEngineReady: (ready: boolean) => void;
  setError: (error: string | null) => void;
  setSnapshot: (snapshot: HudSnapshot) => void;
}

const initialSnapshot: HudSnapshot = {
  tick: 0,
  tick_rate_hz: 15,
  fps: 0,
  sim_tick_ms: 0,
  body_count: 1,
  paused: false,
  ui_captures_input: false,
  camera_distance: 42,
  camera_yaw_deg: 0,
  seed: 0,
  state_hash: "",
  scene_mode: "arena",
  camera_mode: "strategic",
  room_id: "arena-1",
  signaling_url: "ws://127.0.0.1:3536",
  net_provider: "reference",
  net_sync_mode: "state_sync",
  input_delay_ticks: 0,
  prediction_window_ticks: 0,
  history_window_ticks: 32,
  net_state: "solo",
  net_error: null,
  signaling_status: "offline",
  signaling_error: null,
  local_player_id: null,
  local_player_id_str: null,
  host_player_id: null,
  host_player_id_str: null,
  is_host: true,
  peer_count: 0,
  session_epoch: 0,
  calculated_tick: 0,
  confirmed_tick: null,
  extended_state_hash: null,
  rollback_count: 0,
  orders_applied_count: 0,
  frame_count: 0,
  ttff_ms: null,
  sync_ok: false,
  sync_status: "unknown",
  sync_last_checked_tick: null,
  players: [],
};

export const useHudStore = create<HudState>((set) => ({
  engineReady: false,
  error: null,
  snapshot: initialSnapshot,
  setEngineReady: (engineReady) => set({ engineReady }),
  setError: (error) => set({ error }),
  setSnapshot: (snapshot) => set({ snapshot }),
}));
