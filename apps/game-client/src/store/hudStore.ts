import { create } from "zustand";

export type CameraMode = "strategic" | "first_person";
export type NetConnectionState = "solo" | "connecting" | "connected" | "error";
export type SignalingStatus = "offline" | "connecting" | "connected" | "lost";
export type SyncStatus = "unknown" | "synced" | "diverged" | "stale" | "recovering";

export interface PlayerHudInfo {
  id: number;
  color_index: number;
  is_local: boolean;
  is_host: boolean;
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
  net_state?: NetConnectionState;
  net_error?: string | null;
  signaling_status?: SignalingStatus;
  signaling_error?: string | null;
  local_player_id?: number | null;
  host_player_id?: number | null;
  is_host?: boolean;
  peer_count?: number;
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
  | { type: "set_camera_mode"; mode: CameraMode };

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
  net_state: "solo",
  net_error: null,
  signaling_status: "offline",
  signaling_error: null,
  local_player_id: null,
  host_player_id: null,
  is_host: true,
  peer_count: 0,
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
