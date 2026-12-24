import { useCallback, useEffect, useRef, useState } from "react";
import initWasm, {
  poll_hud_snapshot,
  run_determinism_bench,
  run_smoke_check,
  send_ui_command,
  start_web_app,
} from "@sr2/app-web";
import wasmUrl from "@sr2/app-web-pkg/sr2_app_web_bg.wasm?url";
import { type HudSnapshot, type UiCommand, useHudStore } from "./store/hudStore";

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
    };
  }
}

const MOCK_PARTS = Array.from({ length: 24 }, (_, idx) => ({
  id: `SR2-MOD-${String(idx + 1).padStart(2, "0")}`,
  name: [
    "Hover Chassis Mk.I",
    "Tracked Hull Mk.II",
    "Plasma Turret",
    "Laser Cannon",
    "Missile Pod",
    "Repair Drone Bay",
  ][idx % 6],
  massKg: 120 + idx * 35,
}));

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
    send_ui_command(JSON.stringify(cmd));
  } catch (err) {
    console.error("Failed to send UiCommand:", err);
  }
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

      window.__SR2_DEBUG__ = {
        runSmokeCheck: (ticks = 1000, cubeCount = 300) =>
          JSON.parse(run_smoke_check(ticks, cubeCount)),
        runDeterminismBench: (ticks = 1000, cubeCount = 300, tickRateHz = 60) =>
          JSON.parse(run_determinism_bench(ticks, cubeCount, tickRateHz)),
        sendCommand: dispatchCommand,
        getSnapshot: () => useHudStore.getState().snapshot,
      };

      if (isBenchMode) {
        const ticks = Number.parseInt(params.get("ticks") ?? "1000", 10) || 1000;
        const cubes = Number.parseInt(params.get("cubes") ?? "300", 10) || 300;
        const hz = Number.parseInt(params.get("hz") ?? "60", 10) || 60;
        const raw = run_determinism_bench(ticks, cubes, hz);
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

      try {
        start_web_app("#game-canvas");
      } catch (err) {
        // winit on web intentionally throws a control-flow exception to hand off the event loop.
        const msg = err instanceof Error ? err.message : String(err);
        if (!msg.includes("Using exceptions for control flow")) {
          throw err;
        }
      }

      // Poll Bevy -> Zustand telemetry at 10 Hz
      window.setInterval(() => {
        const raw = poll_hud_snapshot();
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
  const snapshot = useHudStore((s) => s.snapshot);

  const [progress, setProgress] = useState<LoadingProgress>(lastProgress);
  const [seedInput, setSeedInput] = useState("1592590337");
  const [noteInput, setNoteInput] = useState("");

  const hoveredPanelsRef = useRef(0);
  const focusedInputsRef = useRef(0);
  const lastCaptureSentRef = useRef(false);

  const syncCaptureFlag = useCallback(() => {
    const shouldCapture = hoveredPanelsRef.current > 0 || focusedInputsRef.current > 0;
    if (shouldCapture !== lastCaptureSentRef.current) {
      lastCaptureSentRef.current = shouldCapture;
      dispatchCommand({ type: "set_ui_captures_input", captured: shouldCapture });
    }
  }, []);

  const panelHandlers = {
    onPointerEnter: () => {
      hoveredPanelsRef.current += 1;
      syncCaptureFlag();
    },
    onPointerLeave: () => {
      hoveredPanelsRef.current = Math.max(0, hoveredPanelsRef.current - 1);
      syncCaptureFlag();
    },
    onWheel: (e: React.WheelEvent) => {
      e.stopPropagation();
    },
    onKeyDown: (e: React.KeyboardEvent) => {
      e.stopPropagation();
    },
    onKeyUp: (e: React.KeyboardEvent) => {
      e.stopPropagation();
    },
  };

  const inputFocusHandlers = {
    onFocus: () => {
      focusedInputsRef.current += 1;
      syncCaptureFlag();
    },
    onBlur: () => {
      focusedInputsRef.current = Math.max(0, focusedInputsRef.current - 1);
      syncCaptureFlag();
    },
  };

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
  const isHudVisible = Boolean(error || engineReady);

  const handleTogglePause = () => {
    dispatchCommand({ type: "set_paused", paused: !snapshot.paused });
  };

  const handleRespawn = () => {
    const parsed = Number.parseInt(seedInput, 10);
    const seed = Number.isFinite(parsed) && parsed >= 0 ? parsed : snapshot.seed + 1;
    setSeedInput(String(seed));
    dispatchCommand({ type: "respawn_cubes", seed, count: 300 });
  };

  const handleNextSeedRespawn = () => {
    const nextSeed = snapshot.seed + 1;
    setSeedInput(String(nextSeed));
    dispatchCommand({ type: "respawn_cubes", seed: nextSeed, count: 300 });
  };

  const handleTickRate = (hz: number) => {
    dispatchCommand({ type: "set_tick_rate", tick_rate_hz: hz });
  };

  return (
    <div className="viewport">
      <canvas id="game-canvas" />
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

      <div className={isHudVisible ? "hud-overlay visible" : "hud-overlay"}>
        <section className="hud-panel" data-testid="telemetry-panel" {...panelHandlers}>
          <div className="hud-title-row">
            <h1>SR2 Phase 0.2 — Bevy + React Bridge</h1>
            <span className={snapshot.paused ? "badge paused" : "badge"}>
              {snapshot.paused ? "PAUSED" : `${snapshot.tick_rate_hz} Hz`}
            </span>
          </div>

          {error && <pre className="hud-error">Error: {error}</pre>}

          <div className="telemetry-grid">
            <div className="metric">
              <span>FPS</span>
              <strong data-testid="metric-fps">{snapshot.fps.toFixed(1)}</strong>
            </div>
            <div className="metric">
              <span>Sim tick</span>
              <strong data-testid="metric-sim-ms">{snapshot.sim_tick_ms.toFixed(2)} ms</strong>
            </div>
            <div className="metric">
              <span>Tick #</span>
              <strong data-testid="metric-tick">{snapshot.tick}</strong>
            </div>
            <div className="metric">
              <span>Bodies</span>
              <strong data-testid="metric-bodies">{snapshot.body_count}</strong>
            </div>
            <div className="metric">
              <span>Cam dist</span>
              <strong data-testid="metric-cam-dist">{snapshot.camera_distance.toFixed(1)}</strong>
            </div>
            <div className="metric">
              <span>Cam yaw</span>
              <strong data-testid="metric-cam-yaw">{snapshot.camera_yaw_deg.toFixed(0)}°</strong>
            </div>
          </div>

          <div className="hash-row">
            SHA-256: <span data-testid="metric-hash">{snapshot.state_hash.slice(0, 24) || "—"}…</span>
          </div>

          <div className="controls-row">
            <button type="button" className="btn" onClick={handleTogglePause}>
              {snapshot.paused ? "Resume" : "Pause"}
            </button>
            <button type="button" className="btn" onClick={handleRespawn}>
              Respawn (Seed)
            </button>
            <button type="button" className="btn" onClick={handleNextSeedRespawn}>
              Seed +1
            </button>
          </div>

          <div className="controls-row">
            <button
              type="button"
              className={snapshot.tick_rate_hz === 60 ? "btn active" : "btn"}
              onClick={() => handleTickRate(60)}
            >
              60 Hz
            </button>
            <button
              type="button"
              className={snapshot.tick_rate_hz === 15 ? "btn active" : "btn"}
              onClick={() => handleTickRate(15)}
            >
              15 Hz
            </button>
          </div>

          <div className="seed-row">
            <label htmlFor="seed-input">Seed:</label>
            <input
              id="seed-input"
              className="text-input"
              value={seedInput}
              onChange={(e) => setSeedInput(e.target.value)}
              {...inputFocusHandlers}
            />
          </div>

          <div className="hint">Canvas: drag / WASD to orbit, wheel to zoom, Space pause, R respawn.</div>
        </section>

        <section className="hud-panel" data-testid="input-isolation-panel" {...panelHandlers}>
          <div className="hud-title-row">
            <h2>Input Isolation Test (0.2.4)</h2>
            <span className={snapshot.ui_captures_input ? "badge captured" : "badge"}>
              {snapshot.ui_captures_input ? "UI CAPTURED" : "CANVAS ACTIVE"}
            </span>
          </div>

          <input
            type="text"
            className="text-input"
            data-testid="isolation-input"
            placeholder="Type WASD / Space / R here — camera must stay still"
            value={noteInput}
            onChange={(e) => setNoteInput(e.target.value)}
            {...inputFocusHandlers}
          />

          <div className="scroll-list" data-testid="isolation-scroll-list">
            {MOCK_PARTS.map((part) => (
              <div key={part.id} className="scroll-item">
                <span>
                  {part.id} · {part.name}
                </span>
                <span>{part.massKg} kg</span>
              </div>
            ))}
          </div>
        </section>
      </div>
    </div>
  );
}
