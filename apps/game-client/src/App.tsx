import { useEffect, useState } from "react";
import initWasm, * as appWeb from "@sr2/app-web";
import wasmUrl from "@sr2/app-web-pkg/sr2_app_web_bg.wasm?url";
import { type HudSnapshot, type UiCommand, useHudStore } from "./store/hudStore";

const CONTROLS_STORAGE_KEY = "sr2.controls.v1";

interface ExtendedAppWebBindings {
  start_web_app_with_config?: (configJson: string) => void;
  drain_client_telemetry_json?: () => string;
  set_web_fullscreen?: (fullscreen: boolean) => void;
  set_web_pointer_locked?: (locked: boolean) => void;
  get_default_controls_json?: () => string;
  get_active_controls_json?: () => string;
  set_controls_profile_json?: (profileJson: string) => string;
}

const appWebExt = appWeb as typeof appWeb & ExtendedAppWebBindings;

interface LoadingProgress {
  stage: "downloading" | "initializing" | "ready" | "error";
  loadedBytes: number;
  totalBytes: number | null;
  detail: string;
}

declare global {
  interface Window {
    __SR2_DEBUG__?: {
      runSmokeCheck: (ticks?: number, cubeCount?: number) => unknown;
      runDeterminismBench: (ticks?: number, cubeCount?: number, tickRateHz?: number) => unknown;
      sendCommand: (cmd: UiCommand) => void;
      getSnapshot: () => HudSnapshot;
      drainTelemetry: () => { events: unknown[]; dropped: number };
      getDefaultControls: () => unknown;
      getControlsProfile: () => unknown;
      setControlsProfile: (profile: unknown) => unknown;
      resetControlsProfile: () => unknown;
    };
  }
}

function formatMb(bytes: number): string {
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

// Module-level loader prevents double-fetching/double-starting Bevy under React StrictMode.
let sharedBootPromise: Promise<void> | null = null;
let lastProgress: LoadingProgress = {
  stage: "downloading",
  loadedBytes: 0,
  totalBytes: null,
  detail: "Connecting...",
};
const progressListeners = new Set<(progress: LoadingProgress) => void>();

function emitProgress(next: LoadingProgress) {
  lastProgress = next;
  for (const listener of progressListeners) {
    listener(next);
  }
}

function dispatchCommand(cmd: UiCommand) {
  try {
    appWeb.send_ui_command(JSON.stringify(cmd));
  } catch (err) {
    console.error("Failed to send UiCommand:", err);
  }
}

function parseOptionalInt(raw: string | null): number | undefined {
  if (!raw || raw.trim() === "") {
    return undefined;
  }
  const parsed = Number.parseInt(raw, 10);
  return Number.isFinite(parsed) && parsed >= 0 ? parsed : undefined;
}

async function fetchTrackedWasmResponse(url: string): Promise<Response> {
  const response = await fetch(url);
  if (!response.ok) {
    throw new Error(`Failed to fetch WASM (${response.status} ${response.statusText})`);
  }

  const contentLengthHeader = response.headers.get("content-length");
  const parsedTotal = contentLengthHeader ? Number(contentLengthHeader) : null;
  const totalBytes =
    parsedTotal && Number.isFinite(parsedTotal) && parsedTotal > 0 ? parsedTotal : null;

  if (!response.body || typeof TransformStream === "undefined") {
    return response;
  }

  let loadedBytes = 0;
  let lastEmitAt = 0;

  const trackedStream = response.body.pipeThrough(
    new TransformStream<Uint8Array, Uint8Array>({
      transform(chunk, controller) {
        loadedBytes += chunk.byteLength;
        const now = performance.now();
        if (now - lastEmitAt >= 60) {
          lastEmitAt = now;
          emitProgress({
            stage: "downloading",
            loadedBytes,
            totalBytes,
            detail: totalBytes
              ? `Downloading WASM: ${formatMb(loadedBytes)} / ${formatMb(totalBytes)}`
              : `Downloading WASM: ${formatMb(loadedBytes)}`,
          });
        }
        controller.enqueue(chunk);
      },
      flush() {
        emitProgress({
          stage: "initializing",
          loadedBytes,
          totalBytes: totalBytes ?? loadedBytes,
          detail: "Finalizing WebAssembly...",
        });
      },
    })
  );

  const headers = new Headers(response.headers);
  if (!headers.has("content-type")) {
    headers.set("content-type", "application/wasm");
  }

  return new Response(trackedStream, {
    status: response.status,
    statusText: response.statusText,
    headers,
  });
}

function bootEngineOnce(): Promise<void> {
  if (sharedBootPromise) {
    return sharedBootPromise;
  }

  sharedBootPromise = (async () => {
    try {
      emitProgress({
        stage: "downloading",
        loadedBytes: 0,
        totalBytes: null,
        detail: "Downloading WASM...",
      });

      const trackedResponse = await fetchTrackedWasmResponse(wasmUrl);
      await initWasm({ module_or_path: trackedResponse });

      const params = new URLSearchParams(window.location.search);
      const isBenchMode = params.get("bench") === "1";

      const readStoredControlsJson = (): string | undefined => {
        try {
          return window.localStorage.getItem(CONTROLS_STORAGE_KEY) ?? undefined;
        } catch {
          return undefined;
        }
      };

      const saveStoredControlsJson = (json: string | null) => {
        try {
          if (json === null) {
            window.localStorage.removeItem(CONTROLS_STORAGE_KEY);
          } else {
            window.localStorage.setItem(CONTROLS_STORAGE_KEY, json);
          }
        } catch {
          // Ignore storage quota / private-browsing errors cleanly.
        }
      };

      const syncBrowserFullscreen = () => {
        if (typeof appWebExt.set_web_fullscreen !== "function") {
          return;
        }
        const fsEl = document.fullscreenElement;
        const canvas = document.getElementById("game-canvas");
        const active = Boolean(fsEl && canvas && (fsEl === canvas || fsEl.contains(canvas)));
        appWebExt.set_web_fullscreen(active);
      };

      const syncBrowserPointerLock = () => {
        if (typeof appWebExt.set_web_pointer_locked !== "function") {
          return;
        }
        const canvas = document.getElementById("game-canvas");
        appWebExt.set_web_pointer_locked(Boolean(canvas && document.pointerLockElement === canvas));
      };

      document.addEventListener("fullscreenchange", syncBrowserFullscreen);
      document.addEventListener("pointerlockchange", syncBrowserPointerLock);
      syncBrowserFullscreen();
      syncBrowserPointerLock();

      window.__SR2_DEBUG__ = {
        runSmokeCheck: (ticks = 1000, cubeCount = 300) =>
          JSON.parse(appWeb.run_smoke_check(ticks, cubeCount)),
        runDeterminismBench: (ticks = 1000, cubeCount = 300, tickRateHz = 15) =>
          JSON.parse(appWeb.run_determinism_bench(ticks, cubeCount, tickRateHz)),
        sendCommand: dispatchCommand,
        getSnapshot: () => useHudStore.getState().snapshot,
        drainTelemetry: () => {
          if (typeof appWebExt.drain_client_telemetry_json === "function") {
            return JSON.parse(appWebExt.drain_client_telemetry_json()) as {
              events: unknown[];
              dropped: number;
            };
          }
          return { events: [], dropped: 0 };
        },
        getDefaultControls: () => {
          if (typeof appWebExt.get_default_controls_json === "function") {
            return JSON.parse(appWebExt.get_default_controls_json());
          }
          return null;
        },
        getControlsProfile: () => {
          if (typeof appWebExt.get_active_controls_json === "function") {
            return JSON.parse(appWebExt.get_active_controls_json());
          }
          return null;
        },
        setControlsProfile: (profile: unknown) => {
          const serialized = typeof profile === "string" ? profile : JSON.stringify(profile);
          if (typeof appWebExt.set_controls_profile_json === "function") {
            const res = JSON.parse(appWebExt.set_controls_profile_json(serialized)) as {
              profile: unknown;
              warnings: string[];
            };
            saveStoredControlsJson(JSON.stringify(res.profile));
            return res;
          }
          saveStoredControlsJson(serialized);
          return { profile, warnings: [] };
        },
        resetControlsProfile: () => {
          saveStoredControlsJson(null);
          if (
            typeof appWebExt.get_default_controls_json === "function" &&
            typeof appWebExt.set_controls_profile_json === "function"
          ) {
            return JSON.parse(
              appWebExt.set_controls_profile_json(appWebExt.get_default_controls_json())
            );
          }
          return null;
        },
      };

      if (isBenchMode) {
        const ticks = Number.parseInt(params.get("ticks") ?? "1000", 10) || 1000;
        const cubes = Number.parseInt(params.get("cubes") ?? "300", 10) || 300;
        const hz = Number.parseInt(params.get("hz") ?? "15", 10) || 15;
        const raw = appWeb.run_determinism_bench(ticks, cubes, hz);
        const resultEl = document.getElementById("bench-result");
        if (resultEl) {
          resultEl.textContent = raw;
        }
        const reportUrl = params.get("reportUrl");
        if (reportUrl) {
          await fetch(reportUrl, {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: raw,
          });
        }
        useHudStore.getState().setEngineReady(true);
        emitProgress({
          stage: "ready",
          loadedBytes: lastProgress.loadedBytes,
          totalBytes: lastProgress.totalBytes,
          detail: "Benchmark complete",
        });
        return;
      }

      emitProgress({
        stage: "initializing",
        loadedBytes: lastProgress.loadedBytes,
        totalBytes: lastProgress.totalBytes,
        detail: "Starting Bevy 3D canvas...",
      });

      const initialRoom = params.get("room") ?? undefined;
      const signalingUrl = params.get("signaling") ?? undefined;
      const provider = params.get("provider") ?? undefined;
      const sync = params.get("sync") ?? undefined;
      const tickRateHz = parseOptionalInt(params.get("hz"));
      const inputDelayTicks = parseOptionalInt(params.get("delay"));
      const predictionWindowTicks = parseOptionalInt(params.get("window"));
      const historyWindowTicks = parseOptionalInt(params.get("history"));
      const roomSeedOverride = parseOptionalInt(params.get("seed"));
      const enableTelemetry = params.get("telemetry") === "1";
      const enableShadows = params.get("shadows") === "0" ? false : undefined;
      const enableMsaa = params.get("msaa") === "0" ? false : undefined;
      const edgeScrollMode = params.get("edgeScroll") ?? undefined;
      const controlsJson = readStoredControlsJson();

      try {
        if (typeof appWebExt.start_web_app_with_config === "function") {
          const launchConfig = {
            canvas_selector: "#game-canvas",
            room: initialRoom,
            signaling_url: signalingUrl,
            provider,
            sync,
            tick_rate_hz: tickRateHz,
            input_delay_ticks: inputDelayTicks,
            prediction_window_ticks: predictionWindowTicks,
            history_window_ticks: historyWindowTicks,
            room_seed_override: roomSeedOverride,
            enable_telemetry: enableTelemetry,
            enable_shadows: enableShadows,
            enable_msaa: enableMsaa,
            controls_json: controlsJson,
            edge_scroll_mode: edgeScrollMode,
          };
          appWebExt.start_web_app_with_config(JSON.stringify(launchConfig));
        } else if (provider || sync) {
          throw new Error(
            "This WASM build does not export start_web_app_with_config; rebuild WASM with `just wasm`."
          );
        } else {
          appWeb.start_web_app("#game-canvas", initialRoom, signalingUrl);
        }
      } catch (err) {
        // winit on web intentionally throws a control-flow exception to hand off the event loop.
        const msg = err instanceof Error ? err.message : String(err);
        if (!msg.includes("Using exceptions for control flow")) {
          throw err;
        }
      }

      // Keep debug telemetry store updated at 10 Hz (game HUD itself is rendered inside Bevy via bevy_ui)
      window.setInterval(() => {
        const raw = appWeb.poll_hud_snapshot();
        if (raw) {
          useHudStore.getState().setSnapshot(JSON.parse(raw) as HudSnapshot);
        }
      }, 100);

      useHudStore.getState().setEngineReady(true);
      emitProgress({
        stage: "ready",
        loadedBytes: lastProgress.loadedBytes,
        totalBytes: lastProgress.totalBytes,
        detail: "Ready",
      });
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      useHudStore.getState().setError(message);
      emitProgress({
        stage: "error",
        loadedBytes: lastProgress.loadedBytes,
        totalBytes: lastProgress.totalBytes,
        detail: message,
      });
      throw err;
    }
  })();

  return sharedBootPromise;
}

export function App() {
  const engineReady = useHudStore((s) => s.engineReady);
  const error = useHudStore((s) => s.error);
  const [progress, setProgress] = useState<LoadingProgress>(lastProgress);

  useEffect(() => {
    let cancelled = false;
    const onProgress = (next: LoadingProgress) => {
      if (!cancelled) {
        setProgress(next);
      }
    };

    progressListeners.add(onProgress);
    onProgress(lastProgress);

    void bootEngineOnce().catch(() => {
      // Error state is already published into Zustand store
    });

    return () => {
      cancelled = true;
      progressListeners.delete(onProgress);
    };
  }, []);

  const hasDeterminatePercent =
    progress.stage === "downloading" &&
    progress.totalBytes !== null &&
    progress.totalBytes > 0;
  const percent = hasDeterminatePercent
    ? Math.min(100, Math.round((progress.loadedBytes / progress.totalBytes!) * 100))
    : null;
  const isLoading = !error && !engineReady;

  return (
    <div className="viewport">
      <canvas id="game-canvas" onContextMenu={(e) => e.preventDefault()} />
      <pre id="bench-result" data-testid="bench-result" style={{ display: "none" }} />

      <div
        className={isLoading ? "loading-backdrop" : "loading-backdrop hidden"}
        role="status"
        aria-live="polite"
        aria-hidden={!isLoading}
      >
        <div className="loading-card">
          <div className="loading-header">
            <span className="loading-title">SR2 Loading...</span>
            {percent !== null && <span className="loading-percent">{percent}%</span>}
          </div>
          <div className="progress-track">
            <div
              className={percent === null ? "progress-fill indeterminate" : "progress-fill"}
              style={percent !== null ? { width: `${percent}%` } : undefined}
            />
          </div>
          <div className="loading-detail">{progress.detail}</div>
        </div>
      </div>

      {error && (
        <div className="boot-error-backdrop" role="alert">
          <div className="boot-error-card">
            <h1>SR2 Boot Error</h1>
            <pre className="hud-error">{error}</pre>
          </div>
        </div>
      )}
    </div>
  );
}
