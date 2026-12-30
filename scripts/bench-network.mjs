#!/usr/bin/env node
// Phase 1.6 Task 1.6.6 — Unified multi-process comparative benchmark orchestrator,
// independent journal verifier, budget evaluator, offline re-analyzer, and self-tests.
//
// Owns ONLY process lifetime, start/finish barriers, and independent observation/verification.
// Never simulates physics or substitutes fake confirmations/metrics.

import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

const ROOT = path.resolve(import.meta.dirname, "..");

// Frozen pre-benchmark working budgets (docs/PHASE1_6_BENCHMARK.md §2 — DO NOT ALTER).
export const WORKING_BUDGETS = Object.freeze({
  direct_control_local_p95_ms: 85.0,
  rts_order_local_p95_ms: 150.0,
  confirmation_p95_ms: 250.0,
  step_plus_save_tick_fraction: 1.0 / 3.0,
  rollback_replay_frame_p95_ms: 8.0,
  history_memory_max_bytes: 32 * 1024 * 1024, // 32 MiB/peer
  outbound_app_kib_s_max: 256.0, // 256 KiB/s/peer
  budget_profiles: ["local", "good", "normal"],
  stress_profiles: ["poor", "extreme"],
});

// Phase 1.5 motion tolerances (tools/p2p-harness/src/assertions.rs — evaluated separately for Reference).
export const PHASE15_TOLERANCES = Object.freeze({
  motion_pos_err_m: 0.75,
  motion_vel_p95_err_mps: 0.50,
  motion_yaw_err_rad: 0.35,
  min_snapshot_coverage: 0.95,
});

export const EXPECTED_ARENA_PHYSICS = Object.freeze({
  arena_half_extent: 24.0,
  cube_half_extent: 0.6,
  move_speed: 9.5,
  accel: 42.0,
  turn_speed: 2.6,
  auto_align_speed: 10.0,
  move_target_arrival_radius: 0.35,
});

export const NETWORK_PROFILES = Object.freeze({
  local: { one_way_delay_ms: 0, jitter_ms: 0, loss_percent: 0.0 },
  good: { one_way_delay_ms: 25, jitter_ms: 5, loss_percent: 0.0 },
  normal: { one_way_delay_ms: 60, jitter_ms: 15, loss_percent: 0.5 },
  poor: { one_way_delay_ms: 150, jitter_ms: 50, loss_percent: 2.0 },
  extreme: { one_way_delay_ms: 300, jitter_ms: 100, loss_percent: 5.0 },
});

export function computeDistribution(values, unit) {
  const clean = values.filter((v) => typeof v === "number" && Number.isFinite(v));
  if (clean.length === 0) {
    return { n: 0, mean: null, p50: null, p95: null, p99: null, max: null, unit };
  }
  const sorted = [...clean].sort((a, b) => a - b);
  const sum = sorted.reduce((acc, v) => acc + v, 0);
  const pct = (q) => {
    const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil(q * sorted.length) - 1));
    return sorted[idx];
  };
  return {
    n: sorted.length,
    mean: sum / sorted.length,
    p50: pct(0.5),
    p95: pct(0.95),
    p99: pct(0.99),
    max: sorted[sorted.length - 1],
    unit,
  };
}

function wrapPi(rad) {
  let a = rad;
  while (a > Math.PI) a -= 2 * Math.PI;
  while (a < -Math.PI) a += 2 * Math.PI;
  return a;
}

function approxEq(a, b, eps = 1e-4) {
  return typeof a === "number" && typeof b === "number" && Number.isFinite(a) && Number.isFinite(b) && Math.abs(a - b) <= eps;
}

function exactIdString(obj, numKey = "id", strKey = "id_str") {
  if (!obj || typeof obj !== "object") return null;
  if (typeof obj[strKey] === "string" && /^\d+$/.test(obj[strKey])) return obj[strKey];
  if (typeof obj[numKey] === "string" && /^\d+$/.test(obj[numKey])) return obj[numKey];
  if (typeof obj[numKey] === "number" && Number.isSafeInteger(obj[numKey]) && obj[numKey] >= 0) {
    return String(obj[numKey]);
  }
  return null;
}

function exactIdArray(obj, numKey, strKey) {
  if (!obj || typeof obj !== "object") return null;
  if (Array.isArray(obj[strKey]) && obj[strKey].every((v) => typeof v === "string" && /^\d+$/.test(v))) {
    return [...obj[strKey]];
  }
  if (Array.isArray(obj[numKey])) {
    const out = [];
    for (const v of obj[numKey]) {
      if (typeof v === "string" && /^\d+$/.test(v)) out.push(v);
      else if (typeof v === "number" && Number.isSafeInteger(v) && v >= 0) out.push(String(v));
      else return null; // Reject unsafe u64 precision loss!
    }
    return out;
  }
  return null;
}

function sortNumericStrings(arr) {
  return [...arr].sort((a, b) => {
    const ba = BigInt(a);
    const bb = BigInt(b);
    return ba < bb ? -1 : ba > bb ? 1 : 0;
  });
}

function isZeroInput(inp) {
  return Boolean(inp) && inp.forward === 0 && inp.strafe === 0 && inp.turn === 0;
}

/**
 * Generates an identical, deterministic 5-second mixed Direct-Control + RTS scenario for N peers.
 *
 * Fixed wall-clock schedule with diverse sub-tick phases across 15 / 30 / 60 Hz
 * (docs/PHASE1_6_BENCHMARK.md §8):
 *   at_ms    = fixed wall-clock timestamp (NEVER snapped to a tick boundary!)
 *   tick     = floor(at_ms * hz / 1000) + 1 + delay  (strictly next executable tick + delay)
 *   end_tick = floor(duration_ms * hz / 1000)        (identical duration regardless of delay)
 *
 * Phase 1 (327..1512 ms): 4 direct-control movement changes.
 * Reset   (1667 ms):      explicit zero-input tick strictly before RTS so MoveTo is never cancelled.
 * Phase 2 (1813..3389 ms): 6 one-shot RTS MoveTo orders to well-separated arena waypoints.
 * Phase 3 (3717..4589 ms): 3 direct-control changes + final stop before 4600 ms.
 */
export function buildScenarioScript({ peers, hz, delay, durationMs = 5000, seed = 12345 }) {
  const dur = Math.max(4000, Math.min(6000, durationMs));
  const rawSchedule = [
    // Phase 1: Regular direct-control held movement changes (diverse sub-tick phases across 15/30/60 Hz)
    { tMs: 327, kind: "direct", phase: 0 },
    { tMs: 701, kind: "direct", phase: 1 },
    { tMs: 1183, kind: "direct", phase: 2 },
    { tMs: 1512, kind: "direct", phase: 3 },
    // Explicit zero-input release on its own tick BEFORE RTS phase so held input never cancels MoveTo
    { tMs: 1667, kind: "stop", phase: 0 },
    // Phase 2: 6 one-shot RTS MoveTo orders (1800..3400 ms) with held input == 0
    { tMs: 1813, kind: "rts", phase: 0 },
    { tMs: 2129, kind: "rts", phase: 1 },
    { tMs: 2441, kind: "rts", phase: 2 },
    { tMs: 2759, kind: "rts", phase: 3 },
    { tMs: 3073, kind: "rts", phase: 4 },
    { tMs: 3389, kind: "rts", phase: 5 },
    // Phase 3: 3 direct-control changes + final stop (<= 4600 ms)
    { tMs: 3717, kind: "direct", phase: 4 },
    { tMs: 4029, kind: "direct", phase: 5 },
    { tMs: 4343, kind: "direct", phase: 6 },
    { tMs: 4589, kind: "stop", phase: 7 },
  ].filter((e) => e.tMs <= dur - 350);

  const directPatterns = [
    { forward: 1, strafe: 0, turn: 0, world_relative: true },
    { forward: 1, strafe: 1, turn: 0, world_relative: true },
    { forward: 0, strafe: -1, turn: 0, world_relative: true },
    { forward: -1, strafe: 1, turn: 0, world_relative: true },
    { forward: -1, strafe: 0, turn: 0, world_relative: true },
    { forward: 0, strafe: 1, turn: 0, world_relative: true },
    { forward: 1, strafe: -1, turn: 0, world_relative: true },
  ];
  const zeroInput = { forward: 0, strafe: 0, turn: 0, world_relative: true };
  const endTick = Math.floor((dur * hz) / 1000);

  const actions = [];
  for (let slot = 0; slot < peers; slot++) {
    const signX = slot % 2 === 0 ? 1 : -1;
    const signZ = slot % 3 === 0 ? 1 : -1;
    const peerActions = [];
    let prevTick = delay;
    let rtsSeq = 1;

    const waypoints = [
      [signX * 7.5, signZ * 5.5],
      [-signX * (6.0 + slot * 0.8), signZ * (8.0 - slot * 0.5)],
      [signX * (8.5 - slot * 0.6), -signZ * (4.5 + slot * 0.7)],
      [-signX * (4.5 + slot * 0.5), -signZ * (7.5 - slot * 0.4)],
      [signX * (2.0 + slot * 0.4), signZ * (2.0 + slot * 0.3)],
      [-signX * (8.0 - slot * 0.5), -signZ * (2.5 + slot * 0.6)],
    ];

    for (const ev of rawSchedule) {
      const at_ms = ev.tMs;
      const tick = Math.floor((at_ms * hz) / 1000) + 1 + delay;
      if (tick <= prevTick) {
        throw new Error(
          `scenario schedule tick collision at at_ms=${at_ms} hz=${hz} delay=${delay}: tick=${tick} <= prev=${prevTick}`
        );
      }
      if (tick >= endTick) {
        throw new Error(
          `scenario action at at_ms=${at_ms} maps to tick=${tick} >= end_tick=${endTick} (hz=${hz} delay=${delay})`
        );
      }
      prevTick = tick;

      if (ev.kind === "direct") {
        const pat = directPatterns[(ev.phase + slot) % directPatterns.length];
        peerActions.push({
          at_ms,
          tick,
          input: {
            forward: pat.forward * signZ,
            strafe: pat.strafe * signX,
            turn: 0,
            world_relative: true,
          },
          order: null,
        });
      } else if (ev.kind === "stop") {
        peerActions.push({
          at_ms,
          tick,
          input: zeroInput,
          order: null,
        });
      } else if (ev.kind === "rts") {
        const orderId = (slot + 1) * 1000 + rtsSeq++;
        const target = waypoints[ev.phase % waypoints.length];
        peerActions.push({
          at_ms,
          tick,
          input: null,
          order: [orderId, target],
        });
      }
    }
    actions.push(peerActions);
  }

  return {
    duration_ms: dur,
    seed,
    hz,
    delay,
    end_tick: endTick,
    time_to_tick_formula: "at_ms=fixed_wall_ms; tick=floor(at_ms*hz/1000)+1+delay; end_tick=floor(duration_ms*hz/1000)",
    actions,
  };
}

function readJsonChecked(file) {
  if (!fs.existsSync(file)) return { data: null, error: `missing ${path.basename(file)}` };
  try {
    return { data: JSON.parse(fs.readFileSync(file, "utf8")), error: null };
  } catch (err) {
    return { data: null, error: `malformed JSON in ${path.basename(file)}: ${err.message}` };
  }
}

function readJsonlChecked(file) {
  if (!fs.existsSync(file)) return { records: [], parseError: `missing ${path.basename(file)}` };
  const raw = fs.readFileSync(file, "utf8").trim();
  if (!raw) return { records: [], parseError: null };
  const records = [];
  const lines = raw.split("\n");
  for (let i = 0; i < lines.length; i++) {
    const l = lines[i].trim();
    if (!l) continue;
    try {
      records.push(JSON.parse(l));
    } catch (err) {
      return { records, parseError: `${path.basename(file)}:${i + 1}: ${err.message}` };
    }
  }
  return { records, parseError: null };
}

function gitMetadata() {
  try {
    const sha = execFileSync("git", ["rev-parse", "--short=12", "HEAD"], { cwd: ROOT, encoding: "utf8" }).trim();
    const dirty = execFileSync("git", ["status", "--porcelain"], { cwd: ROOT, encoding: "utf8" }).trim().length > 0;
    return { sha, dirty };
  } catch {
    return { sha: "unknown", dirty: true };
  }
}

function deepEqualJson(a, b) {
  return JSON.stringify(a) === JSON.stringify(b);
}

/**
 * Pure offline analyzer/verifier for a single saved benchmark iteration directory.
 * Verifies process exits, non-empty artifacts & telemetry, physical parameters, exact u64 IDs,
 * RTS MoveTo execution, extra unit movement, Lightyear bit-exact parity or Reference sim_tick
 * inter-peer deviation + separate Phase 1.5 tolerance check, and strictly separate budget verdict.
 */
export function analyzeIterationDir(iterDir, { deferNetemProof = false, deferProcessExits = false } = {}) {
  const cfgPath = path.join(iterDir, "config.json");
  const parsedCfg = readJsonChecked(cfgPath);
  if (parsedCfg.error || !parsedCfg.data) {
    return {
      iter_dir: iterDir,
      correctness_passed: false,
      budget_applicable: false,
      budget_passed: false,
      failures: [parsedCfg.error || `missing ${cfgPath}`],
      budget_violations: [],
      first_diff: null,
      peers: [],
      worst_peer: {},
    };
  }

  const cfg = parsedCfg.data;
  const failures = [];
  const budgetViolations = [];
  let firstDiff = null;

  const isReference = cfg.provider === "reference" || cfg.sync === "state-sync";
  const isRollback = cfg.sync === "rollback";
  const budgetApplicable = WORKING_BUDGETS.budget_profiles.includes(cfg.profile);
  const tickPeriodMs = 1000.0 / cfg.hz;
  const stepSaveBudgetMs = tickPeriodMs * WORKING_BUDGETS.step_plus_save_tick_fraction;

  // 1. Check recorded child process exit codes (never mask non-zero exits or SIGKILL!).
  let processExits = null;
  if (!deferProcessExits) {
    const parsedExits = readJsonChecked(path.join(iterDir, "process-exits.json"));
    if (parsedExits.error) {
      failures.push(`process exit proof invalid: ${parsedExits.error}`);
    } else {
      processExits = parsedExits.data;
      if (!Array.isArray(processExits.peers) || processExits.peers.length !== cfg.peers) {
        failures.push(
          `process-exits.json peer count=${processExits.peers?.length ?? 0} != expected ${cfg.peers}`
        );
      } else {
        for (const pe of processExits.peers) {
          if (pe.exit_code !== 0 || pe.killed_by_harness || !pe.exited) {
            failures.push(
              `peer ${pe.slot} abnormal exit: exit_code=${pe.exit_code} signal=${pe.signal} killed=${pe.killed_by_harness} exited=${pe.exited}`
            );
          }
        }
      }
      if (processExits.signaling_started === false) {
        failures.push("sr2-signaling did not start cleanly");
      }
    }
  }

  // 2. Verify netem proof if impairment == "netem" (deferred only inside the inner namespace run).
  let netemProof = null;
  if (cfg.impairment === "netem" && !deferNetemProof) {
    const parsedNetem = readJsonChecked(path.join(iterDir, "netem", "netem.json"));
    if (parsedNetem.error) {
      failures.push(`netem proof error: ${parsedNetem.error}`);
    } else {
      netemProof = parsedNetem.data;
      if (!netemProof.observed || netemProof.harnessExit !== 0) {
        failures.push(
          `netem proof failed: packets=${netemProof.packets} drops=${netemProof.drops} harnessExit=${netemProof.harnessExit}`
        );
      }
    }
    const wrapperExit = readJsonChecked(path.join(iterDir, "netem", "netem-wrapper-exit.json"));
    if (wrapperExit.error) {
      failures.push(`netem wrapper exit missing: ${wrapperExit.error}`);
    } else if (wrapperExit.data.exit_code !== 0) {
      failures.push(`netem-p2p.sh exited with code ${wrapperExit.data.exit_code}`);
    }
  }

  // 3. Load and validate all peer artifacts (ready, report, ticks, frames, timeline).
  const peerReports = [];
  const peerFinalTicks = []; // Lightyear: Map<gameplay_tick, rec>; Reference: Map<rel_tick, rec>
  const peerSimTicks = []; // Reference: Map<sim_tick, rec>
  const expectedLightyearRosterStr = Array.from({ length: cfg.peers }, (_, idx) => String(1001 + idx));

  for (let i = 0; i < cfg.peers; i++) {
    const readyPath = path.join(iterDir, `peer-${i}-ready.json`);
    const repPath = path.join(iterDir, `peer-${i}-report.json`);
    const ticksPath = path.join(iterDir, `peer-${i}-ticks.jsonl`);
    const framesPath = path.join(iterDir, `peer-${i}-frames.jsonl`);
    const timelinePath = path.join(iterDir, `peer-${i}-timeline.jsonl`);

    const parsedReady = readJsonChecked(readyPath);
    if (parsedReady.error) failures.push(`peer ${i}: ${parsedReady.error}`);

    const parsedRep = readJsonChecked(repPath);
    if (parsedRep.error || !parsedRep.data) {
      failures.push(`peer ${i}: ${parsedRep.error || "missing report"}`);
      continue;
    }
    const rep = parsedRep.data;

    const parsedTicks = readJsonlChecked(ticksPath);
    if (parsedTicks.parseError) failures.push(`peer ${i}: ${parsedTicks.parseError}`);
    const rawTicks = parsedTicks.records;
    if (rawTicks.length === 0) failures.push(`peer ${i}: empty peer-${i}-ticks.jsonl`);

    const parsedFrames = readJsonlChecked(framesPath);
    if (parsedFrames.parseError) failures.push(`peer ${i}: ${parsedFrames.parseError}`);
    const rawFrames = parsedFrames.records;
    if (rawFrames.length === 0) failures.push(`peer ${i}: empty peer-${i}-frames.jsonl`);

    const parsedTimeline = readJsonlChecked(timelinePath);
    if (parsedTimeline.parseError) failures.push(`peer ${i}: ${parsedTimeline.parseError}`);
    const rawTimeline = parsedTimeline.records;

    peerReports.push({ slot: i, rep, rawTicks, rawFrames, rawTimeline });

    const finalByTick = new Map();
    const bySimTick = new Map();
    let prevSimTick = null;
    for (const rec of rawTicks) {
      if (!isReference && rec.epoch === 0) {
        failures.push(`peer ${i}: invalid epoch=0 tick record at tick ${rec.gameplay_tick}`);
      }
      const tickNum = rec.gameplay_tick ?? rec.tick;
      if (typeof tickNum === "number") {
        finalByTick.set(tickNum, rec);
      }
      if (isReference) {
        if (typeof rec.sim_tick !== "number" || !Number.isInteger(rec.sim_tick)) {
          failures.push(`peer ${i}: missing/invalid sim_tick at rel tick ${rec.tick}`);
        } else {
          if (prevSimTick !== null && rec.sim_tick !== prevSimTick + 1) {
            failures.push(`peer ${i}: non-contiguous sim_tick jump ${prevSimTick} -> ${rec.sim_tick}`);
          }
          prevSimTick = rec.sim_tick;
          bySimTick.set(rec.sim_tick, rec);
        }
      }
    }
    peerFinalTicks.push({ slot: i, map: finalByTick });
    if (isReference) peerSimTicks.push({ slot: i, map: bySimTick });
  }

  if (peerReports.length !== cfg.peers) {
    failures.push(`expected ${cfg.peers} peer reports, got ${peerReports.length}`);
  }

  // 4. Verify distinct PIDs, exact u64 IDs, agreed config & physics, full mesh, telemetry non-emptiness, exact-once orders.
  const seenPids = new Set();
  const seenIds = new Set();
  let agreedInitialHash = null;
  let agreedSubsteps = null;
  let agreedPhysics = null;
  let agreedRefRosterStr = null;

  const plannedOrders = new Map();
  for (const [owner, peerActs] of (cfg.actions || []).entries()) {
    for (const a of peerActs) {
      if (Array.isArray(a.order) && a.order.length >= 1) {
        const id = a.order[0];
        if (plannedOrders.has(id)) failures.push(`duplicate planned order id=${id}`);
        plannedOrders.set(id, { player: 1001 + owner, tick: a.tick });
      }
    }
  }

  const perPeerSummaries = [];

  for (const { slot, rep, rawTicks, rawFrames, rawTimeline } of peerReports) {
    const init = rep.initial || {};
    const peerIdStr = exactIdString(init, "id", "id_str");
    const rosterStr = exactIdArray(init, "roster", "roster_str");
    const neighborsStr = exactIdArray(init, "neighbors", "neighbors_str");

    if (!rep.complete) {
      failures.push(`peer ${slot}: incomplete run (failure=${rep.failure ?? "unknown"})`);
    }
    if (rep.failure) {
      failures.push(`peer ${slot}: recorded failure '${rep.failure}'`);
    }
    if ((rep.records_dropped ?? 0) > 0) {
      failures.push(`peer ${slot}: dropped ${rep.records_dropped} diagnostic/tick records`);
    }
    if (typeof init.pid !== "number" || init.pid <= 0) {
      failures.push(`peer ${slot}: missing/invalid OS PID`);
    } else if (seenPids.has(init.pid)) {
      failures.push(`peer ${slot}: duplicate OS PID ${init.pid}`);
    } else {
      seenPids.add(init.pid);
    }
    if (!peerIdStr) {
      failures.push(`peer ${slot}: missing or unsafe u64 player ID (requires exact id_str)`);
    } else if (seenIds.has(peerIdStr)) {
      failures.push(`peer ${slot}: duplicate player ID ${peerIdStr}`);
    } else {
      seenIds.add(peerIdStr);
    }
    if (!rosterStr || rosterStr.length !== cfg.peers) {
      failures.push(`peer ${slot}: invalid/unsafe roster (${JSON.stringify(rosterStr)})`);
    }
    if (!neighborsStr) {
      failures.push(`peer ${slot}: invalid/unsafe neighbors list`);
    }

    // Confirm actual configuration matches requested config (no silent overrides!).
    if (init.hz !== cfg.hz) failures.push(`peer ${slot}: actual hz=${init.hz} != requested ${cfg.hz}`);
    if (init.fps !== cfg.fps) failures.push(`peer ${slot}: actual fps=${init.fps} != requested ${cfg.fps}`);
    if (init.peers !== cfg.peers) failures.push(`peer ${slot}: actual peers=${init.peers} != requested ${cfg.peers}`);
    if (init.units !== cfg.units) failures.push(`peer ${slot}: actual units=${init.units} != requested ${cfg.units}`);
    if (init.sync !== cfg.sync) failures.push(`peer ${slot}: actual sync=${init.sync} != requested ${cfg.sync}`);

    // Verify physical parameters on every peer and agreement across peers!
    const phys = init.physics;
    if (!phys || typeof phys !== "object") {
      failures.push(`peer ${slot}: missing initial.physics parameters`);
    } else {
      const expectedEngine = isReference ? "sr2_simulation_reference" : "avian_3d";
      if (phys.engine !== expectedEngine) {
        failures.push(`peer ${slot}: physics.engine=${phys.engine} != ${expectedEngine}`);
      }
      for (const [k, expectedVal] of Object.entries(EXPECTED_ARENA_PHYSICS)) {
        if (!approxEq(phys[k], expectedVal, 1e-4)) {
          failures.push(`peer ${slot}: physics.${k}=${phys[k]} != expected ${expectedVal}`);
        }
      }
      if (!approxEq(phys.dt, 1.0 / cfg.hz, 1e-4)) {
        failures.push(`peer ${slot}: physics.dt=${phys.dt} != expected ${(1.0 / cfg.hz).toFixed(6)}`);
      }
      if (typeof phys.substeps !== "number" || phys.substeps < 1) {
        failures.push(`peer ${slot}: invalid physics.substeps=${phys.substeps}`);
      }
      if (agreedPhysics === null) agreedPhysics = phys;
      else if (!deepEqualJson(phys, agreedPhysics)) {
        failures.push(`peer ${slot}: physics parameters mismatch across peers`);
      }
    }

    if (!isReference) {
      if (init.delay !== cfg.delay) failures.push(`peer ${slot}: actual delay=${init.delay} != requested ${cfg.delay}`);
      if (init.window !== cfg.window) failures.push(`peer ${slot}: actual window=${init.window} != requested ${cfg.window}`);
      if (init.history !== cfg.history) failures.push(`peer ${slot}: actual history=${init.history} != requested ${cfg.history}`);
      if (init.seed !== cfg.seed) failures.push(`peer ${slot}: actual seed=${init.seed} != requested ${cfg.seed}`);
      if (!rosterStr || !deepEqualJson(sortNumericStrings(rosterStr), expectedLightyearRosterStr)) {
        failures.push(`peer ${slot}: roster ${JSON.stringify(rosterStr)} != expected ${JSON.stringify(expectedLightyearRosterStr)}`);
      }
      if (!init.started) {
        failures.push(`peer ${slot}: p2p_started is false`);
      }
      if (agreedInitialHash === null) agreedInitialHash = init.hash;
      else if (init.hash !== agreedInitialHash) {
        failures.push(`peer ${slot}: initial_state_hash mismatch (${init.hash} != ${agreedInitialHash})`);
      }
      if (agreedSubsteps === null) agreedSubsteps = init.substeps;
      else if (init.substeps !== agreedSubsteps) {
        failures.push(`peer ${slot}: substep_count mismatch (${init.substeps} != ${agreedSubsteps})`);
      }
      if (rep.confirmed !== cfg.end_tick) {
        failures.push(`peer ${slot}: confirmed=${rep.confirmed} != end_tick=${cfg.end_tick}`);
      }
      if (peerIdStr && neighborsStr) {
        const expectedNeighbors = expectedLightyearRosterStr.filter((id) => id !== peerIdStr);
        if (!deepEqualJson(sortNumericStrings(neighborsStr), expectedNeighbors)) {
          failures.push(
            `peer ${slot}: neighbors ${JSON.stringify(neighborsStr)} != expected ${JSON.stringify(expectedNeighbors)}`
          );
        }
      }
    } else {
      // Reference: strictly forbid fake confirmations; verify exact u64 roster & full mesh neighbors!
      if (rep.confirmed !== null && rep.confirmed !== undefined) {
        failures.push(`peer ${slot}: reference reported non-null confirmed=${rep.confirmed} (fake confirmation forbidden)`);
      }
      if (rosterStr) {
        const sortedRoster = sortNumericStrings(rosterStr);
        if (agreedRefRosterStr === null) agreedRefRosterStr = sortedRoster;
        else if (!deepEqualJson(sortedRoster, agreedRefRosterStr)) {
          failures.push(`peer ${slot}: reference roster mismatch (${JSON.stringify(sortedRoster)} != ${JSON.stringify(agreedRefRosterStr)})`);
        }
        if (peerIdStr && neighborsStr) {
          const expectedNeighbors = sortedRoster.filter((id) => id !== peerIdStr);
          if (!deepEqualJson(sortNumericStrings(neighborsStr), expectedNeighbors)) {
            failures.push(
              `peer ${slot}: reference neighbors ${JSON.stringify(neighborsStr)} != expected ${JSON.stringify(expectedNeighbors)}`
            );
          }
        }
      }
      if (rawTicks.length !== cfg.end_tick) {
        failures.push(`peer ${slot}: reference tick count=${rawTicks.length} != expected end_tick=${cfg.end_tick}`);
      }
    }

    // Verify all planned actions were submitted and logged to timeline.
    const peerPlannedActions = cfg.actions?.[slot] || [];
    const plannedCount = peerPlannedActions.length;
    const plannedDirectCount = peerPlannedActions.filter((a) => a.input != null).length;
    const plannedRtsCount = peerPlannedActions.filter((a) => Array.isArray(a.order)).length;

    if (plannedCount === 0) {
      failures.push(`peer ${slot}: config.actions is empty`);
    }
    if (rep.submitted !== plannedCount) {
      failures.push(`peer ${slot}: submitted ${rep.submitted} actions != planned ${plannedCount}`);
    }
    if (rawTimeline.length !== plannedCount) {
      failures.push(`peer ${slot}: timeline entries=${rawTimeline.length} != planned ${plannedCount}`);
    }

    // Verify exact-once OrderApplied for every planned RTS order across all peers (Lightyear).
    if (!isReference) {
      const cmdEvents = rep.commands || [];
      if (cmdEvents.length !== plannedOrders.size) failures.push(`peer ${slot}: unexpected order event count`);
      for (const [oid, expected] of plannedOrders) {
        const matches = cmdEvents.filter((ev) => ev.id === oid);
        if (matches.length !== 1) {
          failures.push(`peer ${slot}: OrderApplied id=${oid} count=${matches.length} (expected exact-once == 1)`);
        } else if (matches[0].player !== expected.player || matches[0].tick !== expected.tick) {
          failures.push(`peer ${slot}: OrderApplied id=${oid} on wrong player or tick`);
        }
      }
    }

    // Verify app-layer impairment actually processed packets when requested on non-local profile.
    if (cfg.impairment === "app" && cfg.profile !== "local") {
      const imp = rep.impairment;
      const spec = NETWORK_PROFILES[cfg.profile];
      if (!imp || (imp.packets_seen ?? 0) === 0) {
        failures.push(`peer ${slot}: app impairment requested (${cfg.profile}) but packets_seen == 0`);
      } else if (spec.one_way_delay_ms > 0 && (imp.packets_delayed ?? 0) === 0) {
        failures.push(`peer ${slot}: app impairment (${cfg.profile}) recorded 0 delayed packets`);
      }
    }

    // Compute per-peer distributions AND strictly reject empty/missing telemetry!
    const perf = rep.perf || {};
    const cmdLats = perf.command_latencies || [];
    const directLocalMs = [];
    const directConfMs = [];
    const rtsLocalMs = [];
    const rtsConfMs = [];
    const allConfMs = [];
    for (const c of cmdLats) {
      if (isReference && c.confirmed_us !== null && c.confirmed_us !== undefined) {
        failures.push(`peer ${slot}: reference command_latencies has non-null confirmed_us=${c.confirmed_us}`);
      }
      if (c.kind === "direct_control") {
        if (typeof c.local_effect_us === "number" && Number.isFinite(c.local_effect_us)) {
          directLocalMs.push(c.local_effect_us / 1000.0);
        }
        if (typeof c.confirmed_us === "number" && Number.isFinite(c.confirmed_us)) {
          directConfMs.push(c.confirmed_us / 1000.0);
          allConfMs.push(c.confirmed_us / 1000.0);
        }
      } else if (c.kind === "rts_order") {
        if (typeof c.local_effect_us === "number" && Number.isFinite(c.local_effect_us)) {
          rtsLocalMs.push(c.local_effect_us / 1000.0);
        }
        if (typeof c.confirmed_us === "number" && Number.isFinite(c.confirmed_us)) {
          rtsConfMs.push(c.confirmed_us / 1000.0);
          allConfMs.push(c.confirmed_us / 1000.0);
        }
      }
    }

    if (directLocalMs.length !== plannedDirectCount) {
      failures.push(
        `peer ${slot}: direct_control local_effect samples=${directLocalMs.length} != planned ${plannedDirectCount}`
      );
    }
    if (rtsLocalMs.length !== plannedRtsCount) {
      failures.push(
        `peer ${slot}: rts_order local_effect samples=${rtsLocalMs.length} != planned ${plannedRtsCount}`
      );
    }
    if (!isReference) {
      if (directConfMs.length !== plannedDirectCount) {
        failures.push(
          `peer ${slot}: direct_control confirmed samples=${directConfMs.length} != planned ${plannedDirectCount}`
        );
      }
      if (rtsConfMs.length !== plannedRtsCount) {
        failures.push(
          `peer ${slot}: rts_order confirmed samples=${rtsConfMs.length} != planned ${plannedRtsCount}`
        );
      }
    }

    const stepSamples = perf.step_samples || [];
    if (stepSamples.length < cfg.end_tick) {
      failures.push(`peer ${slot}: step_samples=${stepSamples.length} < expected end_tick=${cfg.end_tick}`);
    }
    const stepCpuUs = stepSamples.map((s) => s.step_us);
    const saveCpuUs = stepSamples.map((s) => s.snapshot_save_us);
    const stepSaveUs = stepSamples.map((s) => s.total_us);

    const rbSamples = perf.rollback_samples || [];
    const rbRestoreUs = rbSamples.map((r) => r.restore_us);
    if (rbSamples.length && (!rbRestoreUs.some(us => us > 0) ||
        rbSamples.some(r => !Number.isFinite(r.restore_us) || r.restore_us < 0 ||
          r.restore_us > r.replay_frame_us))) {
      failures.push(`peer ${slot}: missing or invalid rollback restore timings`);
    }
    const rbDepth = rbSamples.map((r) => r.depth);
    const provPosErrM = rbSamples.map((r) => r.max_provisional_pos_err_m);

    const frameReplayUsAll = rawFrames.map((f) => f.replay_us ?? 0);
    const frameReplayUsNonZero = frameReplayUsAll.filter((v) => v > 0);
    const frameWorkUs = rawFrames.map((f) => f.work_us ?? 0);
    const pauseDurMs = (rep.pauses || []).map((p) => p.duration_ms ?? 0);
    const confirmLagTicks = perf.confirm_lag_ticks_samples || [];

    const elapsedSecs = Math.max(0.001, (rep.elapsed_us || 0) / 1_000_000.0);
    const calcElapsedSecs = Math.max(0.001, ((rep.calculated_end_us ?? rep.elapsed_us) || 0) / 1_000_000.0);
    if (!rep.elapsed_us || rep.elapsed_us <= 0) {
      failures.push(`peer ${slot}: missing/non-positive elapsed_us`);
    }
    const outboundKibS = (rep.tx_bytes || 0) / 1024.0 / elapsedSecs;
    const inboundKibS = (rep.rx_bytes || 0) / 1024.0 / elapsedSecs;
    const peakHistory = rep.peak_history || perf.memory_footprint || {};
    if ((peakHistory.total_history_bytes ?? 0) <= 0) {
      failures.push(`peer ${slot}: missing/zero peak_history.total_history_bytes`);
    }

    const peerSummary = {
      slot,
      player_id: init.id,
      player_id_str: peerIdStr,
      pid: init.pid,
      complete: Boolean(rep.complete),
      elapsed_ms: (rep.elapsed_us || 0) / 1000.0,
      handshake_ms: init.handshake_ms ?? null,
      sim_throughput_calc_tps: cfg.end_tick / calcElapsedSecs,
      sim_throughput_conf_tps: isReference ? null : (rep.confirmed || 0) / elapsedSecs,
      direct_control_local_ms: computeDistribution(directLocalMs, "ms"),
      rts_order_local_ms: computeDistribution(rtsLocalMs, "ms"),
      direct_control_confirmed_ms: isReference ? null : computeDistribution(directConfMs, "ms"),
      rts_order_confirmed_ms: isReference ? null : computeDistribution(rtsConfMs, "ms"),
      all_confirmed_ms: isReference ? null : computeDistribution(allConfMs, "ms"),
      render_first_frame_ms: "N/A (headless, no renderer on net-lightyear client)",
      step_cpu_us: computeDistribution(stepCpuUs, "us"),
      snapshot_save_cpu_us: computeDistribution(saveCpuUs, "us"),
      step_plus_save_cpu_us: computeDistribution(stepSaveUs, "us"),
      rollback_restore_cpu_us: isReference ? null : computeDistribution(rbRestoreUs, "us"),
      rollback_replay_frame_us_all_frames: isReference ? null : computeDistribution(frameReplayUsAll, "us"),
      rollback_replay_frame_us_when_replayed: isReference ? null : computeDistribution(frameReplayUsNonZero, "us"),
      rollback_depth_ticks: isReference ? null : computeDistribution(rbDepth, "ticks"),
      rollback_count: rbSamples.length,
      rollback_rate_per_sec: rbSamples.length / elapsedSecs,
      provisional_pos_err_m: isReference ? null : computeDistribution(provPosErrM, "m"),
      confirm_lag_ticks: isReference ? null : computeDistribution(confirmLagTicks, "ticks"),
      pause_count: (rep.pauses || []).length,
      pause_duration_ms: computeDistribution(pauseDurMs, "ms"),
      frame_work_us: computeDistribution(frameWorkUs, "us"),
      outbound_app_kib_s: outboundKibS,
      inbound_app_kib_s: inboundKibS,
      tx_bytes: rep.tx_bytes || 0,
      rx_bytes: rep.rx_bytes || 0,
      peak_history_bytes: peakHistory.total_history_bytes ?? 0,
      peak_state_history_est_bytes: peakHistory.state_history_est_bytes ?? 0,
      peak_lightyear_history_est_bytes: peakHistory.lightyear_component_history_est_bytes ?? 0,
      peak_input_ledger_bytes: peakHistory.input_ledger_bytes ?? 0,
      peak_hash_record_bytes: peakHistory.hash_record_history_bytes ?? 0,
      snapshot_serialized_bytes: peakHistory.snapshot_serialized_bytes ?? 0,
      checkpoint_serialized_bytes: peakHistory.checkpoint_serialized_bytes ?? 0,
      impairment_stats: rep.impairment ?? null,
      ledger_stats: rep.ledger ?? null,
      reference_metrics: rep.reference_metrics ?? null,
    };

    // Per-peer budget checks (strictly SEPARATE from correctness_passed; missing required metric fails budget!).
    const checkBudget = (metricName, observed, limit, unit, required = true) => {
      if (observed === null || observed === undefined || !Number.isFinite(observed)) {
        if (required) {
          budgetViolations.push({
            slot,
            player_id: peerIdStr,
            metric: metricName,
            observed: null,
            limit,
            unit,
            reason: "missing_metric",
          });
        }
        return;
      }
      if (observed > limit) {
        budgetViolations.push({
          slot,
          player_id: peerIdStr,
          metric: metricName,
          observed,
          limit,
          unit,
          reason: "exceeded_budget",
        });
      }
    };
    checkBudget(
      "direct_control_local_p95_ms",
      peerSummary.direct_control_local_ms.p95,
      WORKING_BUDGETS.direct_control_local_p95_ms,
      "ms",
      plannedDirectCount > 0
    );
    checkBudget(
      "rts_order_local_p95_ms",
      peerSummary.rts_order_local_ms.p95,
      WORKING_BUDGETS.rts_order_local_p95_ms,
      "ms",
      plannedRtsCount > 0
    );
    if (!isReference) {
      checkBudget(
        "confirmation_p95_ms",
        peerSummary.all_confirmed_ms.p95,
        WORKING_BUDGETS.confirmation_p95_ms,
        "ms",
        plannedCount > 0
      );
    }
    checkBudget(
      "step_plus_save_p95_ms",
      peerSummary.step_plus_save_cpu_us.p95 != null ? peerSummary.step_plus_save_cpu_us.p95 / 1000.0 : null,
      stepSaveBudgetMs,
      "ms",
      true
    );
    if (isRollback && rbSamples.length > 0) {
      checkBudget(
        "rollback_replay_frame_p95_ms",
        peerSummary.rollback_replay_frame_us_when_replayed.p95 != null
          ? peerSummary.rollback_replay_frame_us_when_replayed.p95 / 1000.0
          : null,
        WORKING_BUDGETS.rollback_replay_frame_p95_ms,
        "ms",
        true
      );
    }
    checkBudget(
      "peak_history_bytes",
      peerSummary.peak_history_bytes > 0 ? peerSummary.peak_history_bytes : null,
      WORKING_BUDGETS.history_memory_max_bytes,
      "bytes",
      true
    );
    checkBudget(
      "outbound_app_kib_s",
      peerSummary.outbound_app_kib_s,
      WORKING_BUDGETS.outbound_app_kib_s_max,
      "KiB/s",
      true
    );

    perPeerSummaries.push(peerSummary);
  }

  // 5. Independent tick-by-tick parity + RTS MoveTo execution proof (Lightyear) OR
  //    overlapping sim_tick inter-peer deviation + Phase 1.5 tolerance comparison (Reference).
  let checkedConfirmedTicks = 0;
  let rtsMoveOrdersExecuted = 0;
  let rtsMoveOrdersPlannedTotal = 0;
  let referenceDeviation = null;

  if (!isReference && peerFinalTicks.length === cfg.peers && cfg.peers >= 2) {
    // 5a. Verify planned direct inputs and RTS orders landed on target ticks and MoveTo actually executed!
    const refMap = peerFinalTicks[0].map;
    for (let slot = 0; slot < cfg.peers; slot++) {
      const playerId = String(1001 + slot);
      const rtsActions = [];
      for (const act of cfg.actions?.[slot] || []) {
        const rec = refMap.get(act.tick);
        if (!rec) {
          failures.push(`missing tick ${act.tick} for planned action of peer ${slot}`);
          continue;
        }
        const recorded = rec.inputs_by_player?.[playerId];
        if (!recorded) {
          failures.push(`missing inputs_by_player[${playerId}] at tick ${act.tick}`);
          continue;
        }
        if (act.input && !deepEqualJson(recorded.held, act.input)) {
          failures.push(
            `planned direct input mismatch for player ${playerId} at tick ${act.tick}: planned=${JSON.stringify(act.input)} recorded=${JSON.stringify(recorded.held)}`
          );
        }
        if (act.order) {
          rtsMoveOrdersPlannedTotal++;
          const [oid, target] = act.order;
          rtsActions.push({ tick: act.tick, oid, target });
          const found = (recorded.orders || []).some((o) => o.id === oid);
          if (!found) {
            failures.push(`planned RTS order id=${oid} missing from inputs_by_player[${playerId}] at tick ${act.tick}`);
          }
          if (!isZeroInput(recorded.held)) {
            failures.push(
              `RTS order id=${oid} for player ${playerId} at tick ${act.tick} collided with non-zero held input ${JSON.stringify(recorded.held)}`
            );
          }
          const playerSnap = (rec.snapshot?.players || []).find(
            (p) => exactIdString(p, "id", "id_str") === playerId
          );
          if (!playerSnap) {
            failures.push(`player ${playerId} missing from snapshot at RTS tick ${act.tick}`);
          } else {
            const mt = playerSnap.move_target;
            const targetMatched = Array.isArray(mt) && approxEq(mt[0], target[0], 0.02) && approxEq(mt[1], target[1], 0.02);
            const alreadyArrived =
              Math.hypot(playerSnap.position[0] - target[0], playerSnap.position[2] - target[1]) <=
              EXPECTED_ARENA_PHYSICS.move_target_arrival_radius + 0.15;
            if (!targetMatched && !alreadyArrived) {
              failures.push(
                `RTS MoveTo id=${oid} for player ${playerId} at tick ${act.tick} did not activate move_target (got=${JSON.stringify(mt)}, expected=${JSON.stringify(target)})`
              );
            } else {
              rtsMoveOrdersExecuted++;
            }
          }
        }
      }

      // Verify cumulative displacement during the RTS window proves MoveTo actually moved the cube!
      if (rtsActions.length > 0) {
        const firstT = rtsActions[0].tick;
        const lastT = Math.min(cfg.end_tick, rtsActions[rtsActions.length - 1].tick + 3);
        let pathLen = 0;
        let prevPos = null;
        for (let t = firstT; t <= lastT; t++) {
          const pSnap = (refMap.get(t)?.snapshot?.players || []).find(
            (p) => exactIdString(p, "id", "id_str") === playerId
          );
          if (pSnap) {
            if (prevPos) pathLen += Math.hypot(pSnap.position[0] - prevPos[0], pSnap.position[2] - prevPos[2]);
            prevPos = pSnap.position;
          }
        }
        if (pathLen < 0.25) {
          failures.push(`player ${playerId} displaced only ${pathLen.toFixed(3)}m during RTS MoveTo phase (expected >= 0.25m)`);
        }
      }
    }

    // 5b. Bit-exact parity across ALL peers for 1..=end_tick on both hashes, inputs_by_player, and applied_orders.
    for (let t = 1; t <= cfg.end_tick; t++) {
      const refRec = peerFinalTicks[0].map.get(t);
      if (!refRec) {
        failures.push(`gap on peer 0 at tick ${t}`);
        continue;
      }
      if (!refRec.state_hash || !refRec.extended_state_hash) {
        failures.push(`empty state/extended hash on peer 0 at tick ${t}`);
        continue;
      }
      let tickOk = true;
      for (let p = 1; p < peerFinalTicks.length; p++) {
        const rec = peerFinalTicks[p].map.get(t);
        if (!rec) {
          failures.push(`gap on peer ${p} at tick ${t}`);
          tickOk = false;
          continue;
        }
        if (rec.state_hash !== refRec.state_hash || rec.extended_state_hash !== refRec.extended_state_hash) {
          if (!firstDiff) {
            firstDiff = {
              tick: t,
              peer_a: 0,
              peer_b: p,
              field: rec.state_hash !== refRec.state_hash ? "state_hash" : "extended_state_hash",
              value_a: { state_hash: refRec.state_hash, extended_state_hash: refRec.extended_state_hash },
              value_b: { state_hash: rec.state_hash, extended_state_hash: rec.extended_state_hash },
            };
          }
          failures.push(`tick ${t}: hash divergence between peer 0 and peer ${p}`);
          tickOk = false;
        }
        if (!deepEqualJson(rec.inputs_by_player, refRec.inputs_by_player)) {
          if (!firstDiff) {
            firstDiff = { tick: t, peer_a: 0, peer_b: p, field: "inputs_by_player" };
          }
          failures.push(`tick ${t}: inputs_by_player mismatch between peer 0 and peer ${p}`);
          tickOk = false;
        }
        if (!deepEqualJson(rec.applied_orders, refRec.applied_orders)) {
          if (!firstDiff) {
            firstDiff = { tick: t, peer_a: 0, peer_b: p, field: "applied_orders" };
          }
          failures.push(`tick ${t}: applied_orders mismatch between peer 0 and peer ${p}`);
          tickOk = false;
        }
      }
      if (tickOk) checkedConfirmedTicks++;
    }

    if (checkedConfirmedTicks !== cfg.end_tick) {
      failures.push(`confirmed tick coverage incomplete: ${checkedConfirmedTicks}/${cfg.end_tick}`);
    }
  } else if (isReference && peerSimTicks.length === cfg.peers && cfg.peers >= 2) {
    // 5c. Reference: Verify local direct & RTS MoveTo execution on each peer's raw ticks!
    for (const { slot, rep, rawTicks } of peerReports) {
      const localIdStr = exactIdString(rep.initial, "id", "id_str");
      if (!localIdStr) continue;
      const peerActs = cfg.actions?.[slot] || [];
      let directMovedDist = 0;
      let prevDirectPos = null;
      const firstRtsAct = peerActs.find((a) => Array.isArray(a.order));
      const lastRtsAct = [...peerActs].reverse().find((a) => Array.isArray(a.order));
      const firstPhase3Act = peerActs.find((a) => a.input != null && lastRtsAct && a.at_ms > lastRtsAct.at_ms);

      const rtsStartRelTick = firstRtsAct ? Math.max(1, firstRtsAct.tick - 1) : 1;
      const rtsEndRelTick = firstPhase3Act ? Math.min(cfg.end_tick, firstPhase3Act.tick + 1) : cfg.end_tick;
      let rtsMovedDist = 0;
      let prevRtsPos = null;

      for (const rec of rawTicks) {
        const lp = (rec.snapshot?.players || []).find((p) => exactIdString(p, "id", "id_str") === localIdStr);
        if (!lp) {
          failures.push(`reference peer ${slot}: local player ${localIdStr} missing from snapshot at rel tick ${rec.tick}`);
          continue;
        }
        if (rec.tick < rtsStartRelTick) {
          if (prevDirectPos) {
            directMovedDist += Math.hypot(lp.position[0] - prevDirectPos[0], lp.position[2] - prevDirectPos[2]);
          }
          prevDirectPos = lp.position;
        } else if (rec.tick <= rtsEndRelTick) {
          if (prevRtsPos) {
            rtsMovedDist += Math.hypot(lp.position[0] - prevRtsPos[0], lp.position[2] - prevRtsPos[2]);
          }
          prevRtsPos = lp.position;
        }
      }

      if (peerActs.some((a) => a.input != null && !isZeroInput(a.input)) && directMovedDist < 0.25) {
        failures.push(`reference peer ${slot}: local cube moved only ${directMovedDist.toFixed(3)}m during direct control phase`);
      }

      const plannedRts = peerActs.filter((a) => Array.isArray(a.order));
      for (const act of plannedRts) {
        rtsMoveOrdersPlannedTotal++;
        const [oid, target] = act.order;
        const windowStart = Math.max(1, act.tick - 1);
        const windowEnd = Math.min(cfg.end_tick, act.tick + Math.max(4, Math.ceil(cfg.hz * 0.25)));
        let observed = false;
        for (const rec of rawTicks) {
          if (rec.tick < windowStart || rec.tick > windowEnd) continue;
          const lp = (rec.snapshot?.players || []).find((p) => exactIdString(p, "id", "id_str") === localIdStr);
          if (!lp) continue;
          const mt = lp.move_target;
          const targetMatched = Array.isArray(mt) && approxEq(mt[0], target[0], 0.02) && approxEq(mt[1], target[1], 0.02);
          const alreadyArrived =
            Math.hypot(lp.position[0] - target[0], lp.position[2] - target[1]) <=
            EXPECTED_ARENA_PHYSICS.move_target_arrival_radius + 0.15;
          if (isZeroInput(lp.input) && (targetMatched || alreadyArrived)) {
            observed = true;
            break;
          }
        }
        if (!observed) {
          failures.push(
            `reference peer ${slot}: planned RTS MoveTo id=${oid} target=${JSON.stringify(target)} not observed active with zero held input in ticks ${windowStart}..${windowEnd}`
          );
        } else {
          rtsMoveOrdersExecuted++;
        }
      }
      if (plannedRts.length > 0 && rtsMovedDist < 0.25) {
        failures.push(`reference peer ${slot}: local cube moved only ${rtsMovedDist.toFixed(3)}m during RTS MoveTo phase`);
      }
    }

    // 5d. Reference inter-peer deviation on ALL overlapping sim_ticks across ALL peer pairs & ALL players (exact u64 IDs!).
    const unionSimTickSet = new Set();
    for (const pt of peerSimTicks) {
      for (const st of pt.map.keys()) unionSimTickSet.add(st);
    }
    const commonSimTicks = [...peerSimTicks[0].map.keys()]
      .filter((st) => peerSimTicks.slice(1).every((pt) => pt.map.has(st)))
      .sort((a, b) => a - b);

    const simTickCoverage = cfg.end_tick > 0 ? commonSimTicks.length / cfg.end_tick : 0;
    const unionOverlapCoverage = unionSimTickSet.size > 0 ? commonSimTicks.length / unionSimTickSet.size : 0;

    if (commonSimTicks.length === 0) {
      failures.push("reference peers have 0 overlapping sim_ticks");
    } else if (simTickCoverage < 0.80) {
      failures.push(
        `reference overlapping sim_tick coverage too low: ${commonSimTicks.length}/${cfg.end_tick} (${(simTickCoverage * 100).toFixed(1)}% < 80%)`
      );
    }

    const posErrXz = [];
    const posErr3d = [];
    const velErrXz = [];
    const velErr3d = [];
    const yawErrRad = [];
    let exactHashMatches = 0;
    let exactHashMismatches = 0;
    let rosterMismatchPairs = 0;
    let missingPlayerSamples = 0;
    let exactDiffSamples = 0;
    let totalPlayerPairSamples = 0;
    let firstExactDiff = null;
    let worstPos = { err: -1, player_id_str: null, sim_tick: null, pair: null };
    let worstVel = { err: -1, player_id_str: null, sim_tick: null, pair: null };
    let worstYaw = { err: -1, player_id_str: null, sim_tick: null, pair: null };

    for (const st of commonSimTicks) {
      for (let a = 0; a < peerSimTicks.length; a++) {
        const recA = peerSimTicks[a].map.get(st);
        const mapA = new Map();
        for (const p of recA.snapshot?.players || []) {
          const idStr = exactIdString(p, "id", "id_str");
          if (!idStr) {
            failures.push(`reference peer ${a}: unsafe/missing u64 id_str in snapshot at sim_tick ${st}`);
            continue;
          }
          mapA.set(idStr, p);
        }
        for (let b = a + 1; b < peerSimTicks.length; b++) {
          const recB = peerSimTicks[b].map.get(st);
          const mapB = new Map();
          for (const p of recB.snapshot?.players || []) {
            const idStr = exactIdString(p, "id", "id_str");
            if (!idStr) {
              failures.push(`reference peer ${b}: unsafe/missing u64 id_str in snapshot at sim_tick ${st}`);
              continue;
            }
            mapB.set(idStr, p);
          }

          if (recA.state_hash && recB.state_hash && recA.state_hash === recB.state_hash) {
            exactHashMatches++;
          } else {
            exactHashMismatches++;
          }

          const allPids = sortNumericStrings([...new Set([...mapA.keys(), ...mapB.keys()])]);
          let pairRosterMismatch = false;
          for (const pid of allPids) {
            const pa = mapA.get(pid);
            const pb = mapB.get(pid);
            if (!pa || !pb) {
              pairRosterMismatch = true;
              missingPlayerSamples++;
              if (!firstExactDiff) {
                firstExactDiff = {
                  sim_tick: st,
                  peer_a: a,
                  peer_b: b,
                  player_id_str: pid,
                  field: "missing_player",
                  present_on_a: Boolean(pa),
                  present_on_b: Boolean(pb),
                };
              }
              continue;
            }
            totalPlayerPairSamples++;
            const dx = pa.position[0] - pb.position[0];
            const dy = pa.position[1] - pb.position[1];
            const dz = pa.position[2] - pb.position[2];
            const peXz = Math.hypot(dx, dz);
            const pe3d = Math.hypot(dx, dy, dz);

            const dvx = pa.velocity[0] - pb.velocity[0];
            const dvy = pa.velocity[1] - pb.velocity[1];
            const dvz = pa.velocity[2] - pb.velocity[2];
            const veXz = Math.hypot(dvx, dvz);
            const ve3d = Math.hypot(dvx, dvy, dvz);

            const ye = Math.abs(wrapPi(pa.yaw - pb.yaw));

            posErrXz.push(peXz);
            posErr3d.push(pe3d);
            velErrXz.push(veXz);
            velErr3d.push(ve3d);
            yawErrRad.push(ye);

            if (peXz > worstPos.err) worstPos = { err: peXz, player_id_str: pid, sim_tick: st, pair: [a, b] };
            if (veXz > worstVel.err) worstVel = { err: veXz, player_id_str: pid, sim_tick: st, pair: [a, b] };
            if (ye > worstYaw.err) worstYaw = { err: ye, player_id_str: pid, sim_tick: st, pair: [a, b] };

            const hasExactDiff =
              pe3d > 0 ||
              ve3d > 0 ||
              ye > 0 ||
              !deepEqualJson(pa.input, pb.input) ||
              !deepEqualJson(pa.move_target, pb.move_target);
            if (hasExactDiff) {
              exactDiffSamples++;
              if (!firstExactDiff) {
                firstExactDiff = {
                  sim_tick: st,
                  peer_a: a,
                  peer_b: b,
                  player_id_str: pid,
                  pos_err_xz_m: peXz,
                  vel_err_xz_mps: veXz,
                  yaw_err_rad: ye,
                  state_a: { position: pa.position, velocity: pa.velocity, yaw: pa.yaw, input: pa.input, move_target: pa.move_target },
                  state_b: { position: pb.position, velocity: pb.velocity, yaw: pb.yaw, input: pb.input, move_target: pb.move_target },
                };
              }
            }
          }
          if (pairRosterMismatch) rosterMismatchPairs++;
        }
      }
    }

    const posDistXz = computeDistribution(posErrXz, "m");
    const posDist3d = computeDistribution(posErr3d, "m");
    const velDistXz = computeDistribution(velErrXz, "m/s");
    const velDist3d = computeDistribution(velErr3d, "m/s");
    const yawDist = computeDistribution(yawErrRad, "rad");

    // Separate comparison against Phase 1.5 motion tolerances (never hides actual deviation!).
    const p15Violations = [];
    if (simTickCoverage < PHASE15_TOLERANCES.min_snapshot_coverage) {
      p15Violations.push({
        metric: "sim_tick_coverage",
        observed: simTickCoverage,
        limit: PHASE15_TOLERANCES.min_snapshot_coverage,
        unit: "ratio",
      });
    }
    if (rosterMismatchPairs > 0 || missingPlayerSamples > 0) {
      p15Violations.push({
        metric: "roster_mismatch",
        observed: missingPlayerSamples,
        limit: 0,
        unit: "samples",
      });
    }
    if (posDistXz.max === null || posDistXz.max > PHASE15_TOLERANCES.motion_pos_err_m) {
      p15Violations.push({
        metric: "motion_pos_err_max_m",
        observed: posDistXz.max,
        limit: PHASE15_TOLERANCES.motion_pos_err_m,
        unit: "m",
        worst_player_id_str: worstPos.player_id_str,
        sim_tick: worstPos.sim_tick,
      });
    }
    if (velDistXz.p95 === null || velDistXz.p95 > PHASE15_TOLERANCES.motion_vel_p95_err_mps) {
      p15Violations.push({
        metric: "motion_vel_p95_err_mps",
        observed: velDistXz.p95,
        limit: PHASE15_TOLERANCES.motion_vel_p95_err_mps,
        unit: "m/s",
        worst_player_id_str: worstVel.player_id_str,
        sim_tick: worstVel.sim_tick,
      });
    }
    if (yawDist.max === null || yawDist.max > PHASE15_TOLERANCES.motion_yaw_err_rad) {
      p15Violations.push({
        metric: "motion_yaw_err_max_rad",
        observed: yawDist.max,
        limit: PHASE15_TOLERANCES.motion_yaw_err_rad,
        unit: "rad",
        worst_player_id_str: worstYaw.player_id_str,
        sim_tick: worstYaw.sim_tick,
      });
    }

    const totalHashPairs = exactHashMatches + exactHashMismatches;
    referenceDeviation = {
      common_sim_ticks: commonSimTicks.length,
      expected_ticks: cfg.end_tick,
      sim_tick_range: commonSimTicks.length > 0 ? [commonSimTicks[0], commonSimTicks[commonSimTicks.length - 1]] : null,
      sim_tick_coverage_ratio: simTickCoverage,
      union_overlap_coverage_ratio: unionOverlapCoverage,
      total_player_pair_samples: totalPlayerPairSamples,
      exact_diff_samples: exactDiffSamples,
      roster_mismatch_pairs: rosterMismatchPairs,
      missing_player_samples: missingPlayerSamples,
      exact_hash_match_pairs: exactHashMatches,
      exact_hash_mismatch_pairs: exactHashMismatches,
      exact_hash_match_ratio: totalHashPairs > 0 ? exactHashMatches / totalHashPairs : 0,
      pos_err_xz_m: posDistXz,
      pos_err_3d_m: posDist3d,
      vel_err_xz_mps: velDistXz,
      vel_err_3d_mps: velDist3d,
      yaw_err_rad: yawDist,
      worst_attribution: {
        pos: worstPos.err >= 0 ? worstPos : null,
        vel: worstVel.err >= 0 ? worstVel : null,
        yaw: worstYaw.err >= 0 ? worstYaw : null,
      },
      first_exact_diff: firstExactDiff,
      phase15_tolerance: {
        passed: p15Violations.length === 0,
        limits: PHASE15_TOLERANCES,
        violations: p15Violations,
      },
    };
  }

  // 6. Verify ALL extra controlled units exist AND moved > 0.25m when cfg.units > cfg.peers!
  const expectedExtraUnits = Math.max(0, cfg.units - cfg.peers);
  let extraUnitsPresentCount = 0;
  let extraUnitsMovedCount = 0;
  if (!isReference && expectedExtraUnits > 0 && peerFinalTicks.length > 0) {
    const firstRec = peerFinalTicks[0].map.get(1);
    const lastRec = peerFinalTicks[0].map.get(cfg.end_tick);
    if (!firstRec?.snapshot?.players || !lastRec?.snapshot?.players) {
      failures.push(`extra_units=${expectedExtraUnits} configured, but tick 1 or end_tick snapshot missing`);
    } else {
      const firstExtras = new Map();
      for (const fp of firstRec.snapshot.players) {
        if (fp.id >= 10_000_000) firstExtras.set(String(fp.id), fp);
      }
      const lastExtras = new Map();
      for (const lp of lastRec.snapshot.players) {
        if (lp.id >= 10_000_000) lastExtras.set(String(lp.id), lp);
      }
      extraUnitsPresentCount = lastExtras.size;
      if (firstExtras.size !== expectedExtraUnits || lastExtras.size !== expectedExtraUnits) {
        failures.push(
          `extra_units count mismatch: expected=${expectedExtraUnits} tick1=${firstExtras.size} end_tick=${lastExtras.size}`
        );
      }
      for (const [eid, lp] of lastExtras.entries()) {
        const fp = firstExtras.get(eid);
        if (fp) {
          const dist = Math.hypot(lp.position[0] - fp.position[0], lp.position[2] - fp.position[2]);
          if (dist > 0.25) extraUnitsMovedCount++;
        }
      }
      if (extraUnitsMovedCount !== expectedExtraUnits) {
        failures.push(
          `extra_units movement incomplete: only ${extraUnitsMovedCount}/${expectedExtraUnits} moved > 0.25m`
        );
      }
    }
  }

  // Strictly separate correctness verdict vs working-budget verdict!
  const correctnessPassed = failures.length === 0;
  const hasCompletePeerMetrics = perPeerSummaries.length === cfg.peers && cfg.peers > 0;
  const budgetPassed = budgetApplicable ? hasCompletePeerMetrics && budgetViolations.length === 0 : null;

  const worstOf = (getter) => {
    const vals = perPeerSummaries.map(getter).filter((v) => typeof v === "number" && Number.isFinite(v));
    return vals.length > 0 ? Math.max(...vals) : null;
  };
  const minOf = (getter) => {
    const vals = perPeerSummaries.map(getter).filter((v) => typeof v === "number" && Number.isFinite(v));
    return vals.length > 0 ? Math.min(...vals) : null;
  };

  const verdict = {
    iter_dir: iterDir,
    config: {
      provider: cfg.provider,
      sync: cfg.sync,
      peers: cfg.peers,
      units: cfg.units,
      hz: cfg.hz,
      fps: cfg.fps,
      delay: cfg.delay,
      window: cfg.window,
      history: cfg.history,
      profile: cfg.profile,
      impairment: cfg.impairment,
      seed: cfg.seed,
      end_tick: cfg.end_tick,
    },
    correctness_passed: correctnessPassed,
    budget_applicable: budgetApplicable,
    budget_passed: budgetPassed,
    checked_confirmed_ticks: isReference ? null : checkedConfirmedTicks,
    expected_confirmed_ticks: isReference ? null : cfg.end_tick,
    rts_orders_executed: rtsMoveOrdersExecuted,
    rts_orders_planned: rtsMoveOrdersPlannedTotal,
    extra_units_expected: expectedExtraUnits,
    extra_units_present: extraUnitsPresentCount,
    extra_units_moved: extraUnitsMovedCount,
    physics_agreed: agreedPhysics,
    reference_deviation: referenceDeviation,
    reference_pairwise_pos_err_m: referenceDeviation ? referenceDeviation.pos_err_xz_m : null,
    process_exits: processExits,
    netem_proof: netemProof,
    worst_peer: {
      direct_control_local_p95_ms: worstOf((p) => p.direct_control_local_ms.p95),
      rts_order_local_p95_ms: worstOf((p) => p.rts_order_local_ms.p95),
      confirmation_p95_ms: isReference ? null : worstOf((p) => p.all_confirmed_ms?.p95),
      step_plus_save_p95_ms: worstOf((p) => (p.step_plus_save_cpu_us.p95 != null ? p.step_plus_save_cpu_us.p95 / 1000.0 : null)),
      rollback_replay_frame_p95_ms: isReference
        ? null
        : worstOf((p) =>
            p.rollback_replay_frame_us_when_replayed?.p95 != null
              ? p.rollback_replay_frame_us_when_replayed.p95 / 1000.0
              : null
          ),
      peak_history_bytes: worstOf((p) => p.peak_history_bytes),
      outbound_app_kib_s: worstOf((p) => p.outbound_app_kib_s),
      min_sim_throughput_calc_tps: minOf((p) => p.sim_throughput_calc_tps),
      min_sim_throughput_conf_tps: isReference ? null : minOf((p) => p.sim_throughput_conf_tps),
      max_provisional_pos_err_m: isReference ? null : worstOf((p) => p.provisional_pos_err_m?.max),
      max_rollback_count: worstOf((p) => p.rollback_count),
      max_pause_count: worstOf((p) => p.pause_count),
    },
    failures,
    budget_violations: budgetViolations,
    first_diff: firstDiff ?? referenceDeviation?.first_exact_diff ?? null,
    peers: perPeerSummaries,
  };

  if (firstDiff) {
    try {
      fs.writeFileSync(path.join(iterDir, "first-divergence.json"), JSON.stringify(firstDiff, null, 2));
    } catch {}
  }
  return verdict;
}

/**
 * Independently cross-compares Lockstep vs Rollback final confirmed ticks 1..=end_tick
 * on the same (hz, delay, seed, peers, units).
 */
export function compareLockstepVsRollbackDirs(lockstepDir, rollbackDir) {
  const failures = [];
  let firstDiff = null;

  const parsedL = readJsonChecked(path.join(lockstepDir, "config.json"));
  const parsedR = readJsonChecked(path.join(rollbackDir, "config.json"));
  if (parsedL.error) failures.push(`lockstep config: ${parsedL.error}`);
  if (parsedR.error) failures.push(`rollback config: ${parsedR.error}`);
  if (failures.length > 0) {
    return { passed: false, matched_ticks: 0, expected_ticks: 0, failures, first_diff: null };
  }

  const cfgL = parsedL.data;
  const cfgR = parsedR.data;
  if (cfgL.sync !== "lockstep") failures.push(`expected lockstep dir to have sync='lockstep' (got '${cfgL.sync}')`);
  if (cfgR.sync !== "rollback") failures.push(`expected rollback dir to have sync='rollback' (got '${cfgR.sync}')`);
  for (const key of ["hz", "delay", "seed", "peers", "units", "end_tick"]) {
    if (cfgL[key] !== cfgR[key]) {
      failures.push(`cross-mode config mismatch on '${key}': lockstep=${cfgL[key]} rollback=${cfgR[key]}`);
    }
  }
  const ticksL = new Map();
  const parsedTicksL = readJsonlChecked(path.join(lockstepDir, "peer-0-ticks.jsonl"));
  if (parsedTicksL.parseError) failures.push(`lockstep ticks JSONL error: ${parsedTicksL.parseError}`);
  for (const rec of parsedTicksL.records) {
    ticksL.set(rec.gameplay_tick, rec);
  }
  const ticksR = new Map();
  const parsedTicksR = readJsonlChecked(path.join(rollbackDir, "peer-0-ticks.jsonl"));
  if (parsedTicksR.parseError) failures.push(`rollback ticks JSONL error: ${parsedTicksR.parseError}`);
  for (const rec of parsedTicksR.records) {
    ticksR.set(rec.gameplay_tick, rec);
  }

  let matched = 0;
  for (let t = 1; t <= cfgL.end_tick; t++) {
    const a = ticksL.get(t);
    const b = ticksR.get(t);
    if (!a || !b) {
      failures.push(`cross-mode missing tick ${t} (lockstep=${Boolean(a)}, rollback=${Boolean(b)})`);
      continue;
    }
    if (!a.state_hash || !a.extended_state_hash || !b.state_hash || !b.extended_state_hash) {
      failures.push(`cross-mode empty hash at tick ${t}`);
      continue;
    }
    if (a.state_hash !== b.state_hash || a.extended_state_hash !== b.extended_state_hash) {
      if (!firstDiff) {
        firstDiff = {
          tick: t,
          field: a.state_hash !== b.state_hash ? "state_hash" : "extended_state_hash",
          lockstep: { state_hash: a.state_hash, extended_state_hash: a.extended_state_hash },
          rollback: { state_hash: b.state_hash, extended_state_hash: b.extended_state_hash },
        };
      }
      failures.push(`cross-mode hash mismatch at tick ${t}`);
      continue;
    }
    if (!deepEqualJson(a.inputs_by_player, b.inputs_by_player)) {
      if (!firstDiff) firstDiff = { tick: t, field: "inputs_by_player" };
      failures.push(`cross-mode inputs_by_player mismatch at tick ${t}`);
      continue;
    }
    if (!deepEqualJson(a.applied_orders, b.applied_orders)) {
      if (!firstDiff) firstDiff = { tick: t, field: "applied_orders" };
      failures.push(`cross-mode applied_orders mismatch at tick ${t}`);
      continue;
    }
    matched++;
  }
  return {
    passed: failures.length === 0 && cfgL.end_tick > 0 && matched === cfgL.end_tick,
    matched_ticks: matched,
    expected_ticks: cfgL.end_tick,
    failures,
    first_diff: firstDiff,
  };
}

export function expectedIterNames(repeat, comparePair, provider) {
  const names = [];
  const isPair = Boolean(comparePair && provider === "lightyear");
  for (let i = 0; i < repeat; i++) {
    const base = `iter-${String(i + 1).padStart(2, "0")}`;
    if (isPair) {
      names.push(`${base}-lockstep`, `${base}-rollback`);
    } else {
      names.push(base);
    }
  }
  return names;
}

/**
 * Strict offline analyzer for a multi-iteration run root (written by bench-network.mjs).
 * Requires run-manifest.json, exact repeat/pair counts, exact subdir names, config match,
 * and completed status — eliminates false PASS on partial/aborted runs!
 */
export function analyzeRunDir(runDir, expectedCell = null) {
  const failures = [];
  const parsedManifest = readJsonChecked(path.join(runDir, "run-manifest.json"));
  if (parsedManifest.error || !parsedManifest.data) {
    return {
      run_dir: runDir,
      status: "missing_manifest",
      correctness_passed: false,
      budget_applicable: false,
      budget_passed: false,
      expected_iterations: expectedCell ? (expectedCell.comparePair ? expectedCell.repeat * 2 : expectedCell.repeat) : 0,
      iterations_found: 0,
      pair_cross_checks: [],
      verdicts: [],
      failures: [parsedManifest.error || "missing run-manifest.json"],
    };
  }

  const manifest = parsedManifest.data;
  const opts = manifest.options || {};
  if (manifest.status !== "completed") {
    failures.push(`run-manifest status is '${manifest.status}' (expected 'completed')`);
  }

  if (expectedCell) {
    for (const k of ["provider", "sync", "peers", "units", "hz", "fps", "delay", "window", "history", "profile", "impairment", "seed", "repeat"]) {
      if (opts[k] !== expectedCell[k]) {
        failures.push(`run-manifest option '${k}'=${opts[k]} != expected cell ${expectedCell[k]}`);
      }
    }
    if (Boolean(opts.comparePair) !== Boolean(expectedCell.comparePair)) {
      failures.push(`run-manifest comparePair=${Boolean(opts.comparePair)} != expected ${Boolean(expectedCell.comparePair)}`);
    }
  }

  const expectedDirs =
    Array.isArray(manifest.expected_iter_dirs) && manifest.expected_iter_dirs.length > 0
      ? manifest.expected_iter_dirs
      : expectedIterNames(opts.repeat || 0, opts.comparePair, opts.provider);

  if (expectedDirs.length === 0) {
    failures.push("run-manifest has 0 expected iterations");
  }

  const actualSubdirs = fs.existsSync(runDir)
    ? fs.readdirSync(runDir).filter((n) => fs.statSync(path.join(runDir, n)).isDirectory() && n.startsWith("iter-")).sort()
    : [];

  for (const expName of expectedDirs) {
    if (!actualSubdirs.includes(expName)) {
      failures.push(`missing expected iteration directory '${expName}'`);
    }
  }
  for (const actName of actualSubdirs) {
    if (!expectedDirs.includes(actName)) {
      failures.push(`unexpected iteration directory '${actName}'`);
    }
  }

  const verdicts = [];
  for (const expName of expectedDirs) {
    const iterPath = path.join(runDir, expName);
    if (!fs.existsSync(iterPath)) continue;
    const v = analyzeIterationDir(iterPath);
    // Verify iteration config matches manifest options (accounting for lockstep/rollback pair split).
    if (v.config) {
      const expectedSync = expName.endsWith("-lockstep")
        ? "lockstep"
        : expName.endsWith("-rollback")
          ? "rollback"
          : opts.sync;
      const expectedWindow = expName.endsWith("-lockstep")
        ? 0
        : expName.endsWith("-rollback")
          ? Math.max(1, opts.window)
          : opts.window;
      if (v.config.provider !== opts.provider) v.failures.push(`iter ${expName}: provider mismatch`);
      if (v.config.sync !== expectedSync) v.failures.push(`iter ${expName}: sync=${v.config.sync} != ${expectedSync}`);
      if (v.config.window !== expectedWindow) v.failures.push(`iter ${expName}: window=${v.config.window} != ${expectedWindow}`);
      for (const k of ["peers", "units", "hz", "fps", "delay", "history", "profile", "impairment"]) {
        if (v.config[k] !== opts[k]) {
          v.failures.push(`iter ${expName}: config.${k}=${v.config[k]} != manifest ${opts[k]}`);
        }
      }
      v.correctness_passed = v.failures.length === 0;
    }
    verdicts.push(v);
  }

  const pairCrossChecks = [];
  if (opts.comparePair && opts.provider === "lightyear") {
    for (let i = 0; i < (opts.repeat || 0); i++) {
      const base = `iter-${String(i + 1).padStart(2, "0")}`;
      const lDir = path.join(runDir, `${base}-lockstep`);
      const rDir = path.join(runDir, `${base}-rollback`);
      const cmp = compareLockstepVsRollbackDirs(lDir, rDir);
      pairCrossChecks.push({ iter: i + 1, ...cmp });
      if (!cmp.passed) {
        failures.push(`pair ${i + 1} cross-mode failed: ${cmp.failures.slice(0, 2).join("; ")}`);
      }
    }
    if (pairCrossChecks.length !== opts.repeat) {
      failures.push(`expected ${opts.repeat} pair cross-checks, got ${pairCrossChecks.length}`);
    }
  }

  const allIterCorrect = verdicts.length === expectedDirs.length && verdicts.length > 0 && verdicts.every((v) => v.correctness_passed);
  const allPairsOk = pairCrossChecks.every((c) => c.passed);
  const correctnessPassed = failures.length === 0 && allIterCorrect && allPairsOk;

  const budgetApplicable = WORKING_BUDGETS.budget_profiles.includes(opts.profile);
  const budgetPassed = budgetApplicable
    ? verdicts.length === expectedDirs.length && verdicts.length > 0 && verdicts.every((v) => v.budget_passed === true)
    : null;

  return {
    run_dir: runDir,
    status: manifest.status,
    options: opts,
    expected_iterations: expectedDirs.length,
    iterations_found: verdicts.length,
    correctness_passed: correctnessPassed,
    budget_applicable: budgetApplicable,
    budget_passed: budgetPassed,
    pair_cross_checks: pairCrossChecks,
    verdicts,
    failures: [...failures, ...verdicts.flatMap((v) => v.failures)],
  };
}

function resolveBinaries() {
  const harness = process.env.SR2_MEASURE_HARNESS || path.join(ROOT, "target/debug/sr2-p2p-harness");
  const signaling = path.join(path.dirname(harness), "sr2-signaling");
  if (!fs.existsSync(harness)) throw new Error(`missing harness binary: ${harness}`);
  if (!fs.existsSync(signaling)) throw new Error(`missing signaling binary: ${signaling}`);
  return { harness, signaling };
}

async function spawnSignaling(signalingBin, logFile) {
  const logStream = fs.createWriteStream(logFile);
  const child = spawn(signalingBin, ["127.0.0.1:0"], {
    stdio: ["ignore", "pipe", "pipe"],
  });
  let url = null;
  let buffer = "";
  let exitCode = null;
  let exitSignal = null;
  const ready = new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error("sr2-signaling startup timed out")), 10_000);
    const onData = (chunk) => {
      const text = chunk.toString("utf8");
      logStream.write(text);
      buffer += text;
      const m = buffer.match(/ws:\/\/127\.0\.0\.1:(\d+)/) || buffer.match(/127\.0\.0\.1:(\d+)/);
      if (m && !url) {
        url = `ws://127.0.0.1:${m[1]}`;
        clearTimeout(timer);
        resolve(url);
      }
    };
    child.stdout.on("data", onData);
    child.stderr.on("data", onData);
    child.once("exit", (code, signal) => {
      exitCode = code;
      exitSignal = signal;
      if (!url) {
        clearTimeout(timer);
        reject(new Error(`sr2-signaling exited early with code=${code} signal=${signal}`));
      }
    });
  });
  await ready;
  return {
    url,
    child,
    getExit: () => ({ exitCode, exitSignal }),
    cleanup: () => {
      try {
        if (!child.killed) child.kill("SIGKILL");
      } catch {}
      logStream.end();
    },
  };
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

async function runSingleIteration(opts, iterIdx, iterDir) {
  fs.mkdirSync(iterDir, { recursive: true });

  // Wrap inside scripts/netem-p2p.sh when netem is requested on outer host.
  if (opts.impairment === "netem" && process.env.SR2_NETEM_ACTIVE !== "1") {
    const netemDir = path.join(iterDir, "netem");
    fs.mkdirSync(netemDir, { recursive: true });
    const seedInt = Math.max(1, Number((BigInt(opts.seed) + BigInt(iterIdx)) % 999_999_999n));
    const innerArgs = [
      "--suite", "bench",
      "--provider", opts.provider,
      "--sync", opts.sync,
      "--peers", String(opts.peers),
      "--units", String(opts.units),
      "--hz", String(opts.hz),
      "--fps", String(opts.fps),
      "--delay", String(opts.delay),
      "--window", String(opts.window),
      "--history", String(opts.history),
      "--profile", opts.profile,
      "--impairment", "netem",
      "--seed", String(opts.seed + iterIdx),
      "--duration-ms", String(opts.durationMs),
      "--repeat", "1",
      "--single-iter-dir", iterDir,
    ];
    const netemScript = path.join(ROOT, "scripts/netem-p2p.sh");
    const child = spawn(netemScript, [opts.profile, String(seedInt), netemDir, "--", ...innerArgs], {
      cwd: ROOT,
      env: { ...process.env, SR2_NETEM_ACTIVE: "1" },
      stdio: "inherit",
    });
    const wrapperExit = await new Promise((resolve) =>
      child.once("exit", (code, signal) => resolve({ exit_code: code ?? 1, signal }))
    );
    fs.writeFileSync(path.join(netemDir, "netem-wrapper-exit.json"), JSON.stringify(wrapperExit, null, 2));
    const verdict = analyzeIterationDir(iterDir);
    fs.writeFileSync(path.join(iterDir, "verdict.json"), JSON.stringify(verdict, null, 2));
    return verdict;
  }

  const { harness, signaling } = resolveBinaries();
  const iterSeed = opts.seed + iterIdx;
  const script = buildScenarioScript({
    peers: opts.peers,
    hz: opts.hz,
    delay: opts.sync === "state-sync" ? 0 : opts.delay,
    durationMs: opts.durationMs,
    seed: iterSeed,
  });

  const sig = await spawnSignaling(signaling, path.join(iterDir, "signaling.log"));
  const children = [];

  try {
    const room = `kp5-${opts.provider}-${opts.sync}-${opts.peers}p-${opts.hz}hz-${iterSeed}-${process.pid}`;
    const timeoutMs =
      opts.profile === "extreme" ? 45_000 : opts.profile === "poor" ? 32_000 : 22_000;

    const configObj = {
      git: gitMetadata(),
      provider: opts.provider,
      url: sig.url,
      room,
      sync: opts.sync,
      hz: opts.hz,
      fps: opts.fps,
      peers: opts.peers,
      delay: opts.sync === "state-sync" ? 0 : opts.delay,
      window: opts.sync === "state-sync" ? 0 : opts.window,
      history: opts.history,
      units: opts.units,
      seed: iterSeed,
      end_tick: script.end_tick,
      profile: opts.profile,
      impairment: opts.impairment,
      timeout_ms: timeoutMs,
      duration_ms: script.duration_ms,
      time_to_tick_formula: script.time_to_tick_formula,
      budgets: WORKING_BUDGETS,
      actions: script.actions,
    };
    fs.writeFileSync(path.join(iterDir, "config.json"), JSON.stringify(configObj, null, 2));

    for (let slot = 0; slot < opts.peers; slot++) {
      const stdoutStream = fs.createWriteStream(path.join(iterDir, `peer-${slot}.stdout.log`));
      const stderrStream = fs.createWriteStream(path.join(iterDir, `peer-${slot}.stderr.log`));
      const child = spawn(harness, ["measure-peer", iterDir, String(slot)], {
        cwd: ROOT,
        stdio: ["ignore", "pipe", "pipe"],
      });
      child.stdout.pipe(stdoutStream);
      child.stderr.pipe(stderrStream);
      const entry = {
        slot,
        pid: child.pid,
        child,
        exited: false,
        exitCode: null,
        signal: null,
        killedByHarness: false,
        stdoutStream,
        stderrStream,
      };
      child.once("exit", (code, signal) => {
        entry.exited = true;
        entry.exitCode = code;
        entry.signal = signal;
      });
      children.push(entry);
    }

    // 1. Handshake ready barrier.
    const readyDeadline = Date.now() + 28_000;
    while (Date.now() < readyDeadline) {
      const allReady = children.every((c) => fs.existsSync(path.join(iterDir, `peer-${c.slot}-ready.json`)));
      if (allReady) break;
      const dead = children.find((c) => c.exited && !fs.existsSync(path.join(iterDir, `peer-${c.slot}-ready.json`)));
      if (dead) break;
      await sleep(15);
    }

    // 2. Release start barrier simultaneously.
    fs.writeFileSync(path.join(iterDir, "start"), String(Date.now()));

    // 3. Wait for all peer reports (or early crash / timeout).
    const reportDeadline = Date.now() + timeoutMs + 15_000;
    while (Date.now() < reportDeadline) {
      const allReported = children.every((c) => fs.existsSync(path.join(iterDir, `peer-${c.slot}-report.json`)));
      if (allReported) break;
      const deadWithoutReport = children.find(
        (c) => c.exited && !fs.existsSync(path.join(iterDir, `peer-${c.slot}-report.json`))
      );
      if (deadWithoutReport) {
        await sleep(1500);
        break;
      }
      await sleep(25);
    }

    // 4. Release finish barrier and wait cleanly for every peer child to exit.
    fs.writeFileSync(path.join(iterDir, "finish"), String(Date.now()));
    const exitDeadline = Date.now() + 5000;
    while (Date.now() < exitDeadline && children.some((c) => !c.exited)) {
      await sleep(20);
    }
  } finally {
    for (const c of children) {
      try {
        if (!c.exited) {
          c.killedByHarness = true;
          c.child.kill("SIGKILL");
        }
      } catch {}
      c.stdoutStream.end();
      c.stderrStream.end();
    }
    sig.cleanup();
    // Brief wait so SIGKILL'd children update their exit record if needed.
    await sleep(30);
    const sigExit = sig.getExit();
    const exitRecord = {
      signaling_started: true,
      signaling_exit_code: sigExit.exitCode,
      signaling_signal: sigExit.exitSignal,
      peers: children.map((c) => ({
        slot: c.slot,
        pid: c.pid,
        exited: c.exited,
        exit_code: c.exitCode,
        signal: c.signal,
        killed_by_harness: c.killedByHarness,
      })),
    };
    fs.writeFileSync(path.join(iterDir, "process-exits.json"), JSON.stringify(exitRecord, null, 2));
  }

  const deferNetemProof = Boolean(opts.singleIterDir && process.env.SR2_NETEM_ACTIVE === "1");
  const verdict = analyzeIterationDir(iterDir, { deferNetemProof });
  fs.writeFileSync(path.join(iterDir, "verdict.json"), JSON.stringify(verdict, null, 2));
  return verdict;
}

function parseArgs(argv) {
  const opts = {
    provider: "lightyear",
    sync: null,
    peers: 2,
    units: null,
    hz: 30,
    fps: 60,
    delay: null,
    window: null,
    history: 32,
    profile: "local",
    impairment: null,
    seed: 12345,
    repeat: 1,
    durationMs: 5000,
    artifactsDir: path.join(ROOT, "target/test-artifacts/p2p/kp5-bench"),
    singleIterDir: null,
    comparePair: false,
    analyzeDir: null,
    selfTest: false,
  };

  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const next = () => {
      i += 1;
      if (i >= argv.length) throw new Error(`missing value for ${a}`);
      return argv[i];
    };
    if (a === "--suite" || a === "--mode") {
      const required = a === "--suite" ? "bench" : "process";
      if (next() !== required) throw new Error(`benchmark requires ${a} ${required}`);
    } else if (a === "--provider") opts.provider = next().toLowerCase();
    else if (a === "--sync") opts.sync = next().toLowerCase();
    else if (a === "--peers") opts.peers = Number(next());
    else if (a === "--units") opts.units = Number(next());
    else if (a === "--hz" || a === "--tick-rate") opts.hz = Number(next());
    else if (a === "--fps" || a === "--frame-rate") opts.fps = Number(next());
    else if (a === "--delay" || a === "--input-delay") opts.delay = Number(next());
    else if (a === "--window" || a === "--prediction-window") opts.window = Number(next());
    else if (a === "--history" || a === "--history-window") opts.history = Number(next());
    else if (a === "--profile") opts.profile = next().toLowerCase();
    else if (a === "--impairment") opts.impairment = next().toLowerCase();
    else if (a === "--seed") opts.seed = Number(next());
    else if (a === "--repeat") opts.repeat = Number(next());
    else if (a === "--duration-ms") opts.durationMs = Number(next());
    else if (a === "--artifacts-dir") opts.artifactsDir = path.resolve(ROOT, next());
    else if (a === "--single-iter-dir") opts.singleIterDir = path.resolve(ROOT, next());
    else if (a === "--compare-pair") opts.comparePair = true;
    else if (a === "--analyze") opts.analyzeDir = path.resolve(ROOT, next());
    else if (a === "--self-test") opts.selfTest = true;
    else if (a === "--save-artifacts") { /* always saves */ }
    else if (a === "-h" || a === "--help") {
      console.log(
        "Usage: node scripts/bench-network.mjs [--provider reference|lightyear] [--sync state-sync|lockstep|rollback]\n" +
          "  [--peers 2|4|6] [--units N] [--hz 15|30|60] [--fps 30|60|120]\n" +
          "  [--delay 0|1|2] [--window 0|4|8] [--history 16|32]\n" +
          "  [--profile local|good|normal|poor|extreme] [--impairment none|app|netem]\n" +
          "  [--seed 12345] [--repeat 1] [--duration-ms 5000] [--compare-pair]\n" +
          "  [--artifacts-dir DIR] [--analyze DIR] [--self-test]"
      );
      process.exit(0);
    } else {
      throw new Error(`unknown option: ${a}`);
    }
  }

  if (opts.selfTest || opts.analyzeDir) return opts;

  if (!["reference", "lightyear"].includes(opts.provider)) {
    throw new Error(`invalid --provider '${opts.provider}'`);
  }
  if (opts.sync === null) {
    opts.sync = opts.provider === "reference" ? "state-sync" : "rollback";
  }
  if (opts.provider === "reference") {
    if (opts.sync !== "state-sync") {
      throw new Error(`--provider reference supports only --sync state-sync (got '${opts.sync}')`);
    }
    if (opts.delay !== null && opts.delay !== 0) {
      throw new Error("--provider reference does not support --delay > 0");
    }
    if (opts.window !== null && opts.window !== 0) {
      throw new Error("--provider reference does not support --window > 0");
    }
    opts.delay = 0;
    opts.window = 0;
  } else {
    if (!["lockstep", "rollback"].includes(opts.sync)) {
      throw new Error(`--provider lightyear requires --sync lockstep|rollback (got '${opts.sync}')`);
    }
    if (opts.delay === null) opts.delay = 1;
    if (opts.window === null) opts.window = opts.sync === "lockstep" ? 0 : 4;
    if (opts.sync === "lockstep" && opts.window !== 0) {
      throw new Error(`--sync lockstep requires --window 0 (got ${opts.window})`);
    }
    if (opts.sync === "rollback" && opts.window < 1) {
      throw new Error(`--sync rollback requires --window >= 1 (got ${opts.window})`);
    }
  }
  if (!Number.isInteger(opts.peers) || opts.peers < 2 || opts.peers > 6) {
    throw new Error(`invalid --peers ${opts.peers} (expected 2..6)`);
  }
  if (opts.units === null) opts.units = opts.peers;
  if (!Number.isInteger(opts.units) || opts.units < opts.peers || opts.units > 256) {
    throw new Error(`invalid --units ${opts.units} (expected ${opts.peers}..256)`);
  }
  if (!Number.isInteger(opts.hz) || opts.hz < 1 || opts.hz > 240) {
    throw new Error(`invalid --hz ${opts.hz}`);
  }
  if (!Number.isInteger(opts.fps) || opts.fps < 1 || opts.fps > 480) {
    throw new Error(`invalid --fps ${opts.fps}`);
  }
  if (opts.provider === "reference" && opts.units !== opts.peers) {
    throw new Error("reference requires one unit per peer");
  }
  if (opts.comparePair && opts.sync !== "rollback") {
    throw new Error("--compare-pair requires lightyear rollback with a nonzero window");
  }
  if (!Number.isSafeInteger(opts.durationMs) || opts.durationMs < 4000 || opts.durationMs > 6000) {
    throw new Error("--duration-ms must be an integer between 4000 and 6000");
  }
  for (const value of [opts.window, opts.delay, opts.history]) {
    if (!Number.isInteger(value) || value < 0 || value > 65535) {
      throw new Error("window, delay and history must fit an unsigned 16-bit integer");
    }
  }
  if (!Number.isInteger(opts.history) || opts.history < 16 || opts.history < opts.window) {
    throw new Error(`invalid --history ${opts.history} (must be >= 16 and >= window=${opts.window})`);
  }
  if (!Object.hasOwn(NETWORK_PROFILES, opts.profile)) {
    throw new Error(`invalid --profile '${opts.profile}'`);
  }
  if (opts.impairment === null) {
    opts.impairment = opts.profile === "local" ? "none" : "app";
  }
  if (!["none", "app", "netem"].includes(opts.impairment)) {
    throw new Error(`invalid --impairment '${opts.impairment}'`);
  }
  if (opts.profile !== "local" && opts.impairment === "none") {
    throw new Error(`non-local --profile '${opts.profile}' cannot use --impairment none (use app or netem)`);
  }
  if (!Number.isSafeInteger(opts.repeat) || opts.repeat < 1) {
    throw new Error(`invalid --repeat ${opts.repeat}`);
  }
  if (!Number.isSafeInteger(opts.seed) || opts.seed < 0 || !Number.isSafeInteger(opts.seed + (opts.repeat - 1))) {
    throw new Error("seed and repeat offsets must be nonnegative safe integers");
  }
  return opts;
}

function makePhysicsFixture(isReference, hz) {
  return {
    engine: isReference ? "sr2_simulation_reference" : "avian_3d",
    ...EXPECTED_ARENA_PHYSICS,
    substeps: isReference ? 1 : 6,
    dt: 1.0 / hz,
  };
}

async function runSelfTests() {
  const { reanalyzeMatrixDir } = await import("./run-kp5-matrix.mjs");
  const tmpBase = fs.mkdtempSync(path.join("/tmp", "sr2-bench-selftest-"));
  let passedTests = 0;
  try {
    // 1. Distribution stats exactness.
    const dist = computeDistribution([10, 20, 30, 40, 50, 60, 70, 80, 90, 100], "ms");
    assert.equal(dist.n, 10);
    assert.equal(dist.mean, 55);
    assert.equal(dist.p50, 50);
    assert.equal(dist.p95, 100);
    assert.equal(dist.max, 100);
    assert.equal(computeDistribution([], "ms").n, 0);
    passedTests++;

    // 2. Fixed wall-clock sub-tick schedule, formula, identical END (no +delay), zero-input reset before 6 RTS!
    for (const hz of [15, 30, 60]) {
      const expectedEnd = Math.floor((5000 * hz) / 1000);
      for (const delay of [0, 1, 2]) {
        const sc = buildScenarioScript({ peers: 4, hz, delay, durationMs: 5000, seed: 12345 });
        assert.equal(sc.end_tick, expectedEnd, `END must not depend on delay (hz=${hz} delay=${delay})`);
        assert.equal(sc.actions.length, 4);
        const pa = sc.actions[0];
        assert.equal(pa.filter((a) => Array.isArray(a.order)).length, 6, "must have 6 RTS orders");
        const firstRtsIdx = pa.findIndex((a) => Array.isArray(a.order));
        assert.ok(firstRtsIdx >= 1);
        assert.ok(isZeroInput(pa[firstRtsIdx - 1].input), "zero-input reset must precede first RTS order");
        assert.ok(pa[firstRtsIdx].tick > pa[firstRtsIdx - 1].tick, "RTS must be on a strictly later tick than reset");
        let prev = delay;
        const phases = new Set();
        for (const a of pa) {
          assert.equal(a.tick, Math.floor((a.at_ms * hz) / 1000) + 1 + delay);
          assert.ok(a.tick > prev && a.tick < sc.end_tick);
          phases.add(Math.floor(((a.at_ms * hz) % 1000) / 250)); // 4 phase quartiles
          prev = a.tick;
        }
        assert.ok(phases.size >= 3, `expected diverse sub-tick phases at ${hz}Hz, got ${phases.size} quartiles`);
      }
    }
    passedTests++;

    // Helper: synthesize a valid 2-peer Lightyear rollback iteration fixture.
    const writeLightyearFixture = (dir, mutateFn = () => {}) => {
      fs.mkdirSync(dir, { recursive: true });
      const endTick = 20;
      const actions = [
        [
          { at_ms: 117, tick: 5, input: { forward: 1, strafe: 0, turn: 0, world_relative: true }, order: null },
          { at_ms: 211, tick: 8, input: { forward: 0, strafe: 0, turn: 0, world_relative: true }, order: null },
          { at_ms: 319, tick: 11, input: null, order: [1001, [7.5, 5.5]] },
        ],
        [
          { at_ms: 117, tick: 5, input: { forward: -1, strafe: 0, turn: 0, world_relative: true }, order: null },
          { at_ms: 211, tick: 8, input: { forward: 0, strafe: 0, turn: 0, world_relative: true }, order: null },
          { at_ms: 319, tick: 11, input: null, order: [2001, [-7.5, -5.5]] },
        ],
      ];
      const cfg = {
        provider: "lightyear",
        sync: "rollback",
        peers: 2,
        units: 2,
        hz: 30,
        fps: 60,
        delay: 1,
        window: 4,
        history: 32,
        seed: 12345,
        end_tick: endTick,
        profile: "normal",
        impairment: "app",
        actions,
      };
      const zero = { forward: 0, strafe: 0, turn: 0, world_relative: true };
      const makePeer = (slot) => {
        const id = 1001 + slot;
        const other = slot === 0 ? 1002 : 1001;
        const ticks = [];
        for (let t = 1; t <= endTick; t++) {
          const inpA =
            t === 5
              ? { held: actions[0][0].input, orders: [] }
              : t === 8
                ? { held: zero, orders: [] }
                : t === 11
                  ? { held: zero, orders: [{ id: 1001, kind: { move: { target: [7.5, 5.5] } }, units: [1001] }] }
                  : { held: zero, orders: [] };
          const inpB =
            t === 5
              ? { held: actions[1][0].input, orders: [] }
              : t === 8
                ? { held: zero, orders: [] }
                : t === 11
                  ? { held: zero, orders: [{ id: 2001, kind: { move: { target: [-7.5, -5.5] } }, units: [1002] }] }
                  : { held: zero, orders: [] };
          ticks.push({
            epoch: 1,
            gameplay_tick: t,
            state_hash: `sh-${t}`,
            extended_state_hash: `eh-${t}`,
            inputs_by_player: { "1001": inpA, "1002": inpB },
            applied_orders:
              t === 11
                ? [
                    { tick: 11, player: 1001, order_id: 1001 },
                    { tick: 11, player: 1002, order_id: 2001 },
                  ]
                : [],
            snapshot: {
              players: [
                {
                  id: 1001,
                  id_str: "1001",
                  position: [t * 0.25, 0.6, t * 0.1],
                  velocity: [1, 0, 0],
                  yaw: 0,
                  input: zero,
                  move_target: t >= 11 ? [7.5, 5.5] : null,
                },
                {
                  id: 1002,
                  id_str: "1002",
                  position: [-t * 0.25, 0.6, -t * 0.1],
                  velocity: [-1, 0, 0],
                  yaw: 0,
                  input: zero,
                  move_target: t >= 11 ? [-7.5, -5.5] : null,
                },
              ],
            },
          });
        }
        const initial = {
          slot,
          pid: 5000 + slot,
          id,
          id_str: String(id),
          roster: [1001, 1002],
          roster_str: ["1001", "1002"],
          seed: 12345,
          peers: 2,
          sync: "rollback",
          handshake_ms: 40,
          hz: 30,
          fps: 60,
          window: 4,
          delay: 1,
          history: 32,
          units: 2,
          started: true,
          start: 15,
          substeps: 6,
          physics: makePhysicsFixture(false, 30),
          hash: "init-hash",
          poses: { players: [1001, 1002].map((id,i) => ({id, position:[i,0.6,0], color_index:i, yaw:0})) },
          neighbors: [other],
          neighbors_str: [String(other)],
        };
        const report = {
          initial,
          elapsed_us: 1_000_000,
          calculated_end_us: 900_000,
          confirmed: endTick,
          complete: true,
          failure: null,
          submitted: 3,
          records_dropped: 0,
          tx_bytes: 20_000,
          rx_bytes: 20_000,
          commands: [
            { tick: 11, player: 1001, id: 1001, epoch: 1 },
            { tick: 11, player: 1002, id: 2001, epoch: 1 },
          ],
          pauses: [],
          impairment: { packets_seen: 40, packets_delayed: 40, packets_dropped: 1 },
          peak_history: { total_history_bytes: 128_000, snapshot_serialized_bytes: 512, checkpoint_serialized_bytes: 1024 },
          perf: {
            step_samples: Array.from({ length: endTick }, (_, idx) => ({
              tick: idx + 1,
              step_us: 1000,
              snapshot_save_us: 200,
              total_us: 1200,
            })),
            rollback_samples: [
              { restore_tick: 9, replay_from_tick: 10, replay_to_tick: 12, depth: 3, restore_us: 300, replay_frame_us: 2400, max_provisional_pos_err_m: 0.12 },
            ],
            command_latencies: [
              { kind: "direct_control", apply_tick: 5, order_id: null, local_effect_us: 35_000, confirmed_us: 95_000 },
              { kind: "direct_control", apply_tick: 8, order_id: null, local_effect_us: 38_000, confirmed_us: 98_000 },
              { kind: "rts_order", apply_tick: 11, order_id: id, local_effect_us: 40_000, confirmed_us: 110_000 },
            ],
            confirm_lag_ticks_samples: [2, 2, 1],
          },
        };
        const frames = [{ frame: 1, wall_us: 16_000, replay_us: 2400, work_us: 3000 }];
        const timeline = actions[slot].map((a, idx) => ({ submit_us: a.at_ms * 1000, action: idx, tick: a.tick }));
        return { initial, report, ticks, frames, timeline };
      };
      const peers = [makePeer(0), makePeer(1)];
      const exits = {
        signaling_started: true,
        signaling_exit_code: null,
        signaling_signal: "SIGKILL",
        peers: [
          { slot: 0, pid: 5000, exited: true, exit_code: 0, signal: null, killed_by_harness: false },
          { slot: 1, pid: 5001, exited: true, exit_code: 0, signal: null, killed_by_harness: false },
        ],
      };
      mutateFn(cfg, peers, exits);
      fs.writeFileSync(path.join(dir, "config.json"), JSON.stringify(cfg));
      fs.writeFileSync(path.join(dir, "process-exits.json"), JSON.stringify(exits));
      peers.forEach((p, idx) => {
        fs.writeFileSync(path.join(dir, `peer-${idx}-ready.json`), JSON.stringify(p.initial));
        fs.writeFileSync(path.join(dir, `peer-${idx}-report.json`), JSON.stringify(p.report));
        fs.writeFileSync(path.join(dir, `peer-${idx}-ticks.jsonl`), p.ticks.map((x) => JSON.stringify(x)).join("\n") + (p.ticks.length ? "\n" : ""));
        fs.writeFileSync(path.join(dir, `peer-${idx}-frames.jsonl`), p.frames.map((x) => JSON.stringify(x)).join("\n") + (p.frames.length ? "\n" : ""));
        fs.writeFileSync(path.join(dir, `peer-${idx}-timeline.jsonl`), p.timeline.map((x) => JSON.stringify(x)).join("\n") + (p.timeline.length ? "\n" : ""));
      });
    };

    // 3. Valid Lightyear fixture passes both correctness AND budgets.
    const dOk = path.join(tmpBase, "ok");
    writeLightyearFixture(dOk);
    const vOk = analyzeIterationDir(dOk);
    assert.equal(vOk.correctness_passed, true, `valid fixture failed: ${vOk.failures}`);
    assert.equal(vOk.budget_passed, true, `valid fixture violated budgets: ${JSON.stringify(vOk.budget_violations)}`);
    passedTests++;

    // 4. Slow single peer fails budget ONLY while correctness stays TRUE (budgets separated from correctness!).
    const dSlow = path.join(tmpBase, "slow-peer");
    writeLightyearFixture(dSlow, (_cfg, peers) => {
      peers[0].report.perf.command_latencies[0].local_effect_us = 10_000;
      peers[1].report.perf.command_latencies[0].local_effect_us = 120_000;
    });
    const vSlow = analyzeIterationDir(dSlow);
    assert.equal(vSlow.correctness_passed, true);
    assert.equal(vSlow.budget_passed, false);
    assert.ok(vSlow.budget_violations.some((b) => b.slot === 1 && b.metric === "direct_control_local_p95_ms"));
    passedTests++;

    // 5. Missing tick gap & extended hash divergence fail correctness while budget stays independently evaluated.
    const dGap = path.join(tmpBase, "gap");
    writeLightyearFixture(dGap, (_cfg, peers) => {
      peers[1].ticks = peers[1].ticks.filter((r) => r.gameplay_tick !== 12);
    });
    const vGap = analyzeIterationDir(dGap);
    assert.equal(vGap.correctness_passed, false);
    assert.equal(vGap.budget_passed, true, "budget_passed must stay separate from correctness_passed");
    assert.ok(vGap.failures.some((f) => f.includes("gap on peer 1 at tick 12")));

    const dDiff = path.join(tmpBase, "diff");
    writeLightyearFixture(dDiff, (_cfg, peers) => {
      peers[1].ticks[13].extended_state_hash = "corrupted-eh-14";
    });
    const vDiff = analyzeIterationDir(dDiff);
    assert.equal(vDiff.correctness_passed, false);
    assert.equal(vDiff.first_diff?.tick, 14);
    assert.equal(vDiff.first_diff?.field, "extended_state_hash");
    passedTests++;

    // 6. Empty telemetry (frames, step_samples, t_local_effect, confirmations) & missing/non-zero process exits MUST fail!
    const dNoFrames = path.join(tmpBase, "no-frames");
    for (const field of ["player", "tick"]) {
      const d = path.join(tmpBase, "wrong-order-" + field);
      writeLightyearFixture(d, (_cfg, peers) => { peers[0].report.commands[0][field]++; });
      assert.equal(analyzeIterationDir(d).correctness_passed, false);
    }
    writeLightyearFixture(dNoFrames, (_cfg, peers) => { peers[0].frames = []; });
    assert.equal(analyzeIterationDir(dNoFrames).correctness_passed, false);

    const dNoSteps = path.join(tmpBase, "no-steps");
    writeLightyearFixture(dNoSteps, (_cfg, peers) => { peers[0].report.perf.step_samples = []; });
    const vNoSteps = analyzeIterationDir(dNoSteps);
    assert.equal(vNoSteps.correctness_passed, false);
    assert.equal(vNoSteps.budget_passed, false, "missing required budget metric must fail budget");

    const dNoLocalLat = path.join(tmpBase, "no-local-lat");
    writeLightyearFixture(dNoLocalLat, (_cfg, peers) => {
      peers[0].report.perf.command_latencies[2].local_effect_us = null;
    });
    assert.equal(analyzeIterationDir(dNoLocalLat).correctness_passed, false);

    const dNoConf = path.join(tmpBase, "no-conf");
    writeLightyearFixture(dNoConf, (_cfg, peers) => {
      peers[0].report.perf.command_latencies[2].confirmed_us = null;
    });
    assert.equal(analyzeIterationDir(dNoConf).correctness_passed, false);

    const dBadExit = path.join(tmpBase, "bad-exit");
    writeLightyearFixture(dBadExit, (_cfg, _peers, exits) => { exits.peers[1].exit_code = 137; });
    assert.equal(analyzeIterationDir(dBadExit).correctness_passed, false);

    const dCorrupt = path.join(tmpBase, "corrupt-json");
    writeLightyearFixture(dCorrupt);
    fs.writeFileSync(path.join(dCorrupt, "peer-0-ticks.jsonl"), "{broken json\n");
    assert.equal(analyzeIterationDir(dCorrupt).correctness_passed, false);
    passedTests++;

    // 7. RTS MoveTo cancelled by held input OR missing move_target MUST fail!
    const dBadRts = path.join(tmpBase, "bad-rts");
    writeLightyearFixture(dBadRts, (_cfg, peers) => {
      peers[0].ticks[10].snapshot.players[0].move_target = null;
      peers[1].ticks[10].snapshot.players[0].move_target = null;
    });
    const vBadRts = analyzeIterationDir(dBadRts);
    assert.equal(vBadRts.correctness_passed, false);
    assert.ok(vBadRts.failures.some((f) => f.includes("did not activate move_target")));

    const dDup = path.join(tmpBase, "dup");
    writeLightyearFixture(dDup, (_cfg, peers) => {
      peers[0].report.commands.push({ tick: 12, player: 1001, id: 1001, epoch: 1 });
    });
    assert.equal(analyzeIterationDir(dDup).correctness_passed, false);
    passedTests++;

    // 8. Reference inter-peer deviation with u64 IDs > 2^53 (which collide in IEEE-754!),
    //    offset sim_tick alignment, separate Phase 1.5 tolerance PASS/FAIL, and forbidden fake confirmations!
    const writeRefFixture = (dir, mutateFn = () => {}) => {
      fs.mkdirSync(dir, { recursive: true });
      const endTick = 20;
      // These two u64 IDs are > 2^53 and collapse to the EXACT SAME JS Number!
      const id0 = "14987654321098765431";
      const id1 = "14987654321098765432";
      const zero = { forward: 0, strafe: 0, turn: 0, world_relative: true };
      const actions = [
        [
          { at_ms: 117, tick: 4, input: { forward: 1, strafe: 0, turn: 0, world_relative: true }, order: null },
          { at_ms: 211, tick: 7, input: zero, order: null },
          { at_ms: 319, tick: 10, input: null, order: [1001, [7.5, 5.5]] },
        ],
        [
          { at_ms: 117, tick: 4, input: { forward: -1, strafe: 0, turn: 0, world_relative: true }, order: null },
          { at_ms: 211, tick: 7, input: zero, order: null },
          { at_ms: 319, tick: 10, input: null, order: [2001, [-7.5, -5.5]] },
        ],
      ];
      const cfg = {
        provider: "reference",
        sync: "state-sync",
        peers: 2,
        units: 2,
        hz: 30,
        fps: 60,
        delay: 0,
        window: 0,
        history: 32,
        seed: 12345,
        end_tick: endTick,
        profile: "local",
        impairment: "none",
        actions,
      };
      const makeRefPeer = (slot, simOffset, posSkewX) => {
        const myId = slot === 0 ? id0 : id1;
        const otherId = slot === 0 ? id1 : id0;
        const ticks = [];
        for (let t = 1; t <= endTick; t++) {
          const st = simOffset + t;
          ticks.push({
            tick: t,
            sim_tick: st,
            state_hash: posSkewX === 0 ? `rh-${st}` : `rh-${st}-p${slot}`,
            snapshot: {
              tick: st,
              players: [
                {
                  id: Number(id0),
                  id_str: id0,
                  position: [st * 0.2 + posSkewX, 0.6, 0],
                  velocity: [1.0 + posSkewX * 2, 0, 0],
                  yaw: posSkewX * 0.2,
                  input: zero,
                  move_target: t >= 10 ? [7.5, 5.5] : null,
                },
                {
                  id: Number(id1),
                  id_str: id1,
                  position: [-st * 0.2, 0.6, 0],
                  velocity: [-1.0, 0, 0],
                  yaw: 0,
                  input: zero,
                  move_target: t >= 10 ? [-7.5, -5.5] : null,
                },
              ],
            },
          });
        }
        const initial = {
          slot,
          pid: 6000 + slot,
          id: Number(myId),
          id_str: myId,
          roster: [Number(id0), Number(id1)],
          roster_str: [id0, id1],
          seed: 12345,
          peers: 2,
          sync: "state-sync",
          handshake_ms: 25,
          hz: 30,
          fps: 60,
          window: 0,
          delay: 0,
          history: 32,
          units: 2,
          started: true,
          start: simOffset,
          substeps: 1,
          physics: makePhysicsFixture(true, 30),
          hash: "ref-init",
          neighbors: [Number(otherId)],
          neighbors_str: [otherId],
        };
        const report = {
          initial,
          elapsed_us: 1_000_000,
          calculated_end_us: 1_000_000,
          confirmed: null,
          complete: true,
          failure: null,
          submitted: 3,
          records_dropped: 0,
          tx_bytes: 4000,
          rx_bytes: 4000,
          commands: [],
          pauses: [],
          peak_history: { total_history_bytes: 24_000 },
          perf: {
            step_samples: Array.from({ length: endTick }, (_, idx) => ({ tick: idx + 1, step_us: 50, snapshot_save_us: 20, total_us: 70 })),
            rollback_samples: [],
            command_latencies: [
              { kind: "direct_control", apply_tick: 4, order_id: null, local_effect_us: 15_000, confirmed_us: null },
              { kind: "direct_control", apply_tick: 7, order_id: null, local_effect_us: 18_000, confirmed_us: null },
              { kind: "rts_order", apply_tick: 10, order_id: slot === 0 ? 1001 : 2001, local_effect_us: 22_000, confirmed_us: null },
            ],
            confirm_lag_ticks_samples: [],
          },
        };
        const frames = [{ frame: 1, wall_us: 16_000, replay_us: 0, work_us: 100 }];
        const timeline = actions[slot].map((a, idx) => ({ submit_us: a.at_ms * 1000, action: idx, tick: a.tick }));
        return { initial, report, ticks, frames, timeline };
      };
      const peers = [makeRefPeer(0, 40, 0), makeRefPeer(1, 41, 0.9)]; // 19/20 sim_ticks overlap, 0.9m > 0.75m Phase 1.5 limit!
      const exits = {
        signaling_started: true,
        peers: [
          { slot: 0, pid: 6000, exited: true, exit_code: 0, signal: null, killed_by_harness: false },
          { slot: 1, pid: 6001, exited: true, exit_code: 0, signal: null, killed_by_harness: false },
        ],
      };
      mutateFn(cfg, peers, exits);
      fs.writeFileSync(path.join(dir, "config.json"), JSON.stringify(cfg));
      fs.writeFileSync(path.join(dir, "process-exits.json"), JSON.stringify(exits));
      peers.forEach((p, idx) => {
        fs.writeFileSync(path.join(dir, `peer-${idx}-ready.json`), JSON.stringify(p.initial));
        fs.writeFileSync(path.join(dir, `peer-${idx}-report.json`), JSON.stringify(p.report));
        fs.writeFileSync(path.join(dir, `peer-${idx}-ticks.jsonl`), p.ticks.map((x) => JSON.stringify(x)).join("\n") + "\n");
        fs.writeFileSync(path.join(dir, `peer-${idx}-frames.jsonl`), p.frames.map((x) => JSON.stringify(x)).join("\n") + "\n");
        fs.writeFileSync(path.join(dir, `peer-${idx}-timeline.jsonl`), p.timeline.map((x) => JSON.stringify(x)).join("\n") + "\n");
      });
    };

    const dRef = path.join(tmpBase, "ref-u64");
    writeRefFixture(dRef);
    const vRef = analyzeIterationDir(dRef);
    assert.equal(vRef.correctness_passed, true, `ref fixture failed: ${vRef.failures}`);
    assert.equal(vRef.reference_deviation.common_sim_ticks, 19);
    assert.ok(Math.abs(vRef.reference_deviation.pos_err_xz_m.max - 0.9) < 1e-6);
    assert.equal(vRef.reference_deviation.worst_attribution.pos.player_id_str, "14987654321098765431");
    assert.equal(vRef.reference_deviation.phase15_tolerance.passed, false, "0.9m must fail Phase 1.5 tolerance separately");
    assert.equal(vRef.budget_passed, true, "budgets must remain separate from Phase 1.5 tolerance");

    // Fake confirmation on reference MUST fail!
    const dRefFakeConf = path.join(tmpBase, "ref-fake-conf");
    writeRefFixture(dRefFakeConf, (_cfg, peers) => { peers[0].report.confirmed = 20; });
    assert.equal(analyzeIterationDir(dRefFakeConf).correctness_passed, false);

    // Zero overlap sim_ticks on reference MUST fail!
    const dRefNoOverlap = path.join(tmpBase, "ref-no-overlap");
    writeRefFixture(dRefNoOverlap, (_cfg, peers) => {
      peers[1].ticks.forEach((t, idx) => { t.sim_tick = 200 + idx; });
    });
    assert.equal(analyzeIterationDir(dRefNoOverlap).correctness_passed, false);
    passedTests++;

    // 9. analyzeRunDir & reanalyzeMatrixDir reject incomplete runs, missing repeats, non-zero exit codes, and cross-cell Lockstep<->Rollback diffs!
    const matDir = path.join(tmpBase, "matrix-neg");
    const cellLsRun = path.join(matDir, "B-LS", "run-ls");
    const cellRbRun = path.join(matDir, "B-RB", "run-rb");
    writeLightyearFixture(path.join(cellLsRun, "iter-01"), (cfg, peers) => {
      cfg.sync = "lockstep";
      cfg.window = 0;
      peers.forEach((p) => { p.initial.sync = "lockstep"; p.initial.window = 0; });
    });
    writeLightyearFixture(path.join(cellRbRun, "iter-01"));
    fs.writeFileSync(
      path.join(cellLsRun, "run-manifest.json"),
      JSON.stringify({
        status: "completed",
        expected_iter_dirs: ["iter-01"],
        options: { provider: "lightyear", sync: "lockstep", peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 0, history: 32, profile: "normal", impairment: "app", seed: 12345, repeat: 1, comparePair: false },
      })
    );
    fs.writeFileSync(
      path.join(cellRbRun, "run-manifest.json"),
      JSON.stringify({
        status: "completed",
        expected_iter_dirs: ["iter-01"],
        options: { provider: "lightyear", sync: "rollback", peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 4, history: 32, profile: "normal", impairment: "app", seed: 12345, repeat: 1, comparePair: false },
      })
    );
    // 9a. Valid cross-cell matrix passes AND detects cross-mode pair B-LS <-> B-RB!
    const baseManifest = {
      stage: "B",
      matrix_dir: matDir,
      cells: [
        { id: "B-LS", stage: "B", provider: "lightyear", sync: "lockstep", peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 0, history: 32, profile: "normal", impairment: "app", seed: 12345, repeat: 1, comparePair: false, status: "completed", exit_code: 0, run_root: cellLsRun },
        { id: "B-RB", stage: "B", provider: "lightyear", sync: "rollback", peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 4, history: 32, profile: "normal", impairment: "app", seed: 12345, repeat: 1, comparePair: false, status: "completed", exit_code: 0, run_root: cellRbRun },
      ],
    };
    fs.writeFileSync(path.join(matDir, "matrix-manifest.json"), JSON.stringify(baseManifest));
    const repGood = reanalyzeMatrixDir(matDir, { quiet: true });
    assert.equal(repGood.all_correctness_passed, true, `valid matrix failed: ${JSON.stringify(repGood.cells.map((c) => c.failures))}`);
    assert.equal(repGood.cross_mode_pairs.length, 1, "must auto-compare compatible Lockstep<->Rollback cells in main matrix");
    assert.equal(repGood.cross_mode_pairs[0].passed, true);

    // 9b. Non-zero exit_code MUST fail even when offline files look green!
    baseManifest.cells[0].exit_code = 1;
    fs.writeFileSync(path.join(matDir, "matrix-manifest.json"), JSON.stringify(baseManifest));
    const repBadExit = reanalyzeMatrixDir(matDir, { quiet: true });
    assert.equal(repBadExit.all_correctness_passed, false);
    assert.equal(repBadExit.cells[0].correctness_passed, false);
    baseManifest.cells[0].exit_code = 0;

    // 9c. Pending/incomplete cell MUST fail!
    baseManifest.cells[1].status = "running";
    fs.writeFileSync(path.join(matDir, "matrix-manifest.json"), JSON.stringify(baseManifest));
    assert.equal(reanalyzeMatrixDir(matDir, { quiet: true }).all_correctness_passed, false);
    baseManifest.cells[1].status = "completed";

    // 9d. Missing repeat (repeat=2 expected, only iter-01 present) MUST fail!
    baseManifest.cells[1].repeat = 2;
    fs.writeFileSync(path.join(matDir, "matrix-manifest.json"), JSON.stringify(baseManifest));
    assert.equal(reanalyzeMatrixDir(matDir, { quiet: true }).all_correctness_passed, false);
    baseManifest.cells[1].repeat = 1;

    // 9e. Cross-cell Lockstep<->Rollback divergence MUST fail matrix!
    writeLightyearFixture(path.join(cellRbRun, "iter-01"), (_cfg, peers) => {
      peers[0].ticks[7].state_hash = "diverged-8";
      peers[1].ticks[7].state_hash = "diverged-8";
    });
    fs.writeFileSync(path.join(matDir, "matrix-manifest.json"), JSON.stringify(baseManifest));
    const repCrossDiff = reanalyzeMatrixDir(matDir, { quiet: true });
    assert.equal(repCrossDiff.all_correctness_passed, false);
    assert.equal(repCrossDiff.cross_mode_pairs[0].passed, false);
    assert.equal(repCrossDiff.cross_mode_pairs[0].first_diff?.tick, 8);
    passedTests++;

    // 10. Extra unit movement check rejects partial movement (only 1/2 moved).
    const dExtra = path.join(tmpBase, "extra-partial");
    writeLightyearFixture(dExtra, (cfg, peers) => {
      cfg.units = 4;
      peers.forEach((p) => {
        p.initial.units = 4;
        p.ticks.forEach((rec, idx) => {
          rec.snapshot.players.push(
            { id: 10_000_001, id_str: "10000001", position: [idx * 0.2, 0.6, 0], velocity: [0, 0, 0], yaw: 0, input: { forward: 0, strafe: 0, turn: 0, world_relative: true }, move_target: null },
            { id: 10_000_002, id_str: "10000002", position: [5.0, 0.6, 5.0], velocity: [0, 0, 0], yaw: 0, input: { forward: 0, strafe: 0, turn: 0, world_relative: true }, move_target: null }
          );
        });
      });
    });
    const vExtra = analyzeIterationDir(dExtra);
    assert.equal(vExtra.correctness_passed, false);
    assert.ok(vExtra.failures.some((f) => f.includes("extra_units movement incomplete: only 1/2")));
    passedTests++;

    console.log(`  [PASS] bench-network.mjs & matrix analytics/verifier self-tests (${passedTests}/${passedTests})`);
  } finally {
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.selfTest) {
    await runSelfTests();
    return;
  }

  if (opts.analyzeDir) {
    const dir = opts.analyzeDir;
    if (fs.existsSync(path.join(dir, "config.json"))) {
      const verdict = analyzeIterationDir(dir);
      console.log(JSON.stringify(verdict, null, 2));
      process.exitCode = verdict.correctness_passed ? 0 : 1;
    } else if (fs.existsSync(path.join(dir, "run-manifest.json"))) {
      const runVerdict = analyzeRunDir(dir);
      console.log(JSON.stringify(runVerdict, null, 2));
      process.exitCode = runVerdict.correctness_passed ? 0 : 1;
    } else {
      throw new Error(`missing config.json or run-manifest.json in ${dir}`);
    }
    return;
  }

  if (opts.singleIterDir) {
    const v = await runSingleIteration(opts, 0, opts.singleIterDir);
    process.exitCode = v.correctness_passed ? 0 : 1;
    return;
  }

  const runStamp = `${Date.now()}-${process.pid}`;
  const runRoot = path.join(
    opts.artifactsDir,
    `bench-${opts.provider}-${opts.sync}-${opts.peers}p-${opts.units}u-${opts.hz}hz-d${opts.delay}-w${opts.window}-h${opts.history}-${opts.profile}-${opts.impairment}-${runStamp}`
  );
  fs.mkdirSync(runRoot, { recursive: true });

  const expDirs = expectedIterNames(opts.repeat, opts.comparePair, opts.provider);
  const runManifest = {
    run_root: runRoot,
    started_at: new Date().toISOString(),
    completed_at: null,
    status: "running",
    git: gitMetadata(),
    options: opts,
    expected_iter_dirs: expDirs,
    completed_iter_dirs: [],
  };
  const writeRunManifest = () =>
    fs.writeFileSync(path.join(runRoot, "run-manifest.json"), JSON.stringify(runManifest, null, 2));
  // Write run-manifest BEFORE starting iteration 0 so partial/aborted runs are explicitly marked!
  writeRunManifest();

  const verdicts = [];
  const pairCrossChecks = [];

  for (let i = 0; i < opts.repeat; i++) {
    const iterName = `iter-${String(i + 1).padStart(2, "0")}`;
    if (opts.comparePair && opts.provider === "lightyear") {
      const lDir = path.join(runRoot, `${iterName}-lockstep`);
      const rDir = path.join(runRoot, `${iterName}-rollback`);
      const vL = await runSingleIteration({ ...opts, sync: "lockstep", window: 0 }, i, lDir);
      runManifest.completed_iter_dirs.push(`${iterName}-lockstep`);
      writeRunManifest();
      const vR = await runSingleIteration({ ...opts, sync: "rollback", window: Math.max(1, opts.window) }, i, rDir);
      runManifest.completed_iter_dirs.push(`${iterName}-rollback`);
      writeRunManifest();
      const cmp = compareLockstepVsRollbackDirs(lDir, rDir);
      verdicts.push(vL, vR);
      pairCrossChecks.push({ iter: i + 1, ...cmp });
      console.log(
        `  [${vL.correctness_passed && vR.correctness_passed && cmp.passed ? "PASS" : "FAIL"}] pair ${i + 1}/${opts.repeat} ` +
          `lockstep(ok=${vL.correctness_passed},conf_p95=${vL.worst_peer.confirmation_p95_ms?.toFixed(1) ?? "N/A"}ms) ` +
          `rollback(ok=${vR.correctness_passed},conf_p95=${vR.worst_peer.confirmation_p95_ms?.toFixed(1) ?? "N/A"}ms,rb=${vR.worst_peer.max_rollback_count ?? "N/A"}) ` +
          `cross=${cmp.matched_ticks}/${cmp.expected_ticks}`
      );
      if (!vL.correctness_passed) console.log(`    Lockstep failures: ${vL.failures.slice(0, 4).join("; ")}`);
      if (!vR.correctness_passed) console.log(`    Rollback failures: ${vR.failures.slice(0, 4).join("; ")}`);
      if (!cmp.passed) console.log(`    Cross failures: ${cmp.failures.slice(0, 4).join("; ")}`);
    } else {
      const iterDir = path.join(runRoot, iterName);
      const v = await runSingleIteration(opts, i, iterDir);
      runManifest.completed_iter_dirs.push(iterName);
      writeRunManifest();
      verdicts.push(v);
      const wp = v.worst_peer;
      const p15Tag = v.reference_deviation
        ? ` p15=${v.reference_deviation.phase15_tolerance.passed ? "PASS" : "FAIL"}(pos_max=${v.reference_deviation.pos_err_xz_m.max?.toFixed(3) ?? "N/A"}m,vel_p95=${v.reference_deviation.vel_err_xz_mps.p95?.toFixed(3) ?? "N/A"}m/s,cov=${(v.reference_deviation.sim_tick_coverage_ratio * 100).toFixed(0)}%)`
        : "";
      console.log(
        `  [${v.correctness_passed ? "PASS" : "FAIL"}] ${opts.provider}/${opts.sync} ${i + 1}/${opts.repeat} ` +
          `(${opts.peers}p/${opts.units}u ${opts.hz}Hz@${opts.fps}fps d=${opts.delay} W=${opts.window} H=${opts.history} ${opts.profile}/${opts.impairment}) ` +
          `dc_p95=${wp.direct_control_local_p95_ms?.toFixed(1) ?? "N/A"}ms ` +
          `rts_p95=${wp.rts_order_local_p95_ms?.toFixed(1) ?? "N/A"}ms ` +
          `conf_p95=${wp.confirmation_p95_ms?.toFixed(1) ?? "N/A"}ms ` +
          `step_p95=${wp.step_plus_save_p95_ms?.toFixed(2) ?? "N/A"}ms ` +
          `tx=${wp.outbound_app_kib_s?.toFixed(1) ?? "N/A"}KiB/s ` +
          `budget=${v.budget_applicable ? (v.budget_passed ? "OK" : "OVER") : "STRESS"}${p15Tag}`
      );
      if (!v.correctness_passed) {
        console.log(`    Failures: ${v.failures.slice(0, 5).join("; ")}`);
      }
    }
  }

  runManifest.status = "completed";
  runManifest.completed_at = new Date().toISOString();
  writeRunManifest();

  const summary = {
    run_root: runRoot,
    git: gitMetadata(),
    options: opts,
    expected_runs: expDirs.length,
    total_runs: verdicts.length,
    correctness_passed_count: verdicts.filter((v) => v.correctness_passed).length,
    all_correctness_passed:
      verdicts.length === expDirs.length &&
      verdicts.every((v) => v.correctness_passed) &&
      pairCrossChecks.every((c) => c.passed),
    all_budgets_passed:
      verdicts.length === expDirs.length &&
      verdicts.filter((v) => v.budget_applicable).every((v) => v.budget_passed === true),
    pair_cross_checks: pairCrossChecks,
    verdicts,
  };
  const reportPath = path.join(runRoot, "summary.json");
  fs.writeFileSync(reportPath, JSON.stringify(summary, null, 2));
  console.log(`Artifacts saved to: ${reportPath}`);
  process.exitCode = summary.all_correctness_passed ? 0 : 1;
}

if (import.meta.url === `file://${process.argv[1]}`) {
  main().catch((err) => {
    console.error(`bench-network error: ${err?.stack || err}`);
    process.exitCode = 1;
  });
}
