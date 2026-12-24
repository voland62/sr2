import { useEffect, useState } from "react";
import initWasm, { run_smoke_check } from "@sr2/app-web";
import wasmUrl from "@sr2/app-web-pkg/sr2_app_web_bg.wasm?url";

interface SmokeStatus {
  target: string;
  engine: string;
  tick_rate_hz: number;
  ticks_executed: number;
  body_count: number;
  state_hash: string;
}

interface LoadingProgress {
  stage: "downloading" | "initializing" | "ready" | "error";
  loadedBytes: number;
  totalBytes: number | null;
  detail: string;
}

function formatMb(bytes: number): string {
  return `${(bytes / (1024 * 1024)).toFixed(1)} MB`;
}

// Module-level loader prevents double-fetching WASM under React StrictMode.
let sharedBootPromise: Promise<SmokeStatus> | null = null;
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

function bootEngineOnce(): Promise<SmokeStatus> {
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

      const raw = run_smoke_check(120);
      const parsed = JSON.parse(raw) as SmokeStatus;

      emitProgress({
        stage: "ready",
        loadedBytes: lastProgress.loadedBytes,
        totalBytes: lastProgress.totalBytes,
        detail: "Ready",
      });

      return parsed;
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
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
  const [status, setStatus] = useState<SmokeStatus | null>(null);
  const [error, setError] = useState<string | null>(null);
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

    bootEngineOnce()
      .then((result) => {
        if (!cancelled) {
          setStatus(result);
        }
      })
      .catch((err) => {
        if (!cancelled) {
          setError(err instanceof Error ? err.message : String(err));
        }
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
  const isLoading = !error && !status;
  const isHudVisible = Boolean(error || status);

  return (
    <div className="viewport">
      <canvas id="game-canvas" />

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

      <div className="hud-overlay">
        <div className={isHudVisible ? "hud-panel visible" : "hud-panel"}>
          <h1>SR2 Clone — Phase 0.1 WASM Bridge Smoke Test</h1>
          {error && <pre className="hud-error">Error: {error}</pre>}
          {status && <pre>{JSON.stringify(status, null, 2)}</pre>}
        </div>
      </div>
    </div>
  );
}
