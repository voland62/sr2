import { create } from "zustand";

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
}

export type UiCommand =
  | { type: "set_paused"; paused: boolean }
  | { type: "respawn_cubes"; seed: number; count: number }
  | { type: "set_ui_captures_input"; captured: boolean }
  | { type: "set_tick_rate"; tick_rate_hz: number };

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
  body_count: 300,
  paused: false,
  ui_captures_input: false,
  camera_distance: 28,
  camera_yaw_deg: 37,
  seed: 0x5eed0001,
  state_hash: "",
};

export const useHudStore = create<HudState>((set) => ({
  engineReady: false,
  error: null,
  snapshot: initialSnapshot,
  setEngineReady: (engineReady) => set({ engineReady }),
  setError: (error) => set({ error }),
  setSnapshot: (snapshot) => set({ snapshot }),
}));
