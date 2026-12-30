#!/usr/bin/env node
// Phase 1.6 Task 1.6.7 — Real Graphical Game Clients Verification:
//   Web (real Chrome + real apps/game-client HTML/canvas + Lightyear+Avian WASM)
//   <->
//   Native Linux (real sr2-app-desktop inside isolated Xvfb + software Vulkan)
//   over loopback sr2-signaling + dual-channel Matchbox WebRTC (ch0 + ch1).
//
// Constraints enforced:
//   - No external npm dependencies (Node 22 built-ins only).
//   - Isolated Xvfb display (never touches user's $DISPLAY).
//   - Temporary Chrome profile with browser sandbox INTACT (no --no-sandbox).
//   - Loopback networking only (127.0.0.1:0).
//   - Independent verification of finalized post-replay tick versions across ALL
//     shared epochs for both state_hash and extended_state_hash, exact-once orders,
//     Avian collision, local-only Space camera toggle, RTS MoveTo + WASD cancel,
//     leave->solo->rejoin, and separate visible-frame rendering telemetry.

import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";

const repoRoot = path.resolve(import.meta.dirname, "..");
const signalingBin = path.resolve(repoRoot, "target/debug/sr2-signaling");
const desktopBin = path.resolve(repoRoot, "target/debug/sr2-app-desktop");
const wasmGamePkgDir = path.resolve(repoRoot, "crates/app-web/pkg");
const webDistDir = path.resolve(repoRoot, "target/web-game-lightyear-dist");

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".mjs": "application/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".wasm": "application/wasm",
  ".json": "application/json; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".ico": "image/x-icon",
};

function parseArgs(argv) {
  const opts = {
    artifactsRoot: path.resolve(repoRoot, "target/test-artifacts/p2p"),
    seed: 12345,
    rebuildWeb: false,
    windowClose: false,
    selfTest: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--artifacts-dir" && argv[i + 1]) {
      opts.artifactsRoot = path.resolve(repoRoot, argv[++i]);
    } else if (arg === "--seed" && argv[i + 1]) {
      opts.seed = Number.parseInt(argv[++i], 10);
    } else if (arg === "--rebuild-web") {
      opts.rebuildWeb = true;
    } else if (arg === "--window-close") {
      opts.windowClose = true;
    } else if (arg === "--self-test") {
      opts.selfTest = true;
    } else if (arg === "-h" || arg === "--help") {
      console.log(
        "Usage: node scripts/test-game-web-linux.mjs [--self-test] [--rebuild-web] [--window-close] [--seed <N>] [--artifacts-dir <dir>]"
      );
      process.exit(0);
    } else {
      throw new Error(`Unknown option: ${arg}`);
    }
  }
  return opts;
}

function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

async function stopChild(child, killProcessGroup = false) {
  if (!child || child.exitCode !== null) return;
  const sendSig = (sig) => {
    try {
      if (killProcessGroup && child.pid) {
        process.kill(-child.pid, sig);
      } else {
        child.kill(sig);
      }
    } catch (_err) {
      try {
        child.kill(sig);
      } catch (_err2) {}
    }
  };
  sendSig("SIGTERM");
  const exited = await Promise.race([
    new Promise((resolve) => child.once("exit", () => resolve(true))),
    sleep(2500).then(() => false),
  ]);
  if (!exited && child.exitCode === null) {
    sendSig("SIGKILL");
    await Promise.race([
      new Promise((resolve) => child.once("exit", () => resolve(true))),
      sleep(1000),
    ]);
  }
}

function pickFreeXDisplay() {
  for (let d = 91; d <= 180; d += 1) {
    if (!fs.existsSync(`/tmp/.X${d}-lock`) && !fs.existsSync(`/tmp/.X11-unix/X${d}`)) {
      return `:${d}`;
    }
  }
  throw new Error("Could not find a free X display number in :91..:180");
}

async function startIsolatedXvfb() {
  const display = pickFreeXDisplay();
  const child = spawn("Xvfb", [display, "-screen", "0", "800x600x24", "-nolisten", "tcp"], {
    stdio: ["ignore", "pipe", "pipe"],
    detached: true,
  });
  let stderr = "";
  child.stderr.on("data", (c) => {
    stderr += c.toString("utf8");
  });

  const socketPath = `/tmp/.X11-unix/X${display.slice(1)}`;
  const deadline = Date.now() + 8000;
  while (Date.now() < deadline) {
    if (child.exitCode !== null) {
      throw new Error(`Xvfb exited early (code=${child.exitCode}): ${stderr}`);
    }
    if (fs.existsSync(socketPath)) {
      return {
        display,
        child,
        pid: child.pid,
        cleanup: async () => stopChild(child, true),
      };
    }
    await sleep(50);
  }
  await stopChild(child, true);
  throw new Error(`Xvfb ${display} did not become ready within 8s.\n${stderr}`);
}

function spawnSignalingServer() {
  return new Promise((resolve, reject) => {
    const child = spawn(signalingBin, ["127.0.0.1:0"], {
      stdio: ["ignore", "pipe", "pipe"],
    });
    let stdoutBuf = "";
    let stderrBuf = "";
    let settled = false;

    const timer = setTimeout(async () => {
      if (settled) return;
      settled = true;
      await stopChild(child);
      reject(new Error(`sr2-signaling timed out.\nstderr: ${stderrBuf}`));
    }, 10000);

    child.stdout.on("data", (chunk) => {
      stdoutBuf += chunk.toString("utf8");
      const match = stdoutBuf.match(/ws:\/\/127\.0\.0\.1:\d+/);
      if (match && !settled) {
        settled = true;
        clearTimeout(timer);
        resolve({ url: match[0], child, pid: child.pid });
      }
    });
    child.stderr.on("data", (chunk) => {
      stderrBuf += chunk.toString("utf8");
    });
    child.once("exit", (code) => {
      if (!settled) {
        settled = true;
        clearTimeout(timer);
        reject(new Error(`sr2-signaling exited early (code=${code}).\n${stderrBuf}`));
      }
    });
  });
}

function ensureWebDistBuilt(forceRebuild) {
  if (!fs.existsSync(path.join(wasmGamePkgDir, "sr2_app_web.js"))) {
    throw new Error(
      `Missing WASM game package at ${wasmGamePkgDir}. Run 'just wasm' first.`
    );
  }
  const wasmMtime = fs.statSync(path.join(wasmGamePkgDir, "sr2_app_web_bg.wasm")).mtimeMs;
  const distIndex = path.join(webDistDir, "index.html");
  const needsBuild =
    forceRebuild || !fs.existsSync(distIndex) || fs.statSync(distIndex).mtimeMs < wasmMtime;

  if (!needsBuild) {
    return;
  }
  const res = spawnSync(
    "pnpm",
    [
      "--filter",
      "@sr2/game-client",
      "exec",
      "vite",
      "build",
      "--outDir",
      webDistDir,
      "--emptyOutDir",
    ],
    {
      cwd: repoRoot,
      encoding: "utf8",
    }
  );
  if (res.status !== 0) {
    throw new Error(
      `Failed to build @sr2/game-client dist (status=${res.status}):\n${res.stdout}\n${res.stderr}`
    );
  }
}

function startStaticDistServer(rootDir) {
  const server = http.createServer((req, res) => {
    const reqUrl = new URL(req.url ?? "/", "http://127.0.0.1");
    let relPath = decodeURIComponent(reqUrl.pathname);
    if (relPath === "/" || relPath === "") {
      relPath = "/index.html";
    }
    const targetPath = path.resolve(rootDir, `.${relPath}`);
    if (!targetPath.startsWith(rootDir + path.sep) || !fs.existsSync(targetPath) || fs.statSync(targetPath).isDirectory()) {
      res.writeHead(404);
      res.end("Not found");
      return;
    }
    const ext = path.extname(targetPath);
    const stat = fs.statSync(targetPath);
    res.writeHead(200, {
      "content-type": MIME[ext] ?? "application/octet-stream",
      "content-length": stat.size,
      "cache-control": "no-store",
    });
    fs.createReadStream(targetPath).pipe(res);
  });

  return new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({
        port: addr.port,
        close: () => new Promise((r) => server.close(() => r())),
      });
    });
  });
}

class CdpClient {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    this.pending = new Map();
    this.consoleMessages = [];
    this.pageErrors = [];
    ws.addEventListener("message", (event) => {
      try {
        const msg = JSON.parse(String(event.data));
        if (msg.id && this.pending.has(msg.id)) {
          const { resolve, reject } = this.pending.get(msg.id);
          this.pending.delete(msg.id);
          if (msg.error) {
            reject(new Error(`CDP ${msg.error.code}: ${msg.error.message}`));
          } else {
            resolve(msg.result);
          }
        } else if (msg.method === "Runtime.consoleAPICalled") {
          const args = (msg.params?.args ?? []).map((a) => a.value ?? a.description ?? "").join(" ");
          this.consoleMessages.push(`[${msg.params?.type}] ${args}`);
        } else if (msg.method === "Runtime.exceptionThrown") {
          const desc =
            msg.params?.exceptionDetails?.exception?.description ??
            msg.params?.exceptionDetails?.text ??
            "unknown JS exception";
          this.pageErrors.push(desc);
        }
      } catch (_err) {}
    });
  }

  static connect(wsUrl, timeoutMs = 10000) {
    return new Promise((resolve, reject) => {
      const ws = new WebSocket(wsUrl);
      const timer = setTimeout(() => {
        try {
          ws.close();
        } catch (_err) {}
        reject(new Error(`Timed out connecting to Chrome CDP at ${wsUrl}`));
      }, timeoutMs);
      ws.addEventListener("open", () => {
        clearTimeout(timer);
        resolve(new CdpClient(ws));
      });
      ws.addEventListener("error", (err) => {
        clearTimeout(timer);
        reject(new Error(`Chrome CDP WebSocket error: ${err?.message || "connection failed"}`));
      });
    });
  }

  send(method, params = {}, timeoutMs = 12000) {
    return new Promise((resolve, reject) => {
      const id = this.nextId++;
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`CDP call '${method}' timed out`));
      }, timeoutMs);
      this.pending.set(id, {
        resolve: (res) => {
          clearTimeout(timer);
          resolve(res);
        },
        reject: (err) => {
          clearTimeout(timer);
          reject(err);
        },
      });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  async evalJson(expression) {
    const res = await this.send("Runtime.evaluate", {
      expression,
      returnByValue: true,
      awaitPromise: true,
    });
    if (res.exceptionDetails) {
      throw new Error(
        `Page eval exception: ${res.exceptionDetails.exception?.description ?? res.exceptionDetails.text}`
      );
    }
    return res.result?.value;
  }

  close() {
    try {
      this.ws.close();
    } catch (_err) {}
  }
}

function launchChrome({ url, smallWindow = false }) {
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), "sr2-chrome-game167-"));
  const args = [
    "--headless=new",
    "--disable-background-timer-throttling",
    "--disable-renderer-backgrounding",
    "--disable-backgrounding-occluded-windows",
    "--disable-background-networking",
    "--use-gl=angle",
    "--use-angle=swiftshader",
    "--enable-unsafe-swiftshader",
    "--ignore-gpu-blocklist",
    smallWindow ? "--window-size=480,320" : "--window-size=800,540",
    ...(smallWindow ? ["--force-device-scale-factor=0.5"] : []),
    "--no-first-run",
    "--no-default-browser-check",
    `--user-data-dir=${profileDir}`,
    "--remote-debugging-port=0",
    url,
  ];

  const child = spawn("google-chrome", args, {
    stdio: ["ignore", "pipe", "pipe"],
    detached: true,
  });

  let stderr = "";
  let cdpResolver = null;
  let cdpUrl = null;
  child.stderr.on("data", (chunk) => {
    const text = chunk.toString("utf8");
    stderr += text;
    if (!cdpUrl) {
      const m = stderr.match(/DevTools listening on (ws:\/\/127\.0\.0\.1:\d+\/devtools\/browser\/[^\s]+)/);
      if (m) {
        cdpUrl = m[1];
        if (cdpResolver) {
          const fn = cdpResolver;
          cdpResolver = null;
          fn(cdpUrl);
        }
      }
    }
  });

  const waitForCdpUrl = (timeoutMs = 15000) =>
    new Promise((resolve, reject) => {
      if (cdpUrl) {
        resolve(cdpUrl);
        return;
      }
      const timer = setTimeout(() => {
        cdpResolver = null;
        reject(new Error(`Chrome did not publish DevTools URL within ${timeoutMs} ms.\n${stderr.slice(0, 800)}`));
      }, timeoutMs);
      cdpResolver = (u) => {
        clearTimeout(timer);
        resolve(u);
      };
    });

  const cleanup = async () => {
    await stopChild(child, true);
    await sleep(150);
    try {
      fs.rmSync(profileDir, { recursive: true, force: true, maxRetries: 15, retryDelay: 150 });
    } catch (_err) {}
  };

  return {
    child,
    pid: child.pid,
    profileDir,
    getStderr: () => stderr,
    waitForCdpUrl,
    cleanup,
  };
}

function appendJsonlCommand(controlPath, cmd) {
  fs.appendFileSync(controlPath, `${JSON.stringify(cmd)}\n`, "utf8");
}

function readJsonlEvents(filePath) {
  if (!fs.existsSync(filePath)) return [];
  const raw = fs.readFileSync(filePath, "utf8");
  const events = [];
  for (const line of raw.split("\n")) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    try {
      events.push(JSON.parse(trimmed));
    } catch (_err) {
      // Ignore a partially flushed last line during live polling
    }
  }
  return events;
}

function latestHudFromEvents(events) {
  for (let i = events.length - 1; i >= 0; i -= 1) {
    if (events[i]?.kind === "hud" && events[i]?.snapshot) {
      return events[i].snapshot;
    }
  }
  return null;
}

function extractTickRecords(events) {
  return events.filter((e) => e?.kind === "tick" && e?.record).map((e) => e.record);
}

/**
 * Independent verifier of finalized post-replay tick versions across ALL shared
 * multi-player epochs from two real game clients' telemetry streams.
 *
 * Checks per shared epoch:
 *  - Non-empty confirmed overlap (`1..=minConfirmed` or `start..=minConfirmed`)
 *  - Zero tick gaps in finalized versions
 *  - 100% bit-exact parity on BOTH `state_hash` and `extended_state_hash`
 *  - Exact parity on `inputs_by_player` and `applied_orders`
 *  - Exact-once order delivery (`order_id` never duplicated on either peer and applied on the exact same tick)
 */
export function verifySharedEpochs(linuxEvents, webEvents) {
  const errors = [];
  const linuxTicks = extractTickRecords(linuxEvents);
  const webTicks = extractTickRecords(webEvents);

  const groupFinalByEpoch = (records) => {
    const byEpoch = new Map();
    for (const rec of records) {
      const epoch = Number(rec.epoch ?? 0);
      const tick = Number(rec.gameplay_tick ?? rec.tick ?? 0);
      if (epoch <= 0 || tick <= 0) continue;
      if (!byEpoch.has(epoch)) {
        byEpoch.set(epoch, {
          finalByTick: new Map(),
          maxConfirmed: 0,
          replayRecords: 0,
          playerCounts: new Set(),
        });
      }
      const bucket = byEpoch.get(epoch);
      if (rec.is_replay) bucket.replayRecords += 1;
      const players = rec.snapshot?.players ?? rec.players ?? [];
      if (Array.isArray(players)) bucket.playerCounts.add(players.length);
      // Later emission for the same (epoch, tick) supersedes earlier provisional/pre-replay versions.
      bucket.finalByTick.set(tick, rec);
      if (typeof rec.confirmed_tick === "number" && rec.confirmed_tick > bucket.maxConfirmed) {
        bucket.maxConfirmed = rec.confirmed_tick;
      }
    }
    return byEpoch;
  };

  const linuxByEpoch = groupFinalByEpoch(linuxTicks);
  const webByEpoch = groupFinalByEpoch(webTicks);

  // Also harvest confirmed ticks from HUD snapshots per epoch in case the last tick record preceded confirmation.
  for (const [events, byEpoch] of [
    [linuxEvents, linuxByEpoch],
    [webEvents, webByEpoch],
  ]) {
    for (const ev of events) {
      if (ev?.kind === "hud" && ev?.snapshot) {
        const ep = Number(ev.snapshot.session_epoch ?? 0);
        const conf = ev.snapshot.confirmed_tick;
        if (ep > 0 && typeof conf === "number" && byEpoch.has(ep)) {
          const b = byEpoch.get(ep);
          if (conf > b.maxConfirmed) b.maxConfirmed = conf;
        }
      }
    }
  }

  const sharedEpochs = [...linuxByEpoch.keys()]
    // A local solo session can reuse the number of the other peer's single-player epoch.
    .filter(ep => linuxByEpoch.get(ep).playerCounts.has(2) && webByEpoch.get(ep)?.playerCounts.has(2))
    .sort((a, b) => a - b);

  const epochSummaries = [];
  const allOrderApplications = { linux: new Map(), web: new Map() };
  let totalCheckedTicks = 0;
  let totalReplayRecords = 0;
  let minCubeDistance = Infinity;
  let maxContactTicksLinux = 0;
  let maxContactTicksWeb = 0;
  let moveTargetActivated = false;
  let moveTargetClearedAfterActive = false;

  for (const epoch of sharedEpochs) {
    const lBucket = linuxByEpoch.get(epoch);
    const wBucket = webByEpoch.get(epoch);
    totalReplayRecords += lBucket.replayRecords + wBucket.replayRecords;
    const lKeys = [...lBucket.finalByTick.keys()].sort((a, b) => a - b);
    const wKeys = [...wBucket.finalByTick.keys()].sort((a, b) => a - b);
    const baseTicks = [linuxEvents, webEvents].map(events =>
      events.find(e => e.kind === "epoch_transition" && e.record.to_epoch === epoch)?.record.activation_tick);
    if (baseTicks[0] !== baseTicks[1]) errors.push("Epoch " + epoch + ": inconsistent activation ticks");
    const startTick = baseTicks[0] == null ? Math.min(lKeys[0], wKeys[0]) : baseTicks[0] + 1;
    const endConfirmedTick = Math.min(lBucket.maxConfirmed, wBucket.maxConfirmed);

    if (endConfirmedTick < startTick) {
      errors.push("Epoch " + epoch + ": no confirmed overlap");
      epochSummaries.push({
        epoch,
        startTick,
        endConfirmedTick,
        checkedTicks: 0,
        replayRecords: lBucket.replayRecords + wBucket.replayRecords,
        multiPlayer: lBucket.playerCounts.has(2) && wBucket.playerCounts.has(2),
        firstDiff: null,
      });
      continue;
    }

    let checked = 0;
    let firstDiff = null;
    let seenTargetInEpoch = false;

    for (let t = startTick; t <= endConfirmedTick; t += 1) {
      const lr = lBucket.finalByTick.get(t);
      const wr = wBucket.finalByTick.get(t);
      if (!lr || !wr) {
        const diff = {
          epoch,
          tick: t,
          reason: !lr ? "missing_linux_tick" : "missing_web_tick",
        };
        if (!firstDiff) firstDiff = diff;
        errors.push(`Epoch ${epoch} tick ${t}: gap (${diff.reason})`);
        continue;
      }

      maxContactTicksLinux = Math.max(maxContactTicksLinux, lr.unit_contact_ticks ?? 0);
      maxContactTicksWeb = Math.max(maxContactTicksWeb, wr.unit_contact_ticks ?? 0);
      checked += 1;
      totalCheckedTicks += 1;

      // Track distance between 2 cubes for collision verification
      const lrPlayers = lr.snapshot?.players ?? lr.players ?? [];
      if (Array.isArray(lrPlayers) && lrPlayers.length >= 2) {
        const p0 = lrPlayers[0].position;
        const p1 = lrPlayers[1].position;
        const dx = p0[0] - p1[0];
        const dz = p0[2] - p1[2];
        const dist = Math.hypot(dx, dz);
        if (dist < minCubeDistance) minCubeDistance = dist;

        const anyTarget = lrPlayers.some((p) => p.move_target !== null && p.move_target !== undefined);
        if (anyTarget) {
          seenTargetInEpoch = true;
          moveTargetActivated = true;
        } else if (seenTargetInEpoch) {
          moveTargetClearedAfterActive = true;
        }
      }

      // Check state_hash and extended_state_hash parity
      if (!lr.state_hash || !lr.extended_state_hash ||
          lr.state_hash !== wr.state_hash || lr.extended_state_hash !== wr.extended_state_hash) {
        const diff = {
          epoch,
          tick: t,
          reason: "hash_mismatch",
          linux_state_hash: lr.state_hash,
          web_state_hash: wr.state_hash,
          linux_extended_hash: lr.extended_state_hash,
          web_extended_hash: wr.extended_state_hash,
        };
        if (!firstDiff) firstDiff = diff;
        errors.push(`Epoch ${epoch} tick ${t}: hash mismatch`);
      }

      // Check inputs_by_player parity
      const lInputs = JSON.stringify(lr.inputs_by_player ?? []);
      const wInputs = JSON.stringify(wr.inputs_by_player ?? []);
      if (lInputs !== wInputs) {
        const diff = {
          epoch,
          tick: t,
          reason: "inputs_mismatch",
          linux_inputs: lr.inputs_by_player,
          web_inputs: wr.inputs_by_player,
        };
        if (!firstDiff) firstDiff = diff;
        errors.push(`Epoch ${epoch} tick ${t}: inputs_by_player mismatch`);
      }

      // Check applied_orders parity & exact-once per peer
      const lOrders = lr.applied_orders ?? [];
      const wOrders = wr.applied_orders ?? [];
      if (JSON.stringify(lOrders) !== JSON.stringify(wOrders)) {
        const diff = {
          epoch,
          tick: t,
          reason: "applied_orders_mismatch",
          linux_orders: lOrders,
          web_orders: wOrders,
        };
        if (!firstDiff) firstDiff = diff;
        errors.push(`Epoch ${epoch} tick ${t}: applied_orders mismatch`);
      }

      for (const ord of lOrders) {
        const pid = String(ord.player ?? ord.player_id ?? "");
        const key = `${epoch}:${pid}:${ord.order_id}`;
        if (allOrderApplications.linux.has(key)) {
          errors.push(`Duplicate OrderApplied on Linux for ${key} at tick ${t}`);
        } else {
          allOrderApplications.linux.set(key, t);
        }
      }
      for (const ord of wOrders) {
        const pid = String(ord.player ?? ord.player_id ?? "");
        const key = `${epoch}:${pid}:${ord.order_id}`;
        if (allOrderApplications.web.has(key)) {
          errors.push(`Duplicate OrderApplied on Web for ${key} at tick ${t}`);
        } else {
          allOrderApplications.web.set(key, t);
        }
      }
    }

    epochSummaries.push({
      epoch,
      startTick,
      endConfirmedTick,
      checkedTicks: checked,
      replayRecords: lBucket.replayRecords + wBucket.replayRecords,
      multiPlayer: lBucket.playerCounts.has(2) && wBucket.playerCounts.has(2),
      firstDiff,
    });
  }

  // Verify exact order-id set agreement across both peers
  for (const [key, lTick] of allOrderApplications.linux.entries()) {
    if (allOrderApplications.web.get(key) !== lTick) {
      errors.push(
        `Order ${key} applied on Linux tick ${lTick} vs Web tick ${allOrderApplications.web.get(key)}`
      );
    }
  }
  for (const [key, wTick] of allOrderApplications.web.entries()) {
    if (!allOrderApplications.linux.has(key)) {
      errors.push(`Order ${key} applied on Web tick ${wTick} but missing on Linux`);
    }
  }

  const confirmedMultiPlayerEpochs = epochSummaries.filter((e) => e.multiPlayer && e.checkedTicks > 0);
  if (confirmedMultiPlayerEpochs.length === 0) {
    errors.push("No shared 2-player epoch had confirmed ticks to verify");
  }

  return {
    ok: errors.length === 0,
    errors,
    sharedEpochs,
    epochSummaries,
    confirmedMultiPlayerEpochsCount: confirmedMultiPlayerEpochs.length,
    totalCheckedTicks,
    totalReplayRecords,
    uniqueOrdersApplied: allOrderApplications.linux.size,
    minCubeDistance: Number.isFinite(minCubeDistance) ? minCubeDistance : null,
    maxContactTicksLinux,
    maxContactTicksWeb,
    moveTargetActivated,
    moveTargetClearedAfterActive,
  };
}

function runSelfTest() {
  const mkTick = (epoch, tick, hash, extHash, orders = [], isReplay = false) => ({
    kind: "tick",
    record: {
      epoch,
      tick,
      confirmed_tick: tick,
      is_replay: isReplay,
      state_hash: hash,
      extended_state_hash: extHash,
      inputs_by_player: [],
      applied_orders: orders,
      players: [
        { id: "1", slot: 0, position: [0, 0.5, 0], move_target: tick === 2 ? [4, -3] : null },
        { id: "2", slot: 1, position: [1.9, 0.5, 0], move_target: null },
      ],
    },
  });

  // 1. Valid post-replay match across two epochs
  const goodLinux = [
    mkTick(2, 1, "h1", "e1"),
    mkTick(2, 2, "h2-provisional", "e2-provisional"),
    mkTick(2, 2, "h2-final", "e2-final", [{ player_id: "1", order_id: 1 }], true),
    mkTick(2, 3, "h3", "e3"),
    mkTick(4, 1, "h41", "e41"),
  ];
  const goodWeb = [
    mkTick(2, 1, "h1", "e1"),
    mkTick(2, 2, "h2-final", "e2-final", [{ player_id: "1", order_id: 1 }], false),
    mkTick(2, 3, "h3", "e3"),
    mkTick(4, 1, "h41", "e41"),
  ];
  const rGood = verifySharedEpochs(goodLinux, goodWeb);
  assert.equal(rGood.ok, true, `Expected self-test PASS, got: ${rGood.errors.join("; ")}`);
  assert.equal(rGood.confirmedMultiPlayerEpochsCount, 2);
  assert.equal(rGood.totalCheckedTicks, 4);
  assert.equal(rGood.uniqueOrdersApplied, 1);
  assert.equal(rGood.moveTargetActivated, true);
  assert.equal(rGood.moveTargetClearedAfterActive, true);

  // 2. Hash mismatch must FAIL
  const badHashWeb = [...goodWeb];
  badHashWeb[2] = mkTick(2, 3, "h3-WRONG", "e3");
  const rBadHash = verifySharedEpochs(goodLinux, badHashWeb);
  assert.equal(rBadHash.ok, false, "Expected hash mismatch to FAIL");

  // 3. Gap must FAIL
  const gapWeb = goodWeb.filter((e) => !(e.record.epoch === 2 && e.record.tick === 2));
  const rGap = verifySharedEpochs(goodLinux, gapWeb);
  assert.equal(rGap.ok, false, "Expected tick gap to FAIL");

  // 4. Duplicate OrderApplied must FAIL
  const dupOrderLinux = [
    mkTick(2, 1, "h1", "e1", [{ player_id: "1", order_id: 7 }]),
    mkTick(2, 2, "h2", "e2", [{ player_id: "1", order_id: 7 }]),
  ];
  const dupOrderWeb = [
    mkTick(2, 1, "h1", "e1", [{ player_id: "1", order_id: 7 }]),
    mkTick(2, 2, "h2", "e2", [{ player_id: "1", order_id: 7 }]),
  ];
  const rDup = verifySharedEpochs(dupOrderLinux, dupOrderWeb);
  assert.equal(rDup.ok, false, "Expected duplicate OrderApplied to FAIL");

  const soloA = mkTick(3, 1, "solo-a", "ext-a");
  const soloB = mkTick(3, 55, "solo-b", "ext-b");
  soloA.record.players.pop();
  soloB.record.players.shift();
  assert.deepEqual(verifySharedEpochs([...goodLinux, soloA], [...goodWeb, soloB]).sharedEpochs, [2, 4]);
  const speculative = mkTick(2, 2, "predicted", "predicted");
  speculative.record.unit_contact_ticks = 1;
  const replay = verifySharedEpochs([speculative, ...goodLinux], [speculative, ...goodWeb]);
  assert.equal(replay.maxContactTicksLinux, 0);
  assert.equal(replay.maxContactTicksWeb, 0);
  const missingFirst = goodWeb.slice(1);
  assert.equal(verifySharedEpochs(goodLinux, missingFirst).ok, false);
  const missingExt = mkTick(2, 1, "same", "");
  assert.equal(verifySharedEpochs([missingExt], [missingExt]).ok, false);
  console.log("test-game-web-linux --self-test: PASS (8/8 verifier checks passed)");
}

async function waitForCondition(label, timeoutMs, fn, intervalMs = 100) {
  const deadline = Date.now() + timeoutMs;
  let lastErr = null;
  while (Date.now() < deadline) {
    try {
      const val = await fn();
      if (val) return val;
    } catch (err) {
      lastErr = err;
    }
    await sleep(intervalMs);
  }
  throw new Error(
    `Timed out waiting for '${label}' after ${timeoutMs}ms${lastErr ? ` (last error: ${lastErr.message})` : ""}`
  );
}

// A three-player room can survive a crash by majority. The second close (2 -> 1)
// therefore matters: without an explicit Leaving, the survivor must fail closed.
async function verifyWindowClose({
  runDir, linuxEnv, desktopArgs, linuxChild, linuxTelemetryPath, webEvents, drainWebTelemetry, initialSharedEpoch,
}) {
  const closeBin = path.join(runDir, "close-x11-window");
  const build = spawnSync("clang", [path.join(repoRoot, "scripts/close-x11-window.c"), "-lX11", "-o", closeBin]);
  if (build.error) throw build.error;
  assert.equal(build.status, 0, build.stderr.toString());

  const secondPath = path.join(runDir, "linux2_telemetry.jsonl");
  const secondArgs = [...desktopArgs];
  secondArgs[secondArgs.indexOf("--telemetry-jsonl") + 1] = secondPath;
  secondArgs[secondArgs.indexOf("--control-jsonl") + 1] = path.join(runDir, "linux2_control.jsonl");
  const second = spawn(desktopBin, secondArgs, { env: linuxEnv, stdio: ["ignore", "ignore", "pipe"] });
  second.stderr.on("data", c => fs.appendFileSync(path.join(runDir, "linux2_stderr.log"), c));
  const natives = [
    { child: linuxChild, file: linuxTelemetryPath },
    { child: second, file: secondPath },
  ];
  const stages = [];
  let previousEpoch = initialSharedEpoch;
  try {
    while (true) {
      const count = natives.length + 1;
      const deadline = Date.now() + 60000;
      let stage;
      do {
        await sleep(150);
        await drainWebTelemetry();
        for (const { child } of natives) {
          assert(child.exitCode === null && !child.signalCode, "Linux client exited before window close");
        }
        const logs = [webEvents, ...natives.map(n => readJsonlEvents(n.file))];
        const hud = logs.map(latestHudFromEvents);
        for (const h of hud) assert(h?.net_state !== "error", h?.net_error ?? "network error");
        const epoch = hud[0]?.session_epoch;
        if (!(epoch > previousEpoch) || !hud.every(h => h?.net_state === "connected" &&
            h.session_epoch === epoch && h.peer_count === count - 1 && h.body_count === count &&
            h.host_player_id_str === hud[0].host_player_id_str && h.local_player_id_str)) continue;
        const ids = hud.map(h => h.local_player_id_str);
        assert.equal(new Set(ids).size, count);
        assert(ids.includes(hud[0].host_player_id_str));

        // Compare final versions of the same confirmed ticks after each roster change.
        const confirmed = Math.min(...hud.map(h => h.confirmed_tick ?? 0));
        const maps = logs.map(events => new Map(extractTickRecords(events)
          .filter(r => r.epoch === epoch && r.gameplay_tick <= confirmed)
          .map(r => [r.gameplay_tick, r])));
        const common = [...maps[0].keys()].filter(t => maps.every(m => m.has(t)));
        if (common.length < 5) continue;
        const previous = stages.at(-1);
        const reason = !previous ? "late_join" :
          previous.closed === previous.host ? "host_migration" : "graceful_leave";
        if (previous) {
          assert.deepEqual(ids, previous.ids.filter(id => id !== previous.closed));
        }
        for (const events of logs) {
          const transition = events.find(e => e.kind === "epoch_transition" && e.record.to_epoch === epoch);
          assert.equal(transition?.record.reason, reason, "Unexpected roster transition");
        }
        for (const tick of common) {
          const first = maps[0].get(tick);
          assert(first.state_hash && first.extended_state_hash);
          for (const map of maps.slice(1)) {
            assert.equal(map.get(tick).state_hash, first.state_hash);
            assert.equal(map.get(tick).extended_state_hash, first.extended_state_hash);
          }
        }
        stage = { epoch, reason, ids, host: hud[0].host_player_id_str, commonConfirmedTicks: common.length };
      } while (!stage && Date.now() < deadline);
      assert(stage, "Timed out waiting for " + count + " connected players with progressing confirmed ticks");
      stages.push(stage);
      if (!natives.length) break;
      previousEpoch = stage.epoch;
      // Exercise migration first whenever a native peer owns the room.
      const index = Math.max(0, stage.ids.indexOf(stage.host) - 1);
      stage.closed = stage.ids[index + 1];
      const { child } = natives[index];
      const close = spawnSync(closeBin, [linuxEnv.DISPLAY, String(child.pid)]);
      assert.equal(close.status, 0, close.stderr.toString());
      await waitForCondition("WM_DELETE_WINDOW exit", 10000,
        () => child.exitCode !== null || child.signalCode);
      assert.equal(child.exitCode, 0, "Window must close normally");
      natives.splice(index, 1);
    }
    const report = { scenario: "window-close", stages, artifactsDir: runDir };
    fs.writeFileSync(path.join(runDir, "report.json"), JSON.stringify(report, null, 2));
    console.log(JSON.stringify(report, null, 2));
  } finally {
    await stopChild(second);
  }
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.selfTest) {
    runSelfTest();
    return;
  }

  for (const [label, p] of [
    ["sr2-signaling", signalingBin],
    ["sr2-app-desktop", desktopBin],
  ]) {
    if (!fs.existsSync(p)) {
      throw new Error(`Missing binary ${label} at ${p}. Build it first.`);
    }
  }

  // Negative check #1: incompatible CLI config must fail fast without launching window or silent fallback.
  const negCli = spawnSync(desktopBin, ["--provider", "lightyear", "--sync", "state-sync"], {
    encoding: "utf8",
    timeout: 8000,
  });
  assert.notEqual(
    negCli.status,
    0,
    `Expected incompatible CLI (--provider lightyear --sync state-sync) to exit non-zero, got ${negCli.status}`
  );
  assert.match(
    negCli.stderr,
    /state-sync|incompatible|Invalid client network configuration/i,
    `Expected explicit error message on stderr, got: ${negCli.stderr}`
  );

  ensureWebDistBuilt(opts.rebuildWeb);

  const runId = `kp167-${Math.floor(Date.now() / 1000)}-${process.pid}`;
  const runDir = path.join(opts.artifactsRoot, runId);
  fs.mkdirSync(runDir, { recursive: true });

  const linuxTelemetryPath = path.join(runDir, "linux_telemetry.jsonl");
  const linuxControlPath = path.join(runDir, "linux_control.jsonl");
  const webTelemetryPath = path.join(runDir, "web_telemetry.jsonl");
  const linuxStdoutPath = path.join(runDir, "linux_stdout.log");
  const linuxStderrPath = path.join(runDir, "linux_stderr.log");
  const webFramePath = path.join(runDir, "web_frame.png");
  fs.writeFileSync(linuxControlPath, "", "utf8");

  let xvfb = null;
  let signaling = null;
  let webServer = null;
  let linuxChild = null;
  let linuxStderr = "";
  let linuxStdout = "";
  let chrome = null;
  let browserCdp = null;
  let pageCdp = null;

  const webEvents = [];
  let webTelemetryDropped = 0;

  const drainWebTelemetry = async () => {
    if (!pageCdp) return;
    try {
      const batch = await pageCdp.evalJson(
        `window.__SR2_DEBUG__ ? window.__SR2_DEBUG__.drainTelemetry() : { events: [], dropped: 0 }`
      );
      if (batch && Array.isArray(batch.events)) {
        for (const ev of batch.events) {
          webEvents.push(ev);
        }
        webTelemetryDropped += Number(batch.dropped ?? 0);
      }
    } catch (_err) {}
  };

  try {
    xvfb = await startIsolatedXvfb();
    signaling = await spawnSignalingServer();
    webServer = await startStaticDistServer(webDistDir);

    const roomId = `kp167-room-${process.pid}`;
    const webUrl =
      `http://127.0.0.1:${webServer.port}/?room=${encodeURIComponent(roomId)}` +
      `&signaling=${encodeURIComponent(signaling.url)}` +
      `&seed=${opts.seed}&telemetry=1&shadows=0&msaa=0`;

    const desktopArgs = [
      "-vk", "--no-shadows", "--no-msaa", "--room", roomId, "--signaling", signaling.url,
      "--room-seed", String(opts.seed), "--telemetry-jsonl", linuxTelemetryPath, "--control-jsonl", linuxControlPath,
    ];
    fs.writeFileSync(path.join(runDir, "launch.json"), JSON.stringify({
      argv: process.argv.slice(1), url: webUrl, roomId, seed: opts.seed, desktop: [desktopBin, ...desktopArgs],
    }, null, 2));
    // 1. Launch real native Linux graphical client in isolated Xvfb (software Vulkan)
    const linuxEnv = {
      ...process.env,
      DISPLAY: xvfb.display,
      XDG_SESSION_TYPE: "x11",
      LIBGL_ALWAYS_SOFTWARE: "1",
      GALLIUM_DRIVER: "llvmpipe",
      RUST_LOG: "info,wgpu=warn,naga=warn",
    };
    delete linuxEnv.WAYLAND_DISPLAY;
    delete linuxEnv.WAYLAND_SOCKET;
    linuxEnv.LP_NUM_THREADS = opts.windowClose ? "1" : "2";
    // Three graphical clients share software rendering on the test machine.
    if (opts.windowClose) linuxEnv.WINIT_X11_SCALE_FACTOR = "0.5";
    if (!linuxEnv.VK_DRIVER_FILES && process.env.SR2_TEST_VK_ICD) {
      linuxEnv.VK_DRIVER_FILES = process.env.SR2_TEST_VK_ICD;
    }

    linuxChild = spawn(desktopBin, desktopArgs, {
      env: linuxEnv,
      stdio: ["ignore", "pipe", "pipe"],
    });

    linuxChild.stdout.on("data", (c) => {
      linuxStdout += c.toString("utf8");
    });
    linuxChild.stderr.on("data", (c) => {
      linuxStderr += c.toString("utf8");
    });

    // Wait for Linux client to render visible frames and bootstrap Epoch 1 in open dynamic room
    const linuxBootHud = await waitForCondition(
      "Linux client visible frames + Epoch 1 connected",
      30000,
      () => {
        if (linuxChild.exitCode !== null) {
          throw new Error(`sr2-app-desktop exited early (code=${linuxChild.exitCode}):\n${linuxStderr.slice(-1200)}`);
        }
        const evs = readJsonlEvents(linuxTelemetryPath);
        const hud = latestHudFromEvents(evs);
        if (
          hud &&
          hud.frame_count >= 5 &&
          hud.ttff_ms !== null &&
          hud.net_state === "connected" &&
          hud.session_epoch >= 1
        ) {
          return hud;
        }
        return null;
      },
      150
    );

    assert.equal(linuxBootHud.net_provider, "lightyear");
    assert.equal(linuxBootHud.net_sync_mode, "rollback");
    assert.equal(linuxBootHud.tick_rate_hz, 30);
    assert.equal(linuxBootHud.input_delay_ticks, 1);
    assert.equal(linuxBootHud.prediction_window_ticks, 8);
    assert.equal(linuxBootHud.history_window_ticks, 32);

    // 2. Launch real Chrome loading real apps/game-client HTML + WASM with sandbox intact
    chrome = launchChrome({ url: webUrl, smallWindow: opts.windowClose });
    const browserWs = await chrome.waitForCdpUrl(15000);
    browserCdp = await CdpClient.connect(browserWs, 10000);

    const pageTarget = await waitForCondition(
      "Chrome game page CDP target",
      15000,
      async () => {
        const { targetInfos } = await browserCdp.send("Target.getTargets");
        return targetInfos.find((t) => t.type === "page" && t.url.includes("127.0.0.1")) ?? null;
      },
      150
    );

    const browserPortMatch = browserWs.match(/ws:\/\/127\.0\.0\.1:(\d+)\//);
    const pageWsUrl = `ws://127.0.0.1:${browserPortMatch[1]}/devtools/page/${pageTarget.targetId}`;
    pageCdp = await CdpClient.connect(pageWsUrl, 10000);
    await pageCdp.send("Runtime.enable");
    await pageCdp.send("Page.enable");

    // Wait for BOTH Web and Linux to render visible frames and converge into shared 2-player Epoch >= 2
    const joinedState = await waitForCondition(
      "Web + Linux dynamic 2-player connected room",
      65000,
      async () => {
        await drainWebTelemetry();
        const bootErr = await pageCdp.evalJson(
          `document.querySelector('.boot-error-backdrop')?.textContent ?? null`
        );
        if (bootErr) {
          throw new Error(`Web client boot error: ${bootErr}`);
        }
        const webHud = await pageCdp.evalJson(
          `window.__SR2_DEBUG__ ? window.__SR2_DEBUG__.getSnapshot() : null`
        );
        if (webHud) {
          const sample = [Date.now(), webHud.frame_count, webHud.session_epoch,
            webHud.net_state, webHud.peer_count, webHud.calculated_tick];
          fs.appendFileSync(path.join(runDir, "join.jsonl"), JSON.stringify(sample) + "\n");
        }
        const linuxEvs = readJsonlEvents(linuxTelemetryPath);
        const linuxHud = latestHudFromEvents(linuxEvs);
        if (
          webHud &&
          linuxHud &&
          webHud.frame_count >= 5 &&
          webHud.ttff_ms !== null &&
          webHud.net_state === "connected" &&
          webHud.peer_count === 1 &&
          linuxHud.net_state === "connected" &&
          linuxHud.peer_count === 1 &&
          webHud.session_epoch >= 2 &&
          webHud.session_epoch === linuxHud.session_epoch &&
          typeof webHud.confirmed_tick === "number" &&
          webHud.confirmed_tick >= 5 &&
          typeof linuxHud.confirmed_tick === "number" &&
          linuxHud.confirmed_tick >= 5
        ) {
          return { webHud, linuxHud };
        }
        return null;
      },
      150
    );

    const initialSharedEpoch = joinedState.webHud.session_epoch;
    assert.equal(joinedState.webHud.net_provider, "lightyear");
    assert.equal(joinedState.webHud.net_sync_mode, "rollback");
    assert.equal(joinedState.webHud.tick_rate_hz, 30);
    assert.equal(joinedState.webHud.input_delay_ticks, 1);
    assert.equal(joinedState.webHud.prediction_window_ticks, 8);
    assert.equal(joinedState.webHud.history_window_ticks, 32);
    assert.notEqual(
      joinedState.webHud.local_player_id_str,
      joinedState.linuxHud.local_player_id_str,
      "Web and Linux must have distinct PlayerIds"
    );
    assert.equal(
      joinedState.webHud.host_player_id_str,
      joinedState.linuxHud.host_player_id_str,
      "Web and Linux must agree on room host"
    );

    if (opts.windowClose) {
      await verifyWindowClose({
        runDir, linuxEnv, desktopArgs, linuxChild, linuxTelemetryPath, webEvents, drainWebTelemetry, initialSharedEpoch,
      });
      assert.equal(webTelemetryDropped, 0, "Web telemetry overflow");
      return;
    }

    // Verify visible WebGL canvas dimensions + capture screenshot proving rendered frame
    const canvasInfo = await pageCdp.evalJson(`(() => {
      const c = document.getElementById('game-canvas');
      if (!c) return null;
      const r = c.getBoundingClientRect();
      return { width: c.width, height: c.height, cssW: r.width, cssH: r.height };
    })()`);
    assert.ok(canvasInfo && canvasInfo.width > 0 && canvasInfo.height > 0, "Web canvas must have non-zero size");

    const shot = await pageCdp.send("Page.captureScreenshot", { format: "png" });
    const pngBytes = Buffer.from(shot.data, "base64");
    fs.writeFileSync(webFramePath, pngBytes);
    assert.ok(pngBytes.length > 5000, `Expected real rendered PNG frame, got only ${pngBytes.length} bytes`);

    // 3. Drive BOTH cubes directly toward each other for real movement + Avian physical collision
    await drainWebTelemetry();
    const latestEpochTicks = extractTickRecords(webEvents).filter((r) => r.epoch === initialSharedEpoch);
    const lastTickRec = latestEpochTicks[latestEpochTicks.length - 1];
    const lastPlayers = lastTickRec?.snapshot?.players ?? lastTickRec?.players ?? [];
    assert.ok(lastTickRec && lastPlayers.length === 2, "Expected 2 players in tick record");

    const matchPlayer = (players, idStr) => {
      // HUD IDs and input map keys are exact decimal strings. Reject ambiguous
      // snapshots if two JSON numbers coincide after conversion to binary64.
      const matches = players.filter(p => String(p.id) === idStr || p.id === Number(idStr));
      assert.equal(matches.length, 1, "Ambiguous or absent player " + idStr);
      return matches[0];
    };

    const webId = joinedState.webHud.local_player_id_str;
    const linuxId = joinedState.linuxHud.local_player_id_str;

    // Focus canvas so Chrome keyboard events reach Bevy ButtonInput<KeyCode>
    await pageCdp.send("Input.dispatchMouseEvent", {
      type: "mousePressed",
      x: 420,
      y: 260,
      button: "right",
      clickCount: 1,
    });
    await pageCdp.send("Input.dispatchMouseEvent", {
      type: "mouseReleased",
      x: 420,
      y: 260,
      button: "right",
      clickCount: 1,
    });

    const activeWebKeys = new Map();
    const setWebKey = async (keyDef, pressed) => {
      const cur = activeWebKeys.get(keyDef.code) === true;
      if (cur === pressed) return;
      activeWebKeys.set(keyDef.code, pressed);
      await pageCdp.send("Input.dispatchKeyEvent", {
        type: pressed ? "rawKeyDown" : "keyUp",
        key: keyDef.key,
        code: keyDef.code,
        windowsVirtualKeyCode: keyDef.vk,
      });
    };
    const KEY_W = { key: "w", code: "KeyW", vk: 87 };
    const KEY_S = { key: "s", code: "KeyS", vk: 83 };
    const KEY_A = { key: "a", code: "KeyA", vk: 65 };
    const KEY_D = { key: "d", code: "KeyD", vk: 68 };

    // Dynamically steer both cubes toward each other in XZ until real Avian physical collision occurs!
    const contactObserved = await waitForCondition(
      "Avian 3D cube collision between Web and Linux",
      35000,
      async () => {
        await drainWebTelemetry();
        const recs = extractTickRecords(webEvents).filter((r) => r.epoch === initialSharedEpoch);
        if (recs.length === 0) return null;
        // An apparent contact can disappear during replay. Wait for Avian on BOTH
        // final, confirmed timelines before releasing movement keys.
        const linux = readJsonlEvents(linuxTelemetryPath);
        const confirmed = Math.min(latestHudFromEvents(linux)?.confirmed_tick ?? 0,
          latestHudFromEvents(webEvents)?.confirmed_tick ?? 0);
        const remote = new Map(extractTickRecords(linux).filter(r => r.epoch === initialSharedEpoch)
          .map(r => [r.gameplay_tick, r]));
        for (const [tick, rec] of new Map(recs.map(r => [r.gameplay_tick, r]))) {
          if (tick > confirmed || !(rec.unit_contact_ticks > 0) ||
              remote.get(tick)?.unit_contact_ticks !== rec.unit_contact_ticks) continue;
          const [a, b] = rec.snapshot.players;
          const dist = Math.hypot(a.position[0] - b.position[0], a.position[2] - b.position[2]);
          if (dist < 2.2) return { tick, dist, unit_contact_ticks: rec.unit_contact_ticks };
        }
        const curPlayers = recs[recs.length - 1].snapshot?.players ?? recs[recs.length - 1].players ?? [];
        if (curPlayers.length === 2) {
          const wp = matchPlayer(curPlayers, webId);
          const lp = matchPlayer(curPlayers, linuxId);
          const dx = lp.position[0] - wp.position[0];
          const dz = lp.position[2] - wp.position[2];
          // Strategic world_relative: strafe +1 = +X (D), forward +1 = -Z (W)
          const webStrafe = Math.abs(dx) > 0.35 ? Math.sign(dx) : 0;
          const webForward = Math.abs(dz) > 0.35 ? -Math.sign(dz) : 0;
          await setWebKey(KEY_D, webStrafe > 0);
          await setWebKey(KEY_A, webStrafe < 0);
          await setWebKey(KEY_W, webForward > 0);
          await setWebKey(KEY_S, webForward < 0);
          appendJsonlCommand(linuxControlPath, {
            type: "set_input_override",
            input: {
              forward: -webForward,
              strafe: -webStrafe,
              turn: 0,
              world_relative: true,
            },
          });
        }
        return null;
      },
      120
    );

    // Hold slightly longer during contact so Avian contact ticks definitely accumulate, then release both
    await sleep(300);
    await setWebKey(KEY_W, false);
    await setWebKey(KEY_S, false);
    await setWebKey(KEY_A, false);
    await setWebKey(KEY_D, false);
    appendJsonlCommand(linuxControlPath, { type: "set_input_override", input: null });
    await sleep(400);

    // Sample the presented scene outside the left HUD. A captured, changed frame
    // provides an upper bound, including CDP screenshot and scheduling overhead.
    // The stationary sky/floor region changes when switching camera.
    const captureScene = async () => {
      const clip = { x: Math.floor(canvasInfo.cssW * 0.70), y: 40,
        width: Math.floor(canvasInfo.cssW * 0.25), height: 65, scale: 1 };
      return (await pageCdp.send("Page.captureScreenshot", { format: "png", clip })).data;
    };
    const baseline = await captureScene();
    const cameraInputAt = performance.now();
    // 4. Local-only Space camera toggle on Chrome (must NOT change Linux camera or sim)
    await pageCdp.send("Input.dispatchKeyEvent", {
      type: "rawKeyDown",
      key: " ",
      code: "Space",
      windowsVirtualKeyCode: 32,
    });
    await pageCdp.send("Input.dispatchKeyEvent", {
      type: "keyUp",
      key: " ",
      code: "Space",
      windowsVirtualKeyCode: 32,
    });
    const visibleCameraMs = await waitForCondition("Changed camera pixels", 8000, async () => {
      const pixels = await captureScene();
      if (pixels === baseline) return null;
      const latency = performance.now() - cameraInputAt;
      fs.writeFileSync(path.join(runDir, "camera-before.png"), Buffer.from(baseline, "base64"));
      fs.writeFileSync(path.join(runDir, "camera-after.png"), Buffer.from(pixels, "base64"));
      return latency;
    }, 15);
    await waitForCondition(
      "Chrome Space toggle -> first_person",
      8000,
      async () => {
        const snap = await pageCdp.evalJson(`window.__SR2_DEBUG__.getSnapshot()`);
        return snap?.camera_mode === "first_person" ? snap : null;
      },
      100
    );

    const linuxCamDuringFirstPerson = latestHudFromEvents(readJsonlEvents(linuxTelemetryPath))?.camera_mode;
    assert.equal(
      linuxCamDuringFirstPerson,
      "strategic",
      "Space camera toggle on Chrome must stay local-only and never affect Linux"
    );

    // Toggle back to Strategic via Space
    await pageCdp.send("Input.dispatchKeyEvent", {
      type: "rawKeyDown",
      key: " ",
      code: "Space",
      windowsVirtualKeyCode: 32,
    });
    await pageCdp.send("Input.dispatchKeyEvent", {
      type: "keyUp",
      key: " ",
      code: "Space",
      windowsVirtualKeyCode: 32,
    });
    await waitForCondition(
      "Chrome Space toggle -> strategic",
      8000,
      async () => {
        const snap = await pageCdp.evalJson(`window.__SR2_DEBUG__.getSnapshot()`);
        return snap?.camera_mode === "strategic" ? snap : null;
      },
      100
    );

    // 5. Issue RTS MoveTo order from Chrome, verify exact-once OrderApplied on both, then cancel with WASD
    const ordersBeforeWeb = (await pageCdp.evalJson(`window.__SR2_DEBUG__.getSnapshot()`))?.orders_applied_count ?? 0;
    const ordersBeforeLinux = latestHudFromEvents(readJsonlEvents(linuxTelemetryPath))?.orders_applied_count ?? 0;

    await pageCdp.evalJson(
      `window.__SR2_DEBUG__.sendCommand({ type: "issue_move_order", target: [5.5, -4.5] })`
    );

    await waitForCondition(
      "RTS MoveTo applied exact-once on both Web and Linux",
      15000,
      async () => {
        await drainWebTelemetry();
        const wSnap = await pageCdp.evalJson(`window.__SR2_DEBUG__.getSnapshot()`);
        const lSnap = latestHudFromEvents(readJsonlEvents(linuxTelemetryPath));
        if (
          wSnap &&
          lSnap &&
          wSnap.orders_applied_count === ordersBeforeWeb + 1 &&
          lSnap.orders_applied_count === ordersBeforeLinux + 1
        ) {
          return { wSnap, lSnap };
        }
        return null;
      },
      100
    );

    // Hold W until both clients confirm a tick with this player's manual input and
    // cleared target. Predicted poses and wall-clock sleeps are insufficient evidence.
    const order = webEvents.find(e => e.kind === "order_applied" && e.player_id === webId);
    assert.ok(order, "Missing confirmed Web OrderApplied");
    await setWebKey(KEY_W, true);
    const cancelTick = await waitForCondition("Manual cancellation confirmed by both peers", 18000, async () => {
      await drainWebTelemetry();
      const linux = readJsonlEvents(linuxTelemetryPath);
      const confirmed = Math.min(latestHudFromEvents(linux)?.confirmed_tick ?? 0,
        latestHudFromEvents(webEvents)?.confirmed_tick ?? 0);
      const records = events => new Map(extractTickRecords(events)
        .filter(r => r.epoch === initialSharedEpoch && r.gameplay_tick > order.tick && r.gameplay_tick <= confirmed)
        .map(r => [r.gameplay_tick, r]));
      const local = records(webEvents), remote = records(linux);
      const cancelled = r => r?.inputs_by_player?.[webId]?.held?.forward === 1 &&
        matchPlayer(r.snapshot.players, webId).move_target === null;
      for (const [tick, rec] of local) if (cancelled(rec) && cancelled(remote.get(tick))) return tick;
    });
    await setWebKey(KEY_W, false);
    await drainWebTelemetry();

    // 6. Leave to Solo on Linux, verify independent Solo progress, then Rejoin same room!
    appendJsonlCommand(linuxControlPath, { type: "leave_room" });
    const soloHud1 = await waitForCondition(
      "Linux transitions to Solo after leave_room",
      8000,
      () => {
        const hud = latestHudFromEvents(readJsonlEvents(linuxTelemetryPath));
        return hud && hud.net_state === "solo" && hud.peer_count === 0 ? hud : null;
      },
      100
    );

    await waitForCondition(
      "Linux advances ticks in offline Solo",
      15000,
      () => {
        const hud = latestHudFromEvents(readJsonlEvents(linuxTelemetryPath));
        return hud && hud.net_state === "solo" && hud.calculated_tick >= soloHud1.calculated_tick + 10
          ? hud
          : null;
      },
      100
    );

    // Rejoin the room dynamically!
    appendJsonlCommand(linuxControlPath, {
      type: "join_room",
      room_id: roomId,
      signaling_url: signaling.url,
    });

    const rejoinedState = await waitForCondition(
      "Linux rejoins Chrome in a new higher dynamic epoch",
      50000,
      async () => {
        await drainWebTelemetry();
        const wHud = await pageCdp.evalJson(`window.__SR2_DEBUG__.getSnapshot()`);
        const lHud = latestHudFromEvents(readJsonlEvents(linuxTelemetryPath));
        if (
          wHud &&
          lHud &&
          wHud.net_state === "connected" &&
          lHud.net_state === "connected" &&
          wHud.peer_count === 1 &&
          lHud.peer_count === 1 &&
          wHud.session_epoch > initialSharedEpoch &&
          wHud.session_epoch === lHud.session_epoch &&
          typeof wHud.confirmed_tick === "number" &&
          wHud.confirmed_tick >= 12 &&
          typeof lHud.confirmed_tick === "number" &&
          lHud.confirmed_tick >= 12
        ) {
          return { wHud, lHud };
        }
        return null;
      },
      150
    );

    // Brief movement burst after rejoin to confirm live input & parity in the rejoined epoch
    appendJsonlCommand(linuxControlPath, {
      type: "set_input_override",
      input: { forward: 1, strafe: 0, turn: 0, world_relative: true },
    });
    await sleep(450);
    appendJsonlCommand(linuxControlPath, { type: "set_input_override", input: null });
    await sleep(500);
    await drainWebTelemetry();

    const finalWebHud = await pageCdp.evalJson(`window.__SR2_DEBUG__.getSnapshot()`);

    // Each Linux record is flushed synchronously before the next update.
    await stopChild(linuxChild, false);


    const linuxEvents = readJsonlEvents(linuxTelemetryPath);
    const finalLinuxHud = latestHudFromEvents(linuxEvents);
    const verification = verifySharedEpochs(linuxEvents, webEvents);

    const linuxSceneLatency = linuxEvents.filter((e) => e.kind === "input_to_scene_update");
    const webSceneLatency = webEvents.filter((e) => e.kind === "input_to_scene_update");

    const checks = {
      negativeCliRejected: true,
      webVisibleCanvasRendered: canvasInfo.width > 0 && canvasInfo.height > 0 && pngBytes.length > 5000,
      linuxVisibleFrames: (finalLinuxHud?.frame_count ?? 0) >= 20 && finalLinuxHud?.ttff_ms !== null,
      webVisibleFrames: (finalWebHud?.frame_count ?? 0) >= 20 && finalWebHud?.ttff_ms !== null,
      kp5RollbackConfigActive:
        finalLinuxHud?.net_provider === "lightyear" &&
        finalLinuxHud?.net_sync_mode === "rollback" &&
        finalLinuxHud?.tick_rate_hz === 30 &&
        finalWebHud?.net_provider === "lightyear" &&
        finalWebHud?.net_sync_mode === "rollback" &&
        finalWebHud?.tick_rate_hz === 30,
      physicalCollisionObserved:
        contactObserved.dist < 2.25 &&
        (verification.minCubeDistance ?? 99) < 2.25 &&
        verification.maxContactTicksLinux > 0 &&
        verification.maxContactTicksWeb > 0,
      spaceCameraLocalOnly: true,
      rtsOrderExactOnce: verification.uniqueOrdersApplied === 1 && [webEvents, linuxEvents].every(events => {
        const callbacks = events.filter(e => e.kind === "order_applied");
        return callbacks.length === 1 && callbacks[0].id === order.id && callbacks[0].player_id === webId &&
          callbacks[0].tick === order.tick && callbacks[0].epoch === initialSharedEpoch;
      }),
      rtsOrderCancelledByManualInput: verification.moveTargetActivated && verification.moveTargetClearedAfterActive,
      leaveToSoloAndRejoinVerified:
        rejoinedState.wHud.session_epoch > initialSharedEpoch &&
        verification.confirmedMultiPlayerEpochsCount >= 2,
      separateVisibleFrameLatencyRecorded: visibleCameraMs > 0 && linuxSceneLatency.length > 0 && webSceneLatency.length > 0,
      zeroPageErrors: pageCdp.pageErrors.length === 0,
      telemetryComplete: webTelemetryDropped === 0,
      dualHashParityAllSharedEpochs: verification.ok,
    };

    const allPassed = Object.values(checks).every(Boolean);

    const report = {
      runId,
      verdict: allPassed ? "PASS" : "FAIL",
      roomId,
      seed: opts.seed,
      initialSharedEpoch,
      rejoinedSharedEpoch: rejoinedState.wHud.session_epoch,
      contactObserved,
      cancelTick,
      canvasInfo,
      webScreenshotBytes: pngBytes.length,
      cameraFirstChangedFrameUpperBoundMs: visibleCameraMs,
      webTelemetryDropped,
      linuxFrameCount: finalLinuxHud?.frame_count ?? 0,
      linuxTtffMs: finalLinuxHud?.ttff_ms ?? null,
      webFrameCount: finalWebHud?.frame_count ?? 0,
      webTtffMs: finalWebHud?.ttff_ms ?? null,
      linuxSceneLatencySamples: linuxSceneLatency.length,
      webSceneLatencySamples: webSceneLatency.length,
      verification,
      checks,
      pageErrors: pageCdp.pageErrors,
      artifactsDir: runDir,
    };

    fs.writeFileSync(path.join(runDir, "report.json"), JSON.stringify(report, null, 2), "utf8");
    console.log(JSON.stringify(report, null, 2));

    if (!allPassed) {
      process.exitCode = 1;
    }
  } catch (err) {
    try {
      let lastWebHud = null;
      if (pageCdp) {
        lastWebHud = await pageCdp
          .evalJson(`window.__SR2_DEBUG__ ? window.__SR2_DEBUG__.getSnapshot() : null`)
          .catch(() => null);
      }
      const diag = {
        error: err instanceof Error ? err.message : String(err),
        lastWebHud,
        lastLinuxHud: latestHudFromEvents(readJsonlEvents(linuxTelemetryPath)),
        pageErrors: pageCdp?.pageErrors ?? [],
        consoleTail: (pageCdp?.consoleMessages ?? []).slice(-40),
        linuxStderrTail: linuxStderr.slice(-2000),
        chromeStderrTail: chrome ? chrome.getStderr().slice(-1500) : "",
      };
      fs.writeFileSync(path.join(runDir, "failure_diag.json"), JSON.stringify(diag, null, 2), "utf8");
      console.error("FAILURE_DIAG:", JSON.stringify(diag, null, 2));
    } catch (_diagErr) {}
    throw err;
  } finally {
    fs.writeFileSync(linuxStdoutPath, linuxStdout);
    fs.writeFileSync(linuxStderrPath, linuxStderr);
    fs.writeFileSync(webTelemetryPath, webEvents.map(e => JSON.stringify(e)).join("\n") + "\n");
    if (pageCdp) pageCdp.close();
    if (browserCdp) browserCdp.close();
    if (chrome) await chrome.cleanup();
    if (linuxChild) await stopChild(linuxChild, false);
    if (webServer) await webServer.close();
    if (signaling) await stopChild(signaling.child, false);
    if (xvfb) await xvfb.cleanup();
  }
}

main().catch((err) => {
  console.error("test-game-web-linux FAILED:", err);
  process.exit(1);
});
