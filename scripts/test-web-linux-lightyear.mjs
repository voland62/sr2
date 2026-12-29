#!/usr/bin/env node
// Phase 1.6 KP-1 (Task 1.6.1b) — Real Browser WASM <-> Native Linux Lightyear+Avian verifier.
//
// Runs two scenarios over local sr2-signaling + dual-channel Matchbox WebRTC (ch0 + ch1):
//   1. WEB-LINUX-01: Browser WASM (WebLightyearSession) <-> Native Linux (sr2-p2p-harness lightyear-peer)
//      handshake, agreed roster/slots/start, bidirectional movement, Avian 3D collision, and common-tick analysis.
//   2. WEB-LINUX-02: Real browser tab switch (visible -> hidden -> visible via Chrome DevTools Protocol
//      Target.createTarget + Target.activateTarget) verifying visibilitychange, background throttling behavior,
//      connection preservation, and tick/confirmation recovery upon returning to visible.
//
// Requirements:
//   - No external npm dependencies (uses Node 22 built-in http/fs/child_process/WebSocket).
//   - Temporary browser profile (--user-data-dir), local 127.0.0.1 server, browser sandbox INTACT.

import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";

const repoRoot = path.resolve(import.meta.dirname, "..");
const wasmPkgDir = path.resolve(repoRoot, "target/wasm-lightyear-pkg");
const htmlPagePath = path.resolve(repoRoot, "scripts/lightyear-web-peer.html");
const signalingBin = path.resolve(repoRoot, "target/debug/sr2-signaling");
const harnessBin = path.resolve(repoRoot, "target/debug/sr2-p2p-harness");

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".wasm": "application/wasm",
  ".json": "application/json; charset=utf-8",
  ".d.ts": "text/plain; charset=utf-8",
};

function parseArgs(argv) {
  const opts = {
    artifactsRoot: path.resolve(repoRoot, "target/test-artifacts/p2p"),
    scenario: null,
    syncMode: "rollback",
    tickRateHz: 15,
    inputDelayTicks: 1,
    predictionWindowTicks: 8,
    predictionWindowExplicit: false,
    hideDelayMs: 2500,
    hideDurationMs: 3500,
    seed: 12345,
    endTick: 48,
    selfTest: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--artifacts-dir" && argv[i + 1]) {
      opts.artifactsRoot = path.resolve(repoRoot, argv[++i]);
    } else if (arg === "--scenario" && argv[i + 1]) {
      opts.scenario = argv[++i].toUpperCase();
    } else if (arg === "--sync" && argv[i + 1]) {
      opts.syncMode = argv[++i];
    } else if (arg === "--tick-rate" && argv[i + 1]) {
      opts.tickRateHz = Number.parseInt(argv[++i], 10);
    } else if (arg === "--input-delay" && argv[i + 1]) {
      opts.inputDelayTicks = Number.parseInt(argv[++i], 10);
    } else if (arg === "--prediction-window" && argv[i + 1]) {
      opts.predictionWindowTicks = Number.parseInt(argv[++i], 10);
      opts.predictionWindowExplicit = true;
    } else if (arg === "--hide-duration-ms" && argv[i + 1]) {
      opts.hideDurationMs = Number.parseInt(argv[++i], 10);
    } else if (arg === "--seed" && argv[i + 1]) {
      opts.seed = Number.parseInt(argv[++i], 10);
    } else if (arg === "--end-tick" && argv[i + 1]) {
      opts.endTick = Number.parseInt(argv[++i], 10);
    } else if (arg === "--self-test") {
      opts.selfTest = true;
    } else if (arg === "-h" || arg === "--help") {
      console.log(
        "Usage: node scripts/test-web-linux-lightyear.mjs [--self-test] [--artifacts-dir <dir>] [--scenario WEB-LINUX-01|WEB-LINUX-02|WEB-LINUX-LOCKSTEP] [--sync rollback|lockstep]"
      );
      process.exit(0);
    } else {
      throw new Error(`Unknown option: ${arg}`);
    }
  }
  if (opts.syncMode === "lockstep" && !opts.predictionWindowExplicit) {
    opts.predictionWindowTicks = 0;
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
    sleep(1500).then(() => false),
  ]);
  if (!exited && child.exitCode === null) {
    sendSig("SIGKILL");
    await Promise.race([
      new Promise((resolve) => child.once("exit", () => resolve(true))),
      sleep(1000),
    ]);
  }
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
      reject(new Error(`sr2-signaling timed out before reporting URL.\nstderr: ${stderrBuf}`));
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

function startLocalWebServer() {
  let readyResolver = null;
  let reportResolver = null;
  let earlyReady = null;
  let earlyReport = null;

  const server = http.createServer((req, res) => {
    const reqUrl = new URL(req.url ?? "/", "http://127.0.0.1");

    if (req.method === "POST" && reqUrl.pathname === "/peer-ready") {
      let body = "";
      req.on("data", (c) => {
        body += c;
      });
      req.on("end", () => {
        res.writeHead(200, { "content-type": "application/json" });
        res.end('{"ok":true}');
        try {
          const parsed = JSON.parse(body);
          if (readyResolver) {
            const fn = readyResolver;
            readyResolver = null;
            fn(parsed);
          } else {
            earlyReady = parsed;
          }
        } catch (_err) {}
      });
      return;
    }

    if (req.method === "POST" && reqUrl.pathname === "/peer-report") {
      let body = "";
      req.on("data", (c) => {
        body += c;
      });
      req.on("end", () => {
        res.writeHead(200, { "content-type": "application/json" });
        res.end('{"ok":true}');
        try {
          const parsed = JSON.parse(body);
          if (reportResolver) {
            const fn = reportResolver;
            reportResolver = null;
            fn(parsed);
          } else {
            earlyReport = parsed;
          }
        } catch (_err) {}
      });
      return;
    }

    if (reqUrl.pathname === "/" || reqUrl.pathname === "/lightyear-web-peer.html") {
      const content = fs.readFileSync(htmlPagePath);
      res.writeHead(200, {
        "content-type": MIME[".html"],
        "content-length": content.length,
        "cache-control": "no-store",
      });
      res.end(content);
      return;
    }

    if (reqUrl.pathname.startsWith("/pkg/")) {
      const rel = reqUrl.pathname.slice("/pkg/".length);
      const safePath = path.resolve(wasmPkgDir, rel);
      if (!safePath.startsWith(wasmPkgDir) || !fs.existsSync(safePath)) {
        res.writeHead(404);
        res.end("Not found");
        return;
      }
      const ext = path.extname(safePath);
      const stat = fs.statSync(safePath);
      res.writeHead(200, {
        "content-type": MIME[ext] ?? "application/octet-stream",
        "content-length": stat.size,
        "cache-control": "no-store",
      });
      fs.createReadStream(safePath).pipe(res);
      return;
    }

    res.writeHead(404);
    res.end("Not found");
  });

  return new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({
        port: addr.port,
        resetWaiters: () => {
          readyResolver = null;
          reportResolver = null;
          earlyReady = null;
          earlyReport = null;
        },
        waitForReady: (timeoutMs) =>
          new Promise((resReady, rejReady) => {
            if (earlyReady !== null) {
              const val = earlyReady;
              earlyReady = null;
              resReady(val);
              return;
            }
            const timer = setTimeout(() => {
              readyResolver = null;
              rejReady(new Error(`Timed out waiting for browser peer Ready (${timeoutMs} ms)`));
            }, timeoutMs);
            readyResolver = (val) => {
              clearTimeout(timer);
              resReady(val);
            };
          }),
        waitForReport: (timeoutMs) =>
          new Promise((resRep, rejRep) => {
            if (earlyReport !== null) {
              const val = earlyReport;
              earlyReport = null;
              resRep(val);
              return;
            }
            const timer = setTimeout(() => {
              reportResolver = null;
              rejRep(new Error(`Timed out waiting for browser peer report (${timeoutMs} ms)`));
            }, timeoutMs);
            reportResolver = (val) => {
              clearTimeout(timer);
              resRep(val);
            };
          }),
        close: () => new Promise((r) => server.close(() => r())),
      });
    });
  });
}

function spawnNativeLinuxPeer({
  name,
  signalingUrl,
  room,
  opts,
  script,
  durationMs,
  outputJson,
  samplesJson,
  seed = null,
  playerId = null,
  endTick = null,
  ticksJsonl = null,
  pausesJson = null,
}) {
  const args = [
    "lightyear-peer",
    "--name",
    name,
    "--signaling",
    signalingUrl,
    "--room",
    room,
    "--sync",
    opts.syncMode,
    "--tick-rate",
    String(opts.tickRateHz),
    "--input-delay",
    String(opts.inputDelayTicks),
    "--prediction-window",
    String(opts.predictionWindowTicks),
    "--expected-peers",
    "2",
    "--script",
    script,
    "--duration-ms",
    String(durationMs),
    "--output-json",
    outputJson,
    "--samples-json",
    samplesJson,
  ];
  if (seed !== null) {
    args.push("--seed", String(seed));
  }
  if (playerId !== null) {
    args.push("--player-id", String(playerId));
  }
  if (endTick !== null) {
    args.push("--end-tick", String(endTick));
  }
  if (ticksJsonl !== null) {
    args.push("--ticks-jsonl", ticksJsonl);
  }
  if (pausesJson !== null) {
    args.push("--pauses-json", pausesJson);
  }
  const child = spawn(harnessBin, args, { stdio: ["ignore", "pipe", "pipe"] });
  let stdout = "";
  let stderr = "";
  child.stdout.on("data", (c) => {
    stdout += c.toString("utf8");
  });
  child.stderr.on("data", (c) => {
    stderr += c.toString("utf8");
  });

  const wait = (timeoutMs) =>
    new Promise((resolve, reject) => {
      if (child.exitCode !== null) {
        resolve({ code: child.exitCode, stdout, stderr });
        return;
      }
      const timer = setTimeout(async () => {
        await stopChild(child);
        reject(new Error(`Native peer '${name}' timed out after ${timeoutMs} ms`));
      }, timeoutMs);
      child.once("exit", (code) => {
        clearTimeout(timer);
        resolve({ code, stdout, stderr });
      });
    });

  return { child, pid: child.pid, wait };
}

class CdpClient {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    this.pending = new Map();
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

  send(method, params = {}, timeoutMs = 8000) {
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

  close() {
    try {
      this.ws.close();
    } catch (_err) {}
  }
}

export function launchChrome({ url, enableCdp }) {
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), "sr2-chrome-lightyear-"));
  const args = [
    "--headless=new",
    "--disable-gpu",
    "--no-first-run",
    "--no-default-browser-check",
    `--user-data-dir=${profileDir}`,
  ];
  if (enableCdp) {
    args.push("--remote-debugging-port=0");
  }
  args.push(url);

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

  const waitForCdpUrl = (timeoutMs = 10000) =>
    new Promise((resolve, reject) => {
      if (cdpUrl) {
        resolve(cdpUrl);
        return;
      }
      const timer = setTimeout(() => {
        cdpResolver = null;
        reject(new Error(`Chrome did not publish DevTools URL within ${timeoutMs} ms.\n${stderr.slice(0, 600)}`));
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
    } catch (_err) {
      // Best-effort cleanup of temp profile if OS is still reaping a Chrome helper process.
    }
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

function arraysEqual(a, b) {
  return Array.isArray(a) && Array.isArray(b) && a.length === b.length && a.every((v, idx) => v === b[idx]);
}

function parseJsonlFile(filePath) {
  if (!fs.existsSync(filePath)) return [];
  const raw = fs.readFileSync(filePath, "utf8");
  return raw
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean)
    .map((line) => JSON.parse(line));
}

function reduceFinalTickVersions(records) {
  const finalByTick = new Map();
  const versionsByTick = new Map();
  const firstHashByTick = new Map();
  let replayRecordCount = 0;
  const replayedTicks = new Set();
  const provisionalReplacedTicks = new Set();

  for (const rec of records) {
    if (!rec || !Number.isInteger(rec.gameplay_tick) || rec.gameplay_tick < 1) {
      continue;
    }
    const tick = rec.gameplay_tick;
    const prevVersions = versionsByTick.get(tick) || 0;
    versionsByTick.set(tick, prevVersions + 1);
    if (!firstHashByTick.has(tick)) {
      firstHashByTick.set(tick, {
        state_hash: rec.state_hash || "",
        extended_state_hash: rec.extended_state_hash || "",
      });
    }
    if (rec.is_replay === true) {
      replayRecordCount += 1;
      replayedTicks.add(tick);
      const first = firstHashByTick.get(tick);
      if (
        first &&
        (first.state_hash !== (rec.state_hash || "") ||
          first.extended_state_hash !== (rec.extended_state_hash || ""))
      ) {
        provisionalReplacedTicks.add(tick);
      }
    }
    finalByTick.set(tick, rec);
  }

  return {
    finalByTick,
    versionsByTick,
    replayRecordCount,
    replayedTicks: [...replayedTicks].sort((a, b) => a - b),
    provisionalReplacedTicks: [...provisionalReplacedTicks].sort((a, b) => a - b),
  };
}

function computeSnapshotMaxPosDiffM(webRec, linuxRec) {
  const webPlayers = webRec?.snapshot?.players;
  const linuxPlayers = linuxRec?.snapshot?.players;
  if (!Array.isArray(webPlayers) || !Array.isArray(linuxPlayers)) {
    return 0;
  }
  const lMap = new Map(linuxPlayers.map((p) => [String(p.id), p]));
  let maxDiff = 0;
  for (const wp of webPlayers) {
    const lp = lMap.get(String(wp.id));
    if (!lp) continue;
    const d = Math.hypot(
      wp.position[0] - lp.position[0],
      wp.position[1] - lp.position[1],
      wp.position[2] - lp.position[2]
    );
    if (d > maxDiff) maxDiff = d;
  }
  return maxDiff;
}

/**
 * Authoritative KP-3 verifier for Web WASM <-> Native Linux confirmed ticks.
 *
 * Compares the FINAL (post-replay recalculated) version of EVERY contiguous tick
 * `1..=min(web.confirmed_tick, linux.confirmed_tick)` from the real drained
 * `LockstepTickRecord` streams (`drain_lockstep_tick_records_json` + `--ticks-jsonl`),
 * strictly checking BOTH `state_hash` and `extended_state_hash`, zero gaps, zero
 * dropped records, and positive confirmed coverage.
 */
function analyzeFinalConfirmedTicks({ webTickRecords, linuxTickRecords, webReport, linuxReport }) {
  const failures = [];
  const webRecords = Array.isArray(webTickRecords) ? webTickRecords : [];
  const linuxRecords = Array.isArray(linuxTickRecords) ? linuxTickRecords : [];

  const webConfirmed =
    webReport && Number.isInteger(webReport.confirmed_tick) ? webReport.confirmed_tick : null;
  const linuxConfirmed =
    linuxReport && Number.isInteger(linuxReport.confirmed_tick) ? linuxReport.confirmed_tick : null;
  const minConfirmed =
    webConfirmed !== null && linuxConfirmed !== null ? Math.min(webConfirmed, linuxConfirmed) : null;

  const webDropped =
    webReport && typeof webReport.lockstep_tick_records_dropped === "number"
      ? webReport.lockstep_tick_records_dropped
      : null;
  const linuxDropped =
    linuxReport && typeof linuxReport.lockstep_tick_records_dropped === "number"
      ? linuxReport.lockstep_tick_records_dropped
      : null;

  if (minConfirmed === null || minConfirmed < 1) {
    failures.push(
      `empty confirmed tick coverage: web_confirmed=${webConfirmed} linux_confirmed=${linuxConfirmed}`
    );
  }
  if (webRecords.length === 0) {
    failures.push("missing web post-replay tick records stream (web_ticks.jsonl is empty)");
  }
  if (linuxRecords.length === 0) {
    failures.push("missing linux post-replay tick records stream (linux_ticks.jsonl is empty)");
  }
  if (webDropped === null || webDropped !== 0) {
    failures.push(`web tick records dropped or unreported: dropped=${webDropped}`);
  }
  if (linuxDropped === null || linuxDropped !== 0) {
    failures.push(`linux tick records dropped or unreported: dropped=${linuxDropped}`);
  }

  const webReduced = reduceFinalTickVersions(webRecords);
  const linuxReduced = reduceFinalTickVersions(linuxRecords);

  const ticks = [];
  const missingTicks = [];
  let stateHashMatches = 0;
  let extHashMatches = 0;
  let bothHashesMatches = 0;
  let maxPosDiffM = 0;
  let firstDiff = null;

  if (minConfirmed !== null && minConfirmed >= 1) {
    for (let t = 1; t <= minConfirmed; t += 1) {
      const wt = webReduced.finalByTick.get(t);
      const lt = linuxReduced.finalByTick.get(t);
      if (!wt || !lt) {
        missingTicks.push({
          gameplay_tick: t,
          web_present: Boolean(wt),
          linux_present: Boolean(lt),
        });
        continue;
      }

      const webStateHash = typeof wt.state_hash === "string" ? wt.state_hash : "";
      const linuxStateHash = typeof lt.state_hash === "string" ? lt.state_hash : "";
      const webExtHash = typeof wt.extended_state_hash === "string" ? wt.extended_state_hash : "";
      const linuxExtHash = typeof lt.extended_state_hash === "string" ? lt.extended_state_hash : "";

      const stateHashEq = webStateHash.length > 0 && webStateHash === linuxStateHash;
      const extHashEq = webExtHash.length > 0 && webExtHash === linuxExtHash;
      const bothEq = stateHashEq && extHashEq;
      const tickPosDiffM = computeSnapshotMaxPosDiffM(wt, lt);

      if (stateHashEq) stateHashMatches += 1;
      if (extHashEq) extHashMatches += 1;
      if (bothEq) bothHashesMatches += 1;
      if (tickPosDiffM > maxPosDiffM) maxPosDiffM = tickPosDiffM;

      const webVersions = webReduced.versionsByTick.get(t) || 0;
      const linuxVersions = linuxReduced.versionsByTick.get(t) || 0;

      ticks.push({
        gameplay_tick: t,
        state_hash_equal: stateHashEq,
        extended_state_hash_equal: extHashEq,
        both_hashes_equal: bothEq,
        web_state_hash: webStateHash,
        linux_state_hash: linuxStateHash,
        web_extended_state_hash: webExtHash,
        linux_extended_state_hash: linuxExtHash,
        max_pos_diff_m: Number(tickPosDiffM.toFixed(6)),
        web_versions: webVersions,
        linux_versions: linuxVersions,
        web_final_is_replay: wt.is_replay === true,
        linux_final_is_replay: lt.is_replay === true,
        web_sim_unit_steps: wt.sim_unit_steps ?? null,
        linux_sim_unit_steps: lt.sim_unit_steps ?? null,
      });

      if (!bothEq && !firstDiff) {
        firstDiff = {
          gameplay_tick: t,
          state_hash_equal: stateHashEq,
          extended_state_hash_equal: extHashEq,
          web_state_hash: webStateHash,
          linux_state_hash: linuxStateHash,
          web_extended_state_hash: webExtHash,
          linux_extended_state_hash: linuxExtHash,
          max_pos_diff_m: Number(tickPosDiffM.toFixed(6)),
          web_versions: webVersions,
          linux_versions: linuxVersions,
          web_final_is_replay: wt.is_replay === true,
          linux_final_is_replay: lt.is_replay === true,
          web_inputs_by_player: wt.inputs_by_player ?? null,
          linux_inputs_by_player: lt.inputs_by_player ?? null,
          web_applied_orders: wt.applied_orders ?? null,
          linux_applied_orders: lt.applied_orders ?? null,
          web_players: wt.snapshot?.players ?? [],
          linux_players: lt.snapshot?.players ?? [],
        };
      }
    }
  }

  if (missingTicks.length > 0) {
    const sample = missingTicks
      .slice(0, 5)
      .map((m) => `T=${m.gameplay_tick}(web=${m.web_present},linux=${m.linux_present})`)
      .join(", ");
    failures.push(
      `gaps in final confirmed tick records across 1..=${minConfirmed}: ${missingTicks.length} missing [${sample}]`
    );
  }
  if (firstDiff) {
    failures.push(
      `final confirmed tick divergence at T=${firstDiff.gameplay_tick}: ` +
        `state_hash_eq=${firstDiff.state_hash_equal} ext_hash_eq=${firstDiff.extended_state_hash_equal} ` +
        `web=${firstDiff.web_state_hash.slice(0, 12)}/${firstDiff.web_extended_state_hash.slice(0, 12)} ` +
        `linux=${firstDiff.linux_state_hash.slice(0, 12)}/${firstDiff.linux_extended_state_hash.slice(0, 12)} ` +
        `max_pos_diff=${firstDiff.max_pos_diff_m}m`
    );
  }
  if (minConfirmed !== null && minConfirmed >= 1 && ticks.length !== minConfirmed && missingTicks.length === 0) {
    failures.push(`incomplete confirmed tick verification: checked=${ticks.length} expected=${minConfirmed}`);
  }

  return {
    kind: "final_post_replay_confirmed_ticks",
    note:
      "Authoritative comparison of the FINAL post-replay recalculated version of every contiguous tick " +
      "1..=min(web.confirmed_tick, linux.confirmed_tick) from both peers' drained LockstepTickRecord streams " +
      "(web drain_lockstep_tick_records_json + linux --ticks-jsonl), checking both state_hash and extended_state_hash.",
    passed: failures.length === 0,
    failures,
    min_confirmed_tick: minConfirmed,
    web_confirmed_tick: webConfirmed,
    linux_confirmed_tick: linuxConfirmed,
    web_raw_record_count: webRecords.length,
    linux_raw_record_count: linuxRecords.length,
    web_replay_records: webReduced.replayRecordCount,
    linux_replay_records: linuxReduced.replayRecordCount,
    web_replayed_ticks: webReduced.replayedTicks,
    linux_replayed_ticks: linuxReduced.replayedTicks,
    web_provisional_replaced_ticks: webReduced.provisionalReplacedTicks,
    linux_provisional_replaced_ticks: linuxReduced.provisionalReplacedTicks,
    web_records_dropped: webDropped,
    linux_records_dropped: linuxDropped,
    checked_ticks: ticks.length,
    missing_ticks: missingTicks,
    state_hash_matches: stateHashMatches,
    extended_state_hash_matches: extHashMatches,
    both_hashes_matches: bothHashesMatches,
    hash_mismatches: ticks.length - bothHashesMatches,
    max_pos_diff_m: Number(maxPosDiffM.toFixed(6)),
    first_diff: firstDiff,
    ticks,
  };
}

function analyzeCommonTicks(webSamples, linuxSamples, webConfirmed, linuxConfirmed) {
  const webByTick = new Map();
  for (const s of webSamples) {
    webByTick.set(s.calculated_tick, s);
  }
  const linuxByTick = new Map();
  for (const s of linuxSamples) {
    linuxByTick.set(s.calculated_tick, s);
  }

  const minConfirmed =
    typeof webConfirmed === "number" && typeof linuxConfirmed === "number"
      ? Math.min(webConfirmed, linuxConfirmed)
      : null;

  const commonTicks = [];
  for (const [tick, ws] of webByTick.entries()) {
    const ls = linuxByTick.get(tick);
    if (!ls) continue;
    let maxPosDiffM = 0;
    const lpMap = new Map(ls.players.map((p) => [p.id, p]));
    for (const wp of ws.players) {
      const lp = lpMap.get(wp.id);
      if (!lp) continue;
      const dx = wp.position[0] - lp.position[0];
      const dy = wp.position[1] - lp.position[1];
      const dz = wp.position[2] - lp.position[2];
      maxPosDiffM = Math.max(maxPosDiffM, Math.hypot(dx, dy, dz));
    }
    const hashEqual = Boolean(ws.state_hash) && ws.state_hash === ls.state_hash;
    commonTicks.push({
      tick,
      hash_equal_provisional: hashEqual,
      web_hash: ws.state_hash,
      linux_hash: ls.state_hash,
      max_pos_diff_m: Number(maxPosDiffM.toFixed(6)),
      web_confirmed_at_sample: ws.confirmed_tick,
      linux_confirmed_at_sample: ls.confirmed_tick,
    });
  }
  commonTicks.sort((a, b) => a.tick - b.tick);

  const hashMatches = commonTicks.filter((t) => t.hash_equal_provisional).length;
  const maxPosDiffAll = commonTicks.reduce((m, t) => Math.max(m, t.max_pos_diff_m), 0);

  return {
    kind: "provisional_first_observed_samples",
    note:
      "DIAGNOSTIC ONLY (provisional / first-observed live samples): each sample captures a peer's live state " +
      "at the instant calculated_tick was FIRST reached, BEFORE any later rollback/replay or confirmation. " +
      "Transient mismatches here are expected under prediction; see confirmed_ticks.json for the authoritative " +
      "final post-replay confirmed-tick verdict across 1..=min(confirmed).",
    min_confirmed_tick_reference: minConfirmed,
    web_sample_count: webSamples.length,
    linux_sample_count: linuxSamples.length,
    provisional_common_tick_count: commonTicks.length,
    provisional_hash_matches: hashMatches,
    provisional_hash_mismatches: commonTicks.length - hashMatches,
    max_pos_diff_provisional_m: Number(maxPosDiffAll.toFixed(6)),
    last_common_tick: commonTicks.length > 0 ? commonTicks[commonTicks.length - 1] : null,
    ticks: commonTicks,
  };
}

function validateWebLinuxCollision(webReport, linuxReport, commonTicks, confirmedTicks) {
  const failures = [];
  if (!webReport) failures.push("missing web peer report");
  if (!linuxReport) failures.push("missing linux peer report");
  if (failures.length > 0) return failures;

  if (webReport.error) failures.push(`web error: ${webReport.error}`);
  if (linuxReport.error) failures.push(`linux error: ${linuxReport.error}`);
  if (webReport.final_state !== "Ready") failures.push(`web final_state=${webReport.final_state}`);
  if (linuxReport.final_state !== "Ready") failures.push(`linux final_state=${linuxReport.final_state}`);

  const webId = webReport.local_player_id;
  const linuxId = linuxReport.local_player_id_str || (linuxReport.local_player_id !== null ? String(linuxReport.local_player_id) : null);
  const webRoster = webReport.roster || [];
  const linuxRoster = linuxReport.roster_str && linuxReport.roster_str.length > 0
    ? linuxReport.roster_str
    : (linuxReport.roster || []).map(String);

  if (!webId || !linuxId) failures.push(`missing local_player_id (web=${webId}, linux=${linuxId})`);
  if (webId && linuxId && webId === linuxId) failures.push(`participants share identical player_id=${webId}`);
  if (webRoster.length !== 2 || linuxRoster.length !== 2) {
    failures.push(`expected 2-player roster (web=${webRoster.length}, linux=${linuxRoster.length})`);
  }
  if (!arraysEqual(webRoster, linuxRoster)) {
    failures.push(`roster/slot mismatch: web=${JSON.stringify(webRoster)} linux=${JSON.stringify(linuxRoster)}`);
  }
  if (webId && !webRoster.includes(webId)) failures.push(`web local_player_id not in roster`);
  if (linuxId && !linuxRoster.includes(linuxId)) failures.push(`linux local_player_id not in roster`);

  if (!webReport.initial_state_hash || webReport.initial_state_hash !== linuxReport.initial_state_hash) {
    failures.push(
      `initial_state_hash mismatch: web=${webReport.initial_state_hash} linux=${linuxReport.initial_state_hash}`
    );
  }
  if (!webReport.ch1_handshake_complete || !linuxReport.ch1_handshake_complete) {
    failures.push(
      `ch1 handshake incomplete (web=${webReport.ch1_handshake_complete}, linux=${linuxReport.ch1_handshake_complete})`
    );
  }
  if (!webReport.p2p_started || !linuxReport.p2p_started) {
    failures.push(`p2p_started false (web=${webReport.p2p_started}, linux=${linuxReport.p2p_started})`);
  }
  if (webReport.p2p_start_tick === null || webReport.p2p_start_tick !== linuxReport.p2p_start_tick) {
    failures.push(
      `p2p_start_tick mismatch (web=${webReport.p2p_start_tick}, linux=${linuxReport.p2p_start_tick})`
    );
  }

  // Dual-channel Matchbox traffic proof
  if (!(webReport.ch0_tx_packets > 0 && webReport.ch0_rx_packets > 0)) {
    failures.push(`web ch0 traffic missing (tx=${webReport.ch0_tx_packets}, rx=${webReport.ch0_rx_packets})`);
  }
  if (!(linuxReport.ch0_tx_packets > 0 && linuxReport.ch0_rx_packets > 0)) {
    failures.push(`linux ch0 traffic missing (tx=${linuxReport.ch0_tx_packets}, rx=${linuxReport.ch0_rx_packets})`);
  }
  if (!(webReport.ch1_tx_messages >= 2 && webReport.ch1_rx_messages >= 2)) {
    failures.push(`web ch1 traffic insufficient (tx=${webReport.ch1_tx_messages}, rx=${webReport.ch1_rx_messages})`);
  }
  if (!(linuxReport.ch1_tx_messages >= 2 && linuxReport.ch1_rx_messages >= 2)) {
    failures.push(`linux ch1 traffic insufficient (tx=${linuxReport.ch1_tx_messages}, rx=${linuxReport.ch1_rx_messages})`);
  }

  // Bidirectional movement + Avian 3D contact on both peers
  if (!(webReport.local_displacement_m >= 1.0 && webReport.remote_displacement_m >= 1.0)) {
    failures.push(
      `web movement below threshold (local=${webReport.local_displacement_m.toFixed(2)}m, remote=${webReport.remote_displacement_m.toFixed(2)}m)`
    );
  }
  if (!(linuxReport.local_displacement_m >= 1.0 && linuxReport.remote_displacement_m >= 1.0)) {
    failures.push(
      `linux movement below threshold (local=${linuxReport.local_displacement_m.toFixed(2)}m, remote=${linuxReport.remote_displacement_m.toFixed(2)}m)`
    );
  }
  if (!(webReport.unit_contact_ticks > 0 && webReport.unit_contact_events > 0)) {
    failures.push(
      `web observed no Avian contact (ticks=${webReport.unit_contact_ticks}, events=${webReport.unit_contact_events})`
    );
  }
  if (!(linuxReport.unit_contact_ticks > 0 && linuxReport.unit_contact_events > 0)) {
    failures.push(
      `linux observed no Avian contact (ticks=${linuxReport.unit_contact_ticks}, events=${linuxReport.unit_contact_events})`
    );
  }

  // Honest progress & confirmation on both peers
  if (!(webReport.calculated_tick > 0 && webReport.confirmed_tick !== null && webReport.confirmed_tick > 0)) {
    failures.push(`web missing progress/confirmed (calc=${webReport.calculated_tick}, conf=${webReport.confirmed_tick})`);
  }
  if (!(linuxReport.calculated_tick > 0 && linuxReport.confirmed_tick !== null && linuxReport.confirmed_tick > 0)) {
    failures.push(
      `linux missing progress/confirmed (calc=${linuxReport.calculated_tick}, conf=${linuxReport.confirmed_tick})`
    );
  }
  if (commonTicks.provisional_common_tick_count === 0) {
    failures.push("no overlapping calculated ticks observed between web and linux peers");
  }
  if (!confirmedTicks) {
    failures.push("missing authoritative final confirmed ticks comparison");
  } else if (!confirmedTicks.passed) {
    failures.push(...confirmedTicks.failures);
  }

  return failures;
}

function analyzeVisibilityRun(webPayload, linuxReport) {
  const webReport = webPayload.report;
  const visEvents = webPayload.visibility_events || [];
  const frames = webPayload.frame_observations || [];

  const hiddenEv = visEvents.find((e) => e.visibility_state === "hidden" || e.hidden === true) || null;
  const visibleReturnEv = hiddenEv
    ? visEvents.find((e) => e.wall_ms > hiddenEv.wall_ms && (e.visibility_state === "visible" || e.hidden === false)) || null
    : null;

  const hiddenDurationMs =
    hiddenEv && visibleReturnEv ? visibleReturnEv.wall_ms - hiddenEv.wall_ms : 0;

  const framesBeforeHide = hiddenEv ? hiddenEv.frame_count : 0;
  const framesDuringHide =
    hiddenEv && visibleReturnEv ? Math.max(0, visibleReturnEv.frame_count - hiddenEv.frame_count) : 0;
  const framesAfterVisible = visibleReturnEv
    ? Math.max(0, (webReport.total_raf_frames || 0) - visibleReturnEv.frame_count)
    : 0;

  const tickBeforeHide = hiddenEv ? hiddenEv.calculated_tick : null;
  const tickAtReturn = visibleReturnEv ? visibleReturnEv.calculated_tick : null;
  const tickFinal = webReport.calculated_tick;

  const confirmedBeforeHide = hiddenEv ? hiddenEv.confirmed_tick : null;
  const confirmedAtReturn = visibleReturnEv ? visibleReturnEv.confirmed_tick : null;
  const confirmedFinal = webReport.confirmed_tick;

  const ch0RxBeforeHide = hiddenEv ? hiddenEv.ch0_rx_packets : 0;
  const ch0RxAtReturn = visibleReturnEv ? visibleReturnEv.ch0_rx_packets : 0;
  const ch0RxFinal = webReport.ch0_rx_packets;

  const ticksDuringHide =
    typeof tickBeforeHide === "number" && typeof tickAtReturn === "number"
      ? tickAtReturn - tickBeforeHide
      : null;
  const ticksAfterVisible =
    typeof tickAtReturn === "number" && typeof tickFinal === "number"
      ? tickFinal - tickAtReturn
      : null;
  const confirmedAfterVisible =
    typeof confirmedAtReturn === "number" && typeof confirmedFinal === "number"
      ? confirmedFinal - confirmedAtReturn
      : null;

  const connectionPreserved =
    webReport.final_state === "Ready" &&
    linuxReport.final_state === "Ready" &&
    webReport.peer_count === 1 &&
    !webReport.error &&
    !linuxReport.error;

  const failures = [];
  if (!hiddenEv) failures.push("real browser visibilitychange -> hidden did not fire");
  if (!visibleReturnEv) failures.push("real browser visibilitychange -> visible did not fire after hidden");
  if (hiddenDurationMs < 2000) failures.push(`hidden duration too short (${hiddenDurationMs} ms)`);
  if (!connectionPreserved) {
    failures.push(
      `connection not preserved across tab switch (web_state=${webReport.final_state}, linux_state=${linuxReport.final_state}, web_peers=${webReport.peer_count}, web_err=${webReport.error}, linux_err=${linuxReport.error})`
    );
  }
  if (!(framesAfterVisible > 5)) failures.push(`rAF loop did not resume after visible (${framesAfterVisible} frames)`);
  if (!(ticksAfterVisible !== null && ticksAfterVisible > 10)) {
    failures.push(`simulation ticks did not resume cleanly after visible (delta=${ticksAfterVisible})`);
  }
  if (!(confirmedAfterVisible !== null && confirmedAfterVisible > 5)) {
    failures.push(`confirmed ticks did not resume cleanly after visible (delta=${confirmedAfterVisible})`);
  }
  if (!(ch0RxFinal > ch0RxAtReturn)) {
    failures.push(`ch0 rx packets did not grow after visible (${ch0RxAtReturn} -> ${ch0RxFinal})`);
  }

  return {
    passed: failures.length === 0,
    failures,
    visibility_transitions_count: visEvents.length,
    hidden_event: hiddenEv,
    visible_return_event: visibleReturnEv,
    hidden_duration_ms: hiddenDurationMs,
    max_raf_gap_ms: webReport.max_raf_gap_ms,
    frames_before_hide: framesBeforeHide,
    frames_during_hide: framesDuringHide,
    frames_after_visible: framesAfterVisible,
    tick_before_hide: tickBeforeHide,
    tick_at_return: tickAtReturn,
    tick_final: tickFinal,
    ticks_during_hide: ticksDuringHide,
    ticks_after_visible: ticksAfterVisible,
    confirmed_before_hide: confirmedBeforeHide,
    confirmed_at_return: confirmedAtReturn,
    confirmed_final: confirmedFinal,
    confirmed_after_visible: confirmedAfterVisible,
    ch0_rx_before_hide: ch0RxBeforeHide,
    ch0_rx_at_return: ch0RxAtReturn,
    ch0_rx_final: ch0RxFinal,
    post_return_order_sent: webReport.post_return_order_sent,
    web_order_applied_events: webReport.order_applied_events,
    linux_order_applied_events: linuxReport.order_applied_events,
    connection_preserved: connectionPreserved,
    background_limitation_note:
      framesDuringHide === 0
        ? "Confirmed expected Web limitation without lightyear_web/WebKeepalivePlugin: while hidden, browser pauses requestAnimationFrame completely (0 frames and 0 local ticks advanced during hidden window); WebRTC DataChannels remain alive in the browser network process and simulation/confirmations resume upon visibilityState=visible."
        : `Browser executed ${framesDuringHide} rAF frames while hidden; ticks advanced by ${ticksDuringHide}.`,
  };
}

async function runWebLinux01({ webServer, signalingUrl, opts, runDir }) {
  const scenDir = path.join(runDir, "web-linux-01");
  fs.mkdirSync(scenDir, { recursive: true });
  const room = `ly-weblinux-01-${opts.seed}-${Date.now() % 100000}`;
  const webDurationMs = 8000;
  // Give the native peer extra headroom for Chrome startup & WASM load so it stays connected
  // throughout the entire Web peer run.
  const linuxDurationMs = webDurationMs + 3500;
  const linuxReportPath = path.join(scenDir, "linux_peer.json");
  const linuxSamplesPath = path.join(scenDir, "linux_samples.json");
  const linuxTicksPath = path.join(scenDir, "linux_ticks.jsonl");
  const linuxPausesPath = path.join(scenDir, "linux_pauses.json");

  webServer.resetWaiters();
  const startedAt = Date.now();

  const linuxPeer = spawnNativeLinuxPeer({
    name: "linux-peer",
    signalingUrl,
    room,
    opts,
    script: "collision-a",
    durationMs: linuxDurationMs,
    outputJson: linuxReportPath,
    samplesJson: linuxSamplesPath,
    ticksJsonl: linuxTicksPath,
    pausesJson: linuxPausesPath,
  });

  const peerUrl =
    `http://127.0.0.1:${webServer.port}/lightyear-web-peer.html` +
    `?name=web-peer&signaling=${encodeURIComponent(signalingUrl)}&room=${encodeURIComponent(room)}` +
    `&sync=${encodeURIComponent(opts.syncMode)}&hz=${opts.tickRateHz}&delay=${opts.inputDelayTicks}` +
    `&window=${opts.predictionWindowTicks}&script=collision-b&durationMs=${webDurationMs}`;

  const chrome = launchChrome({ url: peerUrl, enableCdp: false });
  const waitBudgetMs = linuxDurationMs + 18000;

  try {
    const [webPayload, linuxExit] = await Promise.all([
      webServer.waitForReport(waitBudgetMs),
      linuxPeer.wait(waitBudgetMs),
    ]);

    const webTickRecords = Array.isArray(webPayload.lockstep_tick_records)
      ? webPayload.lockstep_tick_records
      : [];
    const webPauses = Array.isArray(webPayload.lockstep_pauses) ? webPayload.lockstep_pauses : [];

    fs.writeFileSync(path.join(scenDir, "web_peer.json"), JSON.stringify(webPayload.report, null, 2));
    fs.writeFileSync(path.join(scenDir, "web_samples.json"), JSON.stringify(webPayload.tick_samples, null, 2));
    fs.writeFileSync(
      path.join(scenDir, "web_ticks.jsonl"),
      webTickRecords.map((r) => JSON.stringify(r)).join("\n") + (webTickRecords.length ? "\n" : "")
    );
    fs.writeFileSync(path.join(scenDir, "web_pauses.json"), JSON.stringify(webPauses, null, 2));
    fs.writeFileSync(
      path.join(scenDir, "web_frames.json"),
      JSON.stringify(webPayload.frame_observations, null, 2)
    );
    fs.writeFileSync(path.join(scenDir, "linux_stdout.log"), linuxExit.stdout);
    fs.writeFileSync(path.join(scenDir, "linux_stderr.log"), linuxExit.stderr);

    const linuxReport = JSON.parse(fs.readFileSync(linuxReportPath, "utf8"));
    const linuxSamples = JSON.parse(fs.readFileSync(linuxSamplesPath, "utf8"));
    const linuxTickRecords = parseJsonlFile(linuxTicksPath);
    const commonTicks = analyzeCommonTicks(
      webPayload.tick_samples,
      linuxSamples,
      webPayload.report.confirmed_tick,
      linuxReport.confirmed_tick
    );
    const confirmedTicks = analyzeFinalConfirmedTicks({
      webTickRecords,
      linuxTickRecords,
      webReport: webPayload.report,
      linuxReport,
    });
    fs.writeFileSync(path.join(scenDir, "common_ticks.json"), JSON.stringify(commonTicks, null, 2));
    fs.writeFileSync(path.join(scenDir, "confirmed_ticks.json"), JSON.stringify(confirmedTicks, null, 2));
    if (confirmedTicks.first_diff) {
      fs.writeFileSync(
        path.join(scenDir, "first_diff.json"),
        JSON.stringify(confirmedTicks.first_diff, null, 2)
      );
    }

    const failures = validateWebLinuxCollision(webPayload.report, linuxReport, commonTicks, confirmedTicks);
    return {
      id: "WEB-LINUX-01",
      name: "browser-wasm-linux-collision",
      passed: failures.length === 0,
      duration_ms: Date.now() - startedAt,
      room,
      failures,
      web_peer: webPayload.report,
      linux_peer: linuxReport,
      confirmed_ticks_summary: {
        passed: confirmedTicks.passed,
        min_confirmed_tick: confirmedTicks.min_confirmed_tick,
        checked_ticks: confirmedTicks.checked_ticks,
        missing_ticks_count: confirmedTicks.missing_ticks.length,
        state_hash_matches: confirmedTicks.state_hash_matches,
        extended_state_hash_matches: confirmedTicks.extended_state_hash_matches,
        both_hashes_matches: confirmedTicks.both_hashes_matches,
        hash_mismatches: confirmedTicks.hash_mismatches,
        max_pos_diff_m: confirmedTicks.max_pos_diff_m,
        web_replay_records: confirmedTicks.web_replay_records,
        linux_replay_records: confirmedTicks.linux_replay_records,
        web_provisional_replaced_ticks: confirmedTicks.web_provisional_replaced_ticks,
        linux_provisional_replaced_ticks: confirmedTicks.linux_provisional_replaced_ticks,
        web_records_dropped: confirmedTicks.web_records_dropped,
        linux_records_dropped: confirmedTicks.linux_records_dropped,
        first_diff: confirmedTicks.first_diff,
      },
      provisional_samples_summary: {
        kind: commonTicks.kind,
        provisional_common_tick_count: commonTicks.provisional_common_tick_count,
        provisional_hash_matches: commonTicks.provisional_hash_matches,
        provisional_hash_mismatches: commonTicks.provisional_hash_mismatches,
        max_pos_diff_provisional_m: commonTicks.max_pos_diff_provisional_m,
        last_common_tick: commonTicks.last_common_tick,
        note: commonTicks.note,
      },
    };
  } finally {
    await Promise.all([chrome.cleanup(), stopChild(linuxPeer.child)]);
  }
}

async function runWebLinux02({ webServer, signalingUrl, opts, runDir }) {
  const scenDir = path.join(runDir, "web-linux-02");
  fs.mkdirSync(scenDir, { recursive: true });
  const room = `ly-weblinux-02-${opts.seed}-${Date.now() % 100000}`;
  const webDurationMs = 14000;
  // Keep native peer alive past Web peer completion (accounting for Chrome startup & WASM init).
  const linuxDurationMs = webDurationMs + 4000;
  const linuxReportPath = path.join(scenDir, "linux_peer.json");
  const linuxSamplesPath = path.join(scenDir, "linux_samples.json");
  const linuxTicksPath = path.join(scenDir, "linux_ticks.jsonl");
  const linuxPausesPath = path.join(scenDir, "linux_pauses.json");

  webServer.resetWaiters();
  const startedAt = Date.now();

  const linuxPeer = spawnNativeLinuxPeer({
    name: "linux-peer",
    signalingUrl,
    room,
    opts,
    script: "visibility-linux",
    durationMs: linuxDurationMs,
    outputJson: linuxReportPath,
    samplesJson: linuxSamplesPath,
    ticksJsonl: linuxTicksPath,
    pausesJson: linuxPausesPath,
  });

  const peerUrl =
    `http://127.0.0.1:${webServer.port}/lightyear-web-peer.html` +
    `?name=web-peer&signaling=${encodeURIComponent(signalingUrl)}&room=${encodeURIComponent(room)}` +
    `&sync=${encodeURIComponent(opts.syncMode)}&hz=${opts.tickRateHz}&delay=${opts.inputDelayTicks}` +
    `&window=${opts.predictionWindowTicks}&script=visibility-web&durationMs=${webDurationMs}`;

  const chrome = launchChrome({ url: peerUrl, enableCdp: true });
  const waitBudgetMs = linuxDurationMs + 20000;
  let cdp = null;

  try {
    const cdpWsUrl = await chrome.waitForCdpUrl(12000);
    cdp = await CdpClient.connect(cdpWsUrl, 10000);

    // Wait for real P2P handshake & Ready state before switching tabs.
    const readyInfo = await webServer.waitForReady(15000);
    await sleep(opts.hideDelayMs);

    const { targetInfos } = await cdp.send("Target.getTargets");
    const peerTarget = targetInfos.find(
      (t) => t.type === "page" && typeof t.url === "string" && t.url.includes("lightyear-web-peer.html")
    );
    if (!peerTarget) {
      throw new Error(`Could not locate browser peer tab in CDP targets: ${JSON.stringify(targetInfos)}`);
    }

    // Create and focus a real second foreground tab -> browser hides peer tab and fires visibilitychange(hidden).
    const { targetId: fgTabId } = await cdp.send("Target.createTarget", {
      url: "about:blank",
      background: false,
    });
    await cdp.send("Target.activateTarget", { targetId: fgTabId });
    await sleep(opts.hideDurationMs);

    // Return focus to the peer tab -> browser fires visibilitychange(visible) and resumes rAF.
    await cdp.send("Target.activateTarget", { targetId: peerTarget.targetId });
    await cdp.send("Target.closeTarget", { targetId: fgTabId }).catch(() => {});

    const [webPayload, linuxExit] = await Promise.all([
      webServer.waitForReport(waitBudgetMs),
      linuxPeer.wait(waitBudgetMs),
    ]);

    const webTickRecords = Array.isArray(webPayload.lockstep_tick_records)
      ? webPayload.lockstep_tick_records
      : [];
    const webPauses = Array.isArray(webPayload.lockstep_pauses) ? webPayload.lockstep_pauses : [];

    fs.writeFileSync(path.join(scenDir, "web_peer.json"), JSON.stringify(webPayload.report, null, 2));
    fs.writeFileSync(path.join(scenDir, "web_samples.json"), JSON.stringify(webPayload.tick_samples, null, 2));
    fs.writeFileSync(
      path.join(scenDir, "web_ticks.jsonl"),
      webTickRecords.map((r) => JSON.stringify(r)).join("\n") + (webTickRecords.length ? "\n" : "")
    );
    fs.writeFileSync(path.join(scenDir, "web_pauses.json"), JSON.stringify(webPauses, null, 2));
    fs.writeFileSync(
      path.join(scenDir, "web_frames.json"),
      JSON.stringify(webPayload.frame_observations, null, 2)
    );
    fs.writeFileSync(
      path.join(scenDir, "visibility_events.json"),
      JSON.stringify(webPayload.visibility_events, null, 2)
    );
    fs.writeFileSync(path.join(scenDir, "linux_stdout.log"), linuxExit.stdout);
    fs.writeFileSync(path.join(scenDir, "linux_stderr.log"), linuxExit.stderr);

    const linuxReport = JSON.parse(fs.readFileSync(linuxReportPath, "utf8"));
    const linuxSamples = JSON.parse(fs.readFileSync(linuxSamplesPath, "utf8"));
    const linuxTickRecords = parseJsonlFile(linuxTicksPath);
    const commonTicks = analyzeCommonTicks(
      webPayload.tick_samples,
      linuxSamples,
      webPayload.report.confirmed_tick,
      linuxReport.confirmed_tick
    );
    const confirmedTicks = analyzeFinalConfirmedTicks({
      webTickRecords,
      linuxTickRecords,
      webReport: webPayload.report,
      linuxReport,
    });
    fs.writeFileSync(path.join(scenDir, "common_ticks.json"), JSON.stringify(commonTicks, null, 2));
    fs.writeFileSync(path.join(scenDir, "confirmed_ticks.json"), JSON.stringify(confirmedTicks, null, 2));
    if (confirmedTicks.first_diff) {
      fs.writeFileSync(
        path.join(scenDir, "first_diff.json"),
        JSON.stringify(confirmedTicks.first_diff, null, 2)
      );
    }

    const visAnalysis = analyzeVisibilityRun(webPayload, linuxReport);
    fs.writeFileSync(path.join(scenDir, "visibility_analysis.json"), JSON.stringify(visAnalysis, null, 2));

    const baseFailures = validateWebLinuxCollision(
      webPayload.report,
      linuxReport,
      commonTicks,
      confirmedTicks
    );
    const failures = [...baseFailures, ...visAnalysis.failures];

    return {
      id: "WEB-LINUX-02",
      name: "browser-background-tab-visibility-switch",
      passed: failures.length === 0,
      duration_ms: Date.now() - startedAt,
      room,
      ready_info: readyInfo,
      failures,
      visibility_analysis: visAnalysis,
      web_peer: webPayload.report,
      linux_peer: linuxReport,
      confirmed_ticks_summary: {
        passed: confirmedTicks.passed,
        min_confirmed_tick: confirmedTicks.min_confirmed_tick,
        checked_ticks: confirmedTicks.checked_ticks,
        missing_ticks_count: confirmedTicks.missing_ticks.length,
        state_hash_matches: confirmedTicks.state_hash_matches,
        extended_state_hash_matches: confirmedTicks.extended_state_hash_matches,
        both_hashes_matches: confirmedTicks.both_hashes_matches,
        hash_mismatches: confirmedTicks.hash_mismatches,
        max_pos_diff_m: confirmedTicks.max_pos_diff_m,
        web_replay_records: confirmedTicks.web_replay_records,
        linux_replay_records: confirmedTicks.linux_replay_records,
        web_provisional_replaced_ticks: confirmedTicks.web_provisional_replaced_ticks,
        linux_provisional_replaced_ticks: confirmedTicks.linux_provisional_replaced_ticks,
        web_records_dropped: confirmedTicks.web_records_dropped,
        linux_records_dropped: confirmedTicks.linux_records_dropped,
        first_diff: confirmedTicks.first_diff,
      },
      provisional_samples_summary: {
        kind: commonTicks.kind,
        provisional_common_tick_count: commonTicks.provisional_common_tick_count,
        provisional_hash_matches: commonTicks.provisional_hash_matches,
        provisional_hash_mismatches: commonTicks.provisional_hash_mismatches,
        max_pos_diff_provisional_m: commonTicks.max_pos_diff_provisional_m,
        last_common_tick: commonTicks.last_common_tick,
        note: commonTicks.note,
      },
    };
  } finally {
    if (cdp) cdp.close();
    await Promise.all([chrome.cleanup(), stopChild(linuxPeer.child)]);
  }
}

async function runWebLinuxLockstep({ webServer, signalingUrl, opts, runDir }) {
  const scenDir = path.join(runDir, "web-linux-lockstep");
  fs.mkdirSync(scenDir, { recursive: true });
  const room = `ly-weblinux-lockstep-${opts.seed}-${Date.now() % 100000}`;
  const endTick = Math.max(opts.endTick, Math.floor(opts.tickRateHz * 4));
  const webDurationMs = Math.max(12000, Math.ceil((endTick / opts.tickRateHz) * 1000) + 8000);
  const linuxDurationMs = webDurationMs + 4000;
  const linuxReportPath = path.join(scenDir, "linux_peer.json");
  const linuxSamplesPath = path.join(scenDir, "linux_samples.json");
  const linuxTicksPath = path.join(scenDir, "linux_ticks.jsonl");
  const linuxPausesPath = path.join(scenDir, "linux_pauses.json");

  webServer.resetWaiters();
  const startedAt = Date.now();

  const linuxPeer = spawnNativeLinuxPeer({
    name: "linux-peer",
    signalingUrl,
    room,
    opts,
    script: "web-linux-lockstep-a",
    durationMs: linuxDurationMs,
    outputJson: linuxReportPath,
    samplesJson: linuxSamplesPath,
    seed: opts.seed,
    playerId: "1001",
    endTick,
    ticksJsonl: linuxTicksPath,
    pausesJson: linuxPausesPath,
  });

  const peerUrl =
    `http://127.0.0.1:${webServer.port}/lightyear-web-peer.html` +
    `?name=web-peer&signaling=${encodeURIComponent(signalingUrl)}&room=${encodeURIComponent(room)}` +
    `&sync=lockstep&hz=${opts.tickRateHz}&delay=${opts.inputDelayTicks}&window=0` +
    `&seed=${opts.seed}&playerId=1002&endTick=${endTick}&script=web-linux-lockstep-b&durationMs=${webDurationMs}`;

  const chrome = launchChrome({ url: peerUrl, enableCdp: false });
  const waitBudgetMs = linuxDurationMs + 18000;

  try {
    const [webPayload, linuxExit] = await Promise.all([
      webServer.waitForReport(waitBudgetMs),
      linuxPeer.wait(waitBudgetMs),
    ]);

    const webReport = webPayload.report;
    const webLockstepTicks = Array.isArray(webPayload.lockstep_tick_records)
      ? webPayload.lockstep_tick_records
      : [];
    const webLockstepPauses = Array.isArray(webPayload.lockstep_pauses)
      ? webPayload.lockstep_pauses
      : [];

    fs.writeFileSync(path.join(scenDir, "web_peer.json"), JSON.stringify(webReport, null, 2));
    fs.writeFileSync(
      path.join(scenDir, "web_ticks.jsonl"),
      webLockstepTicks.map((r) => JSON.stringify(r)).join("\n") + (webLockstepTicks.length ? "\n" : "")
    );
    fs.writeFileSync(path.join(scenDir, "web_pauses.json"), JSON.stringify(webLockstepPauses, null, 2));
    fs.writeFileSync(path.join(scenDir, "linux_stdout.log"), linuxExit.stdout);
    fs.writeFileSync(path.join(scenDir, "linux_stderr.log"), linuxExit.stderr);

    const linuxReport = JSON.parse(fs.readFileSync(linuxReportPath, "utf8"));
    const linuxTicksRaw = fs.existsSync(linuxTicksPath) ? fs.readFileSync(linuxTicksPath, "utf8") : "";
    const linuxLockstepTicks = linuxTicksRaw
      .split("\n")
      .map((l) => l.trim())
      .filter(Boolean)
      .map((l) => JSON.parse(l));

    const failures = [];
    if (webReport.error) failures.push(`web error: ${webReport.error}`);
    if (linuxReport.error) failures.push(`linux error: ${linuxReport.error}`);
    if (webReport.final_state !== "Ready") failures.push(`web final_state=${webReport.final_state}`);
    if (linuxReport.final_state !== "Ready") failures.push(`linux final_state=${linuxReport.final_state}`);
    if (webReport.local_player_id !== "1002" || linuxReport.local_player_id_str !== "1001") {
      failures.push(`unexpected player ids: web=${webReport.local_player_id} linux=${linuxReport.local_player_id_str}`);
    }
    if (!arraysEqual(webReport.roster, ["1001", "1002"]) || !arraysEqual(linuxReport.roster_str, ["1001", "1002"])) {
      failures.push(`roster mismatch: web=${JSON.stringify(webReport.roster)} linux=${JSON.stringify(linuxReport.roster_str)}`);
    }
    if (!webReport.initial_state_hash || webReport.initial_state_hash !== linuxReport.initial_state_hash) {
      failures.push(`initial_state_hash mismatch: web=${webReport.initial_state_hash} linux=${linuxReport.initial_state_hash}`);
    }
    if (!webReport.p2p_started || !linuxReport.p2p_started || webReport.p2p_start_tick !== linuxReport.p2p_start_tick || !(webReport.p2p_start_tick > 0)) {
      failures.push(`p2p_start_tick mismatch or zero: web=${webReport.p2p_start_tick} linux=${linuxReport.p2p_start_tick}`);
    }
    if (!(webReport.ch0_rx_packets > 0 && linuxReport.ch0_rx_packets > 0 && webReport.ch1_rx_messages >= 2 && linuxReport.ch1_rx_messages >= 2)) {
      failures.push("missing real ch0/ch1 WebRTC traffic");
    }
    if (webLockstepTicks.length !== endTick || linuxLockstepTicks.length !== endTick) {
      failures.push(`expected ${endTick} contiguous ticks on both peers, got web=${webLockstepTicks.length} linux=${linuxLockstepTicks.length}`);
    }
    if ((webReport.lockstep_tick_records_dropped ?? 0) !== 0 || (linuxReport.lockstep_tick_records_dropped ?? 0) !== 0) {
      failures.push(
        `unexpected dropped tick records: web=${webReport.lockstep_tick_records_dropped} linux=${linuxReport.lockstep_tick_records_dropped}`
      );
    }
    if (
      webReport.sim_unit_steps !== endTick ||
      webReport.sim_physics_steps !== endTick ||
      linuxReport.sim_unit_steps !== endTick ||
      linuxReport.sim_physics_steps !== endTick
    ) {
      failures.push(
        `1:1 sim step counter mismatch: web=(unit=${webReport.sim_unit_steps},phys=${webReport.sim_physics_steps}) linux=(unit=${linuxReport.sim_unit_steps},phys=${linuxReport.sim_physics_steps}) expected=${endTick}`
      );
    }

    let hashMatches = 0;
    let maxPosDiffM = 0;
    let firstDiff = null;
    let minPairDistM = Infinity;
    let finalPairDistM = 0;
    const minLen = Math.min(webLockstepTicks.length, linuxLockstepTicks.length);
    for (let idx = 0; idx < minLen; idx += 1) {
      const wt = webLockstepTicks[idx];
      const lt = linuxLockstepTicks[idx];
      const expectedTick = idx + 1;
      if (wt.gameplay_tick !== expectedTick || lt.gameplay_tick !== expectedTick) {
        failures.push(`non-contiguous gameplay tick at index ${idx}: web=${wt.gameplay_tick} linux=${lt.gameplay_tick}`);
        break;
      }
      if (wt.confirmed_tick !== expectedTick || lt.confirmed_tick !== expectedTick) {
        failures.push(`unconfirmed lockstep tick ${expectedTick}: web=${wt.confirmed_tick} linux=${lt.confirmed_tick}`);
        break;
      }
      if (
        wt.sim_unit_steps !== expectedTick ||
        wt.sim_physics_steps !== expectedTick ||
        lt.sim_unit_steps !== expectedTick ||
        lt.sim_physics_steps !== expectedTick
      ) {
        failures.push(
          `per-tick 1:1 sim step mismatch at tick ${expectedTick}: web=(${wt.sim_unit_steps},${wt.sim_physics_steps}) linux=(${lt.sim_unit_steps},${lt.sim_physics_steps})`
        );
        break;
      }
      const lMap = new Map(lt.snapshot.players.map((p) => [String(p.id), p]));
      let tickMaxDiff = 0;
      for (const wp of wt.snapshot.players) {
        const lp = lMap.get(String(wp.id));
        if (!lp) continue;
        const d = Math.hypot(
          wp.position[0] - lp.position[0],
          wp.position[1] - lp.position[1],
          wp.position[2] - lp.position[2]
        );
        tickMaxDiff = Math.max(tickMaxDiff, d);
      }
      maxPosDiffM = Math.max(maxPosDiffM, tickMaxDiff);
      if (wt.snapshot.players.length === 2) {
        const p0 = wt.snapshot.players[0];
        const p1 = wt.snapshot.players[1];
        const dist = Math.hypot(p0.position[0] - p1.position[0], p0.position[2] - p1.position[2]);
        minPairDistM = Math.min(minPairDistM, dist);
        finalPairDistM = dist;
      }
      if (wt.state_hash === lt.state_hash) {
        hashMatches += 1;
      } else if (!firstDiff) {
        firstDiff = {
          gameplay_tick: expectedTick,
          web_hash: wt.state_hash,
          linux_hash: lt.state_hash,
          max_pos_diff_m: Number(tickMaxDiff.toFixed(6)),
          web_players: wt.snapshot.players,
          linux_players: lt.snapshot.players,
        };
      }
    }
    if (firstDiff) {
      failures.push(
        `bit-exact Lockstep hash divergence at tick ${firstDiff.gameplay_tick}: web=${firstDiff.web_hash.slice(0, 12)} linux=${firstDiff.linux_hash.slice(0, 12)} max_pos_diff=${firstDiff.max_pos_diff_m}m`
      );
      fs.writeFileSync(path.join(scenDir, "first_diff.json"), JSON.stringify(firstDiff, null, 2));
    }
    if (!(webReport.unit_contact_ticks > 0 && webReport.unit_contact_ticks === linuxReport.unit_contact_ticks)) {
      failures.push(`expected identical positive Avian contact ticks: web=${webReport.unit_contact_ticks} linux=${linuxReport.unit_contact_ticks}`);
    }
    if (!(finalPairDistM >= minPairDistM + 1.0)) {
      failures.push(`expected post-collision separation >= 1.0m, got min=${minPairDistM.toFixed(2)}m final=${finalPairDistM.toFixed(2)}m`);
    }

    const comparison = {
      end_tick: endTick,
      web_tick_count: webLockstepTicks.length,
      linux_tick_count: linuxLockstepTicks.length,
      bit_exact_hash_matches: hashMatches,
      hash_mismatches: minLen - hashMatches,
      max_pos_diff_m: Number(maxPosDiffM.toFixed(6)),
      min_pair_dist_m: Number(minPairDistM.toFixed(4)),
      final_pair_dist_m: Number(finalPairDistM.toFixed(4)),
      unit_contact_ticks: { web: webReport.unit_contact_ticks, linux: linuxReport.unit_contact_ticks },
      first_diff: firstDiff,
    };
    fs.writeFileSync(path.join(scenDir, "lockstep_comparison.json"), JSON.stringify(comparison, null, 2));

    return {
      id: "WEB-LINUX-LOCKSTEP",
      name: "browser-wasm-linux-strict-lockstep",
      passed: failures.length === 0,
      duration_ms: Date.now() - startedAt,
      room,
      failures,
      comparison,
      web_peer: webReport,
      linux_peer: linuxReport,
    };
  } finally {
    await Promise.all([chrome.cleanup(), stopChild(linuxPeer.child)]);
  }
}

function runSelfTests() {
  const mkRec = (tick, stateHash, extHash, { isReplay = false, posX = tick } = {}) => ({
    gameplay_tick: tick,
    network_tick: 100 + tick,
    sim_unit_steps: tick,
    sim_physics_steps: tick,
    confirmed_tick: tick,
    state_hash: stateHash,
    extended_state_hash: extHash,
    is_replay: isReplay,
    is_provisional: !isReplay,
    inputs_by_player: { "1001": { held: { forward: 0, strafe: 0, turn: 0, world_relative: false }, orders: [] } },
    applied_orders: [],
    snapshot: {
      tick,
      players: [
        { id: "1001", position: [posX, 0.5, 0], velocity: [0, 0, 0], yaw: 0 },
        { id: "1002", position: [-posX, 0.5, 0], velocity: [0, 0, 0], yaw: 0 },
      ],
    },
  });

  const mkSample = (tick, stateHash, confirmedTick, posX = tick) => ({
    calculated_tick: tick,
    confirmed_tick: confirmedTick,
    state_hash: stateHash,
    players: [
      { id: "1001", position: [posX, 0.5, 0] },
      { id: "1002", position: [-posX, 0.5, 0] },
    ],
  });

  const baseWebReport = {
    error: null,
    final_state: "Ready",
    local_player_id: "1002",
    roster: ["1001", "1002"],
    initial_state_hash: "init-hash",
    ch1_handshake_complete: true,
    p2p_started: true,
    p2p_start_tick: 100,
    ch0_tx_packets: 10,
    ch0_rx_packets: 10,
    ch1_tx_messages: 3,
    ch1_rx_messages: 3,
    local_displacement_m: 3.0,
    remote_displacement_m: 3.0,
    unit_contact_ticks: 2,
    unit_contact_events: 1,
    calculated_tick: 4,
    confirmed_tick: 3,
    lockstep_tick_records_dropped: 0,
  };
  const baseLinuxReport = {
    ...baseWebReport,
    local_player_id: 1001,
    local_player_id_str: "1001",
    roster_str: ["1001", "1002"],
    confirmed_tick: 4,
  };

  // 1. Positive post-replay case: tick 2 diverges provisionally on Linux, then replays (is_replay=true)
  //    to match Web on BOTH state_hash and extended_state_hash across 1..=3.
  {
    const webTicks = [
      mkRec(1, "s1", "e1"),
      mkRec(2, "s2-final", "e2-final"),
      mkRec(3, "s3", "e3"),
    ];
    const linuxTicks = [
      mkRec(1, "s1", "e1"),
      mkRec(2, "s2-provisional-wrong", "e2-provisional-wrong", { isReplay: false, posX: 9.0 }),
      mkRec(3, "s3-provisional-wrong", "e3-provisional-wrong", { isReplay: false }),
      mkRec(2, "s2-final", "e2-final", { isReplay: true, posX: 2 }),
      mkRec(3, "s3", "e3", { isReplay: true }),
      mkRec(4, "s4", "e4"),
    ];
    const confirmed = analyzeFinalConfirmedTicks({
      webTickRecords: webTicks,
      linuxTickRecords: linuxTicks,
      webReport: baseWebReport,
      linuxReport: baseLinuxReport,
    });
    assert.equal(confirmed.passed, true, `expected post-replay PASS, got ${JSON.stringify(confirmed.failures)}`);
    assert.equal(confirmed.min_confirmed_tick, 3);
    assert.equal(confirmed.both_hashes_matches, 3);
    assert.equal(confirmed.linux_replay_records, 2);
    assert.deepEqual(confirmed.linux_provisional_replaced_ticks, [2, 3]);
    assert.equal(confirmed.first_diff, null);

    // Provisional first-observed samples stay transparently separated from the confirmed verdict.
    const provisional = analyzeCommonTicks(
      [mkSample(1, "s1", 1), mkSample(2, "s2-final", 2, 2), mkSample(3, "s3", 3)],
      [mkSample(1, "s1", 1), mkSample(2, "s2-provisional-wrong", 1, 9.0), mkSample(3, "s3", 3)],
      3,
      4
    );
    assert.equal(provisional.kind, "provisional_first_observed_samples");
    assert.equal(provisional.provisional_hash_mismatches, 1);
    assert.equal("confirmed_common_hash_matches" in provisional, false);
    const valFailures = validateWebLinuxCollision(baseWebReport, baseLinuxReport, provisional, confirmed);
    assert.deepEqual(valFailures, []);
  }

  // 2. Negative case: stale provisional mismatch NOT replaced by replay -> FAIL at T=2.
  {
    const confirmed = analyzeFinalConfirmedTicks({
      webTickRecords: [mkRec(1, "s1", "e1"), mkRec(2, "s2-final", "e2-final"), mkRec(3, "s3", "e3")],
      linuxTickRecords: [
        mkRec(1, "s1", "e1"),
        mkRec(2, "s2-provisional-wrong", "e2-provisional-wrong", { posX: 2.5 }),
        mkRec(3, "s3", "e3"),
      ],
      webReport: baseWebReport,
      linuxReport: baseLinuxReport,
    });
    assert.equal(confirmed.passed, false);
    assert.equal(confirmed.first_diff?.gameplay_tick, 2);
    assert.equal(confirmed.first_diff?.state_hash_equal, false);
    assert.equal(confirmed.first_diff?.extended_state_hash_equal, false);
  }

  // 3. Negative case: state_hash matches, ONLY extended_state_hash diverges at T=3 -> FAIL at T=3.
  {
    const confirmed = analyzeFinalConfirmedTicks({
      webTickRecords: [mkRec(1, "s1", "e1"), mkRec(2, "s2", "e2"), mkRec(3, "s3", "e3-web")],
      linuxTickRecords: [mkRec(1, "s1", "e1"), mkRec(2, "s2", "e2"), mkRec(3, "s3", "e3-linux")],
      webReport: baseWebReport,
      linuxReport: baseLinuxReport,
    });
    assert.equal(confirmed.passed, false);
    assert.equal(confirmed.state_hash_matches, 3);
    assert.equal(confirmed.extended_state_hash_matches, 2);
    assert.equal(confirmed.first_diff?.gameplay_tick, 3);
    assert.equal(confirmed.first_diff?.state_hash_equal, true);
    assert.equal(confirmed.first_diff?.extended_state_hash_equal, false);
  }

  // 4. Negative case: gap in 1..=minConfirmed (missing tick 2) -> FAIL.
  {
    const confirmed = analyzeFinalConfirmedTicks({
      webTickRecords: [mkRec(1, "s1", "e1"), mkRec(3, "s3", "e3")],
      linuxTickRecords: [mkRec(1, "s1", "e1"), mkRec(2, "s2", "e2"), mkRec(3, "s3", "e3")],
      webReport: baseWebReport,
      linuxReport: baseLinuxReport,
    });
    assert.equal(confirmed.passed, false);
    assert.equal(confirmed.missing_ticks.length, 1);
    assert.equal(confirmed.missing_ticks[0].gameplay_tick, 2);
  }

  // 5. Negative case: dropped tick records reported -> FAIL even if remaining ticks match.
  {
    const confirmed = analyzeFinalConfirmedTicks({
      webTickRecords: [mkRec(1, "s1", "e1"), mkRec(2, "s2", "e2"), mkRec(3, "s3", "e3")],
      linuxTickRecords: [mkRec(1, "s1", "e1"), mkRec(2, "s2", "e2"), mkRec(3, "s3", "e3")],
      webReport: { ...baseWebReport, lockstep_tick_records_dropped: 1 },
      linuxReport: baseLinuxReport,
    });
    assert.equal(confirmed.passed, false);
    assert.ok(confirmed.failures.some((f) => f.includes("dropped")));
  }

  // 6. Negative case: empty / zero confirmed coverage -> FAIL.
  {
    const confirmed = analyzeFinalConfirmedTicks({
      webTickRecords: [mkRec(1, "s1", "e1")],
      linuxTickRecords: [mkRec(1, "s1", "e1")],
      webReport: { ...baseWebReport, confirmed_tick: 0 },
      linuxReport: baseLinuxReport,
    });
    assert.equal(confirmed.passed, false);
    assert.ok(confirmed.failures.some((f) => f.includes("empty confirmed tick coverage")));
  }

  // 7. Negative case: validateWebLinuxCollision MUST fail when confirmedTicks fails, even if
  //    movement, collision, and provisional samples look clean.
  {
    const badConfirmed = analyzeFinalConfirmedTicks({
      webTickRecords: [mkRec(1, "s1", "e1"), mkRec(2, "s2-a", "e2-a"), mkRec(3, "s3", "e3")],
      linuxTickRecords: [mkRec(1, "s1", "e1"), mkRec(2, "s2-b", "e2-b"), mkRec(3, "s3", "e3")],
      webReport: baseWebReport,
      linuxReport: baseLinuxReport,
    });
    const cleanProvisional = analyzeCommonTicks(
      [mkSample(1, "s1", 1), mkSample(2, "s2-a", 2), mkSample(3, "s3", 3)],
      [mkSample(1, "s1", 1), mkSample(2, "s2-a", 2), mkSample(3, "s3", 3)],
      3,
      4
    );
    const valFailures = validateWebLinuxCollision(
      baseWebReport,
      baseLinuxReport,
      cleanProvisional,
      badConfirmed
    );
    assert.ok(valFailures.length > 0, "expected validateWebLinuxCollision to fail on confirmed divergence");
    assert.ok(valFailures.some((f) => f.includes("T=2")));
  }

  console.log("  [PASS] web-linux confirmed-ticks verifier self-tests (7/7: post-replay positive + 6 negative cases)");
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.selfTest) {
    runSelfTests();
    return;
  }

  for (const [label, filePath, hint] of [
    ["WASM lightyear pkg", path.join(wasmPkgDir, "sr2_app_web_lightyear.js"), "just wasm-lightyear"],
    ["sr2-signaling binary", signalingBin, "cargo build --locked -p sr2-networking --bin sr2-signaling"],
    [
      "sr2-p2p-harness binary (net-lightyear)",
      harnessBin,
      "cargo build --locked -p sr2-p2p-harness --no-default-features --features net-lightyear",
    ],
  ]) {
    if (!fs.existsSync(filePath)) {
      throw new Error(`Missing ${label} at ${filePath}. Build it first with: ${hint}`);
    }
  }

  const runId = `web-linux-${Math.floor(Date.now() / 1000)}-${process.pid}`;
  const runDir = path.join(opts.artifactsRoot, runId);
  fs.mkdirSync(runDir, { recursive: true });

  const runConfig = {
    run_id: runId,
    timestamp_utc: new Date().toISOString(),
    browser: "google-chrome (--headless=new, sandbox enabled, temp profile)",
    sync_mode: opts.syncMode,
    tick_rate_hz: opts.tickRateHz,
    input_delay_ticks: opts.inputDelayTicks,
    prediction_window_ticks: opts.predictionWindowTicks,
    hide_delay_ms: opts.hideDelayMs,
    hide_duration_ms: opts.hideDurationMs,
    wasm_pkg_dir: path.relative(repoRoot, wasmPkgDir),
  };
  fs.writeFileSync(path.join(runDir, "config.json"), JSON.stringify(runConfig, null, 2));

  const signaling = await spawnSignalingServer();
  const webServer = await startLocalWebServer();
  const results = [];

  console.log(
    `=== SR2 Web WASM <-> Native Linux Lightyear+Avian Suite [sync=${opts.syncMode} hz=${opts.tickRateHz} delay=${opts.inputDelayTicks} window=${opts.predictionWindowTicks}] ===`
  );
  console.log(`Signaling: ${signaling.url} | Static: http://127.0.0.1:${webServer.port}`);

  try {
    const defaultScenarios =
      opts.syncMode === "lockstep"
        ? [{ id: "WEB-LINUX-LOCKSTEP", fn: runWebLinuxLockstep }]
        : [
            { id: "WEB-LINUX-01", fn: runWebLinux01 },
            { id: "WEB-LINUX-02", fn: runWebLinux02 },
          ];
    const allScenarios = [
      { id: "WEB-LINUX-01", fn: runWebLinux01 },
      { id: "WEB-LINUX-02", fn: runWebLinux02 },
      { id: "WEB-LINUX-LOCKSTEP", fn: runWebLinuxLockstep },
    ];
    const scenarios = opts.scenario
      ? allScenarios.filter((s) => s.id === opts.scenario)
      : defaultScenarios;

    if (scenarios.length === 0) {
      throw new Error(`No scenario matched --scenario ${opts.scenario}`);
    }

    for (const s of scenarios) {
      try {
        const res = await s.fn({ webServer, signalingUrl: signaling.url, opts, runDir });
        results.push(res);
        const tag = res.passed ? "PASS" : "FAIL";
        if (res.id === "WEB-LINUX-LOCKSTEP") {
          const w = res.web_peer;
          const l = res.linux_peer;
          const c = res.comparison;
          console.log(
            `  [${tag}] ${res.id} (${res.duration_ms} ms) — ticks=(${c.web_tick_count},${c.linux_tick_count})/${c.end_tick} ` +
              `hash_eq=${c.bit_exact_hash_matches}/${c.end_tick} mismatches=${c.hash_mismatches} max_pos_diff=${c.max_pos_diff_m}m ` +
              `contacts=(${w.unit_contact_ticks},${l.unit_contact_ticks}) dist=(min=${c.min_pair_dist_m}m->final=${c.final_pair_dist_m}m) ` +
              `pauses=(web=${w.lockstep_pause_count}/${w.lockstep_total_pause_ms}ms,linux=${l.lockstep_pause_count}/${l.lockstep_total_pause_ms}ms)`
          );
        } else if (res.id === "WEB-LINUX-01") {
          const w = res.web_peer;
          const l = res.linux_peer;
          const cf = res.confirmed_ticks_summary;
          const ps = res.provisional_samples_summary;
          console.log(
            `  [${tag}] ${res.id} (${res.duration_ms} ms) — roster_match=true start_tick=(${w.p2p_start_tick},${l.p2p_start_tick}) ` +
              `disp_web=(${w.local_displacement_m.toFixed(2)}m,${w.remote_displacement_m.toFixed(2)}m) ` +
              `disp_linux=(${l.local_displacement_m.toFixed(2)}m,${l.remote_displacement_m.toFixed(2)}m) ` +
              `contacts=(${w.unit_contact_ticks},${l.unit_contact_ticks}) ` +
              `confirmed=(${w.confirmed_tick},${l.confirmed_tick}) ` +
              `final_confirmed=${cf.both_hashes_matches}/${cf.min_confirmed_tick} (state=${cf.state_hash_matches},ext=${cf.extended_state_hash_matches},max_diff=${cf.max_pos_diff_m}m,replays=web:${cf.web_replay_records}/linux:${cf.linux_replay_records},drops=${cf.web_records_dropped}/${cf.linux_records_dropped}) ` +
              `provisional_samples=${ps.provisional_hash_matches}/${ps.provisional_common_tick_count}`
          );
        } else {
          const v = res.visibility_analysis;
          const cf = res.confirmed_ticks_summary;
          console.log(
            `  [${tag}] ${res.id} (${res.duration_ms} ms) — hidden=${v.hidden_duration_ms}ms max_raf_gap=${v.max_raf_gap_ms}ms ` +
              `raf_frames=(before=${v.frames_before_hide},hidden=${v.frames_during_hide},after=${v.frames_after_visible}) ` +
              `ticks=(before=${v.tick_before_hide},return=${v.tick_at_return},final=${v.tick_final}) ` +
              `conf=(before=${v.confirmed_before_hide},return=${v.confirmed_at_return},final=${v.confirmed_final}) ` +
              `final_confirmed=${cf.both_hashes_matches}/${cf.min_confirmed_tick} (state=${cf.state_hash_matches},ext=${cf.extended_state_hash_matches},max_diff=${cf.max_pos_diff_m}m,replays=web:${cf.web_replay_records}/linux:${cf.linux_replay_records},drops=${cf.web_records_dropped}/${cf.linux_records_dropped}) ` +
              `ch0_rx=(before=${v.ch0_rx_before_hide},return=${v.ch0_rx_at_return},final=${v.ch0_rx_final}) ` +
              `preserved=${v.connection_preserved}`
          );
        }
        if (!res.passed) {
          console.log(`    Failures: ${res.failures.join("; ")}`);
        }
      } catch (err) {
        results.push({
          id: s.id,
          passed: false,
          duration_ms: 0,
          failures: [String(err?.stack || err)],
        });
        console.log(`  [FAIL] ${s.id} — ${String(err?.message || err)}`);
      }
    }
  } finally {
    await webServer.close();
    await stopChild(signaling.child);
  }

  const passed = results.filter((r) => r.passed).length;
  const failed = results.length - passed;
  const summary = {
    ...runConfig,
    passed,
    failed,
    results,
  };
  const summaryPath = path.join(runDir, "summary.json");
  fs.writeFileSync(summaryPath, JSON.stringify(summary, null, 2));

  console.log(`Artifacts saved to: ${path.relative(repoRoot, runDir)}`);
  console.log(`Summary: ${passed} passed, ${failed} failed`);

  if (failed > 0) {
    process.exit(1);
  }
}

if (path.resolve(process.argv[1] || "") === import.meta.filename) {
  main().catch((err) => {
    console.error(err);
    process.exit(1);
  });
}
