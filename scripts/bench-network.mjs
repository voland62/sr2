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

/**
 * Generates an identical, deterministic 5-second mixed Direct-Control + RTS scenario for N peers.
 *
 * Time-to-tick mapping (docs/PHASE1_6_BENCHMARK.md §3.1):
 *   base_tick = max(1, floor(target_ms * hz / 1000))
 *   at_ms     = ceil(base_tick * 1000 / hz)
 *   tick      = base_tick + delay
 * Because `at_ms` lies strictly after `(base_tick - 1)`'s tick boundary, prior to `at_ms`
 * every peer has `calculated <= base_tick - 1` and `latest_local_tick <= base_tick - 1 + delay`,
 * guaranteeing `tick > latest_local_tick` and `tick > delay` across all Hz/FPS/delay combinations.
 */
export function buildScenarioScript({ peers, hz, delay, durationMs = 5000, seed = 12345 }) {
  const dur = Math.max(4000, Math.min(6000, durationMs));
  const rawSchedule = [
    // Phase 1: Regular direct-control held movement changes (converge + lateral strafe)
    { tMs: 400, kind: "direct", phase: 0 },
    { tMs: 800, kind: "direct", phase: 1 },
    { tMs: 1200, kind: "direct", phase: 2 },
    { tMs: 1600, kind: "direct", phase: 3 },
    // Phase 2: One-shot RTS orders to waypoints (collision near center + spread)
    { tMs: 2100, kind: "rts", phase: 0 },
    { tMs: 2700, kind: "rts", phase: 1 },
    { tMs: 3300, kind: "rts", phase: 2 },
    // Phase 3: Direct-control override + clean stop
    { tMs: 3850, kind: "direct", phase: 4 },
    { tMs: 4250, kind: "direct", phase: 5 },
    { tMs: 4600, kind: "stop", phase: 6 },
  ].filter((e) => e.tMs <= dur - 350);

  const directPatterns = [
    { forward: 1, strafe: 0, turn: 0, world_relative: true },
    { forward: 1, strafe: 1, turn: 0, world_relative: true },
    { forward: 0, strafe: -1, turn: 0, world_relative: true },
    { forward: -1, strafe: 1, turn: 0, world_relative: true },
    { forward: -1, strafe: 0, turn: 0, world_relative: true },
    { forward: 0, strafe: 1, turn: 0, world_relative: true },
  ];
  const zeroInput = { forward: 0, strafe: 0, turn: 0, world_relative: true };

  const actions = [];
  let maxActionTick = 0;

  for (let slot = 0; slot < peers; slot++) {
    const signX = slot % 2 === 0 ? 1 : -1;
    const signZ = slot % 3 === 0 ? 1 : -1;
    const peerActions = [];
    let prevTick = delay;
    let rtsSeq = 1;

    for (const ev of rawSchedule) {
      let baseTick = Math.max(1, Math.floor((ev.tMs * hz) / 1000));
      let tick = baseTick + delay;
      if (tick <= prevTick) {
        tick = prevTick + 1;
        baseTick = tick - delay;
      }
      const at_ms = Math.floor((baseTick * 1000) / hz);
      prevTick = tick;
      maxActionTick = Math.max(maxActionTick, tick);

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
        const waypoints = [
          [signX * 1.5, signZ * 1.5],
          [-signX * (4.0 + slot * 1.2), signZ * (3.0 + slot * 0.8)],
          [signX * (2.5 + slot * 0.7), -signZ * (4.5 - slot * 0.5)],
        ];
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

  const endTick = Math.max(maxActionTick + Math.max(4, Math.ceil(hz * 0.25)), Math.floor((dur * hz) / 1000) + delay);
  return {
    duration_ms: dur,
    seed,
    hz,
    delay,
    end_tick: endTick,
    time_to_tick_formula: "base_tick=max(1,floor(t_ms*hz/1000)); at_ms=floor(base_tick*1000/hz); tick=base_tick+delay",
    actions,
  };
}

function readJson(file) {
  return JSON.parse(fs.readFileSync(file, "utf8"));
}

function readJsonlChecked(file) {
  if (!fs.existsSync(file)) return { records: [], parseError: null };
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

function readJsonl(file) {
  const { records, parseError } = readJsonlChecked(file);
  if (parseError) throw new Error(`malformed JSONL in ${parseError}`);
  return records;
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
 * Reproduces identical correctness verdict, budget verdict, per-peer metrics, and first_diff
 * without spawning any processes or touching the network.
 */
export function analyzeIterationDir(iterDir, { deferNetemProof = false } = {}) {
  const cfgPath = path.join(iterDir, "config.json");
  if (!fs.existsSync(cfgPath)) {
    return {
      iter_dir: iterDir,
      correctness_passed: false,
      budget_passed: false,
      budget_applicable: false,
      failures: [`missing ${cfgPath}`],
      budget_violations: [],
      first_diff: null,
      peers: [],
      summary: {},
    };
  }

  const cfg = readJson(cfgPath);
  const failures = [];
  const budgetViolations = [];
  let firstDiff = null;

  const isReference = cfg.provider === "reference" || cfg.sync === "state-sync";
  const isRollback = cfg.sync === "rollback";
  const budgetApplicable = WORKING_BUDGETS.budget_profiles.includes(cfg.profile);
  const tickPeriodMs = 1000.0 / cfg.hz;
  const stepSaveBudgetMs = tickPeriodMs * WORKING_BUDGETS.step_plus_save_tick_fraction;

  const peerReports = [];
  const peerFinalTicks = []; // Map<tick, record> per peer (latest post-replay version)
  const expectedRoster = Array.from({ length: cfg.peers }, (_, idx) => 1001 + idx);

  for (let i = 0; i < cfg.peers; i++) {
    const repPath = path.join(iterDir, `peer-${i}-report.json`);
    const ticksPath = path.join(iterDir, `peer-${i}-ticks.jsonl`);
    const framesPath = path.join(iterDir, `peer-${i}-frames.jsonl`);
    if (!fs.existsSync(repPath)) {
      failures.push(`peer ${i}: missing peer-${i}-report.json`);
      continue;
    }
    const rep = readJson(repPath);
    const parsedTicks = readJsonlChecked(ticksPath);
    if (parsedTicks.parseError) failures.push(`peer ${i}: ${parsedTicks.parseError}`);
    const rawTicks = parsedTicks.records;
    const parsedFrames = readJsonlChecked(framesPath);
    if (parsedFrames.parseError) failures.push(`peer ${i}: ${parsedFrames.parseError}`);
    const rawFrames = parsedFrames.records;
    peerReports.push({ slot: i, rep, rawTicks, rawFrames });

    const finalByTick = new Map();
    for (const rec of rawTicks) {
      if (!isReference && rec.epoch === 0) {
        failures.push(`peer ${i}: invalid epoch=0 tick record at tick ${rec.gameplay_tick}`);
      }
      const tickNum = rec.gameplay_tick ?? rec.tick;
      if (typeof tickNum === "number") {
        finalByTick.set(tickNum, rec);
      }
    }
    peerFinalTicks.push({ slot: i, map: finalByTick });
  }

  if (peerReports.length !== cfg.peers) {
    failures.push(`expected ${cfg.peers} peer reports, got ${peerReports.length}`);
  }

  // Verify netem proof if impairment == "netem" (skipped only inside the inner namespace
  // run before netem-p2p.sh writes netem/netem.json; always enforced by the outer analyzer).
  let netemProof = null;
  if (cfg.impairment === "netem" && !deferNetemProof) {
    const netemFile = path.join(iterDir, "netem", "netem.json");
    if (!fs.existsSync(netemFile)) {
      failures.push("netem mode requested but netem/netem.json proof is missing");
    } else {
      netemProof = readJson(netemFile);
      if (!netemProof.observed || netemProof.harnessExit !== 0) {
        failures.push(
          `netem proof failed: packets=${netemProof.packets} drops=${netemProof.drops} harnessExit=${netemProof.harnessExit}`
        );
      }
    }
  }

  // Check distinct PIDs, agreed config, roster, initial hash, full mesh, and exact-once orders.
  const seenPids = new Set();
  const seenIds = new Set();
  let agreedInitialHash = null;
  let agreedSubsteps = null;

  const allPlannedOrderIds = new Set();
  for (const peerActs of cfg.actions || []) {
    for (const a of peerActs) {
      if (Array.isArray(a.order) && a.order.length >= 1) {
        allPlannedOrderIds.add(a.order[0]);
      }
    }
  }

  const perPeerSummaries = [];

  for (const { slot, rep, rawFrames } of peerReports) {
    const init = rep.initial || {};
    if (!rep.complete) {
      failures.push(`peer ${slot}: incomplete run (failure=${rep.failure ?? "unknown"})`);
    }
    if (rep.failure) {
      failures.push(`peer ${slot}: recorded failure '${rep.failure}'`);
    }
    if ((rep.records_dropped ?? 0) > 0) {
      failures.push(`peer ${slot}: dropped ${rep.records_dropped} diagnostic/tick records`);
    }
    if (seenPids.has(init.pid)) {
      failures.push(`peer ${slot}: duplicate OS PID ${init.pid}`);
    }
    seenPids.add(init.pid);
    if (seenIds.has(init.id)) {
      failures.push(`peer ${slot}: duplicate player ID ${init.id}`);
    }
    seenIds.add(init.id);

    // Confirm actual configuration matches requested config (no silent overrides!).
    if (init.hz !== cfg.hz) failures.push(`peer ${slot}: actual hz=${init.hz} != requested ${cfg.hz}`);
    if (init.fps !== cfg.fps) failures.push(`peer ${slot}: actual fps=${init.fps} != requested ${cfg.fps}`);
    if (init.peers !== cfg.peers) failures.push(`peer ${slot}: actual peers=${init.peers} != requested ${cfg.peers}`);
    if (init.units !== cfg.units) failures.push(`peer ${slot}: actual units=${init.units} != requested ${cfg.units}`);
    if (init.sync !== cfg.sync) failures.push(`peer ${slot}: actual sync=${init.sync} != requested ${cfg.sync}`);
    if (!isReference) {
      if (init.delay !== cfg.delay) failures.push(`peer ${slot}: actual delay=${init.delay} != requested ${cfg.delay}`);
      if (init.window !== cfg.window) failures.push(`peer ${slot}: actual window=${init.window} != requested ${cfg.window}`);
      if (init.history !== cfg.history) failures.push(`peer ${slot}: actual history=${init.history} != requested ${cfg.history}`);
      if (init.seed !== cfg.seed) failures.push(`peer ${slot}: actual seed=${init.seed} != requested ${cfg.seed}`);
      if (!deepEqualJson(init.roster, expectedRoster)) {
        failures.push(`peer ${slot}: roster ${JSON.stringify(init.roster)} != expected ${JSON.stringify(expectedRoster)}`);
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
    }

    // Verify full mesh neighbor connectivity.
    const expectedNeighbors = expectedRoster.filter((id) => id !== init.id);
    const actualNeighbors = [...(init.neighbors || [])].sort((a, b) => a - b);
    if (!isReference && !deepEqualJson(actualNeighbors, expectedNeighbors)) {
      failures.push(`peer ${slot}: neighbors ${JSON.stringify(actualNeighbors)} != ${JSON.stringify(expectedNeighbors)}`);
    }

    // Verify all planned actions were submitted.
    const plannedCount = (cfg.actions?.[slot] || []).length;
    if (rep.submitted !== plannedCount) {
      failures.push(`peer ${slot}: submitted ${rep.submitted} actions != planned ${plannedCount}`);
    }

    // Verify exact-once OrderApplied for every planned RTS order across all peers (Lightyear).
    if (!isReference) {
      const cmdEvents = rep.commands || [];
      for (const oid of allPlannedOrderIds) {
        const count = cmdEvents.filter((ev) => ev.id === oid).length;
        if (count !== 1) {
          failures.push(`peer ${slot}: OrderApplied id=${oid} count=${count} (expected exact-once == 1)`);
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

    // Compute per-peer distributions (strictly no hiding slow peers behind averages!).
    const perf = rep.perf || {};
    const cmdLats = perf.command_latencies || [];
    const directLocalMs = [];
    const directConfMs = [];
    const rtsLocalMs = [];
    const rtsConfMs = [];
    const allConfMs = [];
    for (const c of cmdLats) {
      if (c.kind === "direct_control") {
        if (typeof c.local_effect_us === "number") directLocalMs.push(c.local_effect_us / 1000.0);
        if (typeof c.confirmed_us === "number") {
          directConfMs.push(c.confirmed_us / 1000.0);
          allConfMs.push(c.confirmed_us / 1000.0);
        }
      } else if (c.kind === "rts_order") {
        if (typeof c.local_effect_us === "number") rtsLocalMs.push(c.local_effect_us / 1000.0);
        if (typeof c.confirmed_us === "number") {
          rtsConfMs.push(c.confirmed_us / 1000.0);
          allConfMs.push(c.confirmed_us / 1000.0);
        }
      }
    }

    const stepSamples = perf.step_samples || [];
    const stepCpuUs = stepSamples.map((s) => s.step_us);
    const saveCpuUs = stepSamples.map((s) => s.snapshot_save_us);
    const stepSaveUs = stepSamples.map((s) => s.total_us);

    const rbSamples = perf.rollback_samples || [];
    const rbRestoreUs = rbSamples.map((r) => r.restore_us);
    const rbDepth = rbSamples.map((r) => r.depth);
    const provPosErrM = rbSamples.map((r) => r.max_provisional_pos_err_m);

    // Total rollback replay per frame (all frames where replay happened, plus across all frames).
    const frameReplayUsAll = rawFrames.map((f) => f.replay_us ?? 0);
    const frameReplayUsNonZero = frameReplayUsAll.filter((v) => v > 0);
    const frameWorkUs = rawFrames.map((f) => f.work_us ?? 0);
    const pauseDurMs = (rep.pauses || []).map((p) => p.duration_ms ?? 0);
    const confirmLagTicks = perf.confirm_lag_ticks_samples || [];

    const elapsedSecs = Math.max(0.001, (rep.elapsed_us || 1000) / 1_000_000.0);
    const calcElapsedSecs = Math.max(0.001, ((rep.calculated_end_us ?? rep.elapsed_us) || 1000) / 1_000_000.0);
    const outboundKibS = (rep.tx_bytes || 0) / 1024.0 / elapsedSecs;
    const inboundKibS = (rep.rx_bytes || 0) / 1024.0 / elapsedSecs;
    const peakHistory = rep.peak_history || perf.memory_footprint || {};

    const peerSummary = {
      slot,
      player_id: init.id,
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
      peak_state_history_exact_bytes: peakHistory.state_history_exact_bytes ?? 0,
      peak_lightyear_history_est_bytes: peakHistory.lightyear_component_history_est_bytes ?? 0,
      peak_input_ledger_bytes: peakHistory.input_ledger_bytes ?? 0,
      peak_hash_record_bytes: peakHistory.hash_record_history_bytes ?? 0,
      snapshot_serialized_bytes: peakHistory.snapshot_serialized_bytes ?? 0,
      checkpoint_serialized_bytes: peakHistory.checkpoint_serialized_bytes ?? 0,
      impairment_stats: rep.impairment ?? null,
      ledger_stats: rep.ledger ?? null,
      reference_metrics: rep.reference_metrics ?? null,
    };

    // Per-peer budget checks (NEVER hidden behind mean!).
    const checkBudget = (metricName, observed, limit, unit) => {
      if (observed === null || observed === undefined) return;
      if (observed > limit) {
        budgetViolations.push({
          slot,
          player_id: init.id,
          metric: metricName,
          observed,
          limit,
          unit,
        });
      }
    };
    checkBudget(
      "direct_control_local_p95_ms",
      peerSummary.direct_control_local_ms.p95,
      WORKING_BUDGETS.direct_control_local_p95_ms,
      "ms"
    );
    checkBudget(
      "rts_order_local_p95_ms",
      peerSummary.rts_order_local_ms.p95,
      WORKING_BUDGETS.rts_order_local_p95_ms,
      "ms"
    );
    if (!isReference) {
      checkBudget(
        "confirmation_p95_ms",
        peerSummary.all_confirmed_ms.p95,
        WORKING_BUDGETS.confirmation_p95_ms,
        "ms"
      );
    }
    if (peerSummary.step_plus_save_cpu_us.p95 !== null) {
      checkBudget(
        "step_plus_save_p95_ms",
        peerSummary.step_plus_save_cpu_us.p95 / 1000.0,
        stepSaveBudgetMs,
        "ms"
      );
    }
    if (isRollback && peerSummary.rollback_replay_frame_us_when_replayed.p95 !== null) {
      checkBudget(
        "rollback_replay_frame_p95_ms",
        peerSummary.rollback_replay_frame_us_when_replayed.p95 / 1000.0,
        WORKING_BUDGETS.rollback_replay_frame_p95_ms,
        "ms"
      );
    }
    checkBudget(
      "peak_history_bytes",
      peerSummary.peak_history_bytes,
      WORKING_BUDGETS.history_memory_max_bytes,
      "bytes"
    );
    checkBudget(
      "outbound_app_kib_s",
      peerSummary.outbound_app_kib_s,
      WORKING_BUDGETS.outbound_app_kib_s_max,
      "KiB/s"
    );

    perPeerSummaries.push(peerSummary);
  }

  // Independent tick-by-tick parity verification across ALL pairs of peers (Lightyear).
  let checkedConfirmedTicks = 0;
  let referencePosErrs = [];
  if (!isReference && peerFinalTicks.length === cfg.peers && cfg.peers >= 2) {
    // Verify planned actions actually landed in the recorded inputs_by_player on each action's target tick!
    for (let slot = 0; slot < cfg.peers; slot++) {
      const playerId = String(1001 + slot);
      const refMap = peerFinalTicks[0].map;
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
          const [oid] = act.order;
          const found = (recorded.orders || []).some((o) => o.id === oid);
          if (!found) {
            failures.push(`planned RTS order id=${oid} missing from inputs_by_player[${playerId}] at tick ${act.tick}`);
          }
        }
      }
    }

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
  } else if (isReference && peerFinalTicks.length >= 2) {
    // Reference state-sync: measure own pairwise XZ position error across common ticks (no Avian hash comparison!).
    const commonTicks = [...peerFinalTicks[0].map.keys()].filter((t) =>
      peerFinalTicks.slice(1).every((pt) => pt.map.has(t))
    );
    for (const t of commonTicks) {
      const refPlayers = peerFinalTicks[0].map.get(t)?.snapshot?.players || [];
      for (let p = 1; p < peerFinalTicks.length; p++) {
        const otherPlayers = peerFinalTicks[p].map.get(t)?.snapshot?.players || [];
        for (const rp of refPlayers) {
          const op = otherPlayers.find((x) => x.id === rp.id);
          if (!op) continue;
          const dx = rp.position[0] - op.position[0];
          const dz = rp.position[2] - op.position[2];
          referencePosErrs.push(Math.hypot(dx, dz));
        }
      }
    }
  }

  // Also verify extra units actually moved when cfg.units > cfg.peers!
  let extraUnitsMovedCount = 0;
  if (!isReference && cfg.units > cfg.peers && peerFinalTicks.length > 0) {
    const firstRec = peerFinalTicks[0].map.get(1);
    const lastRec = peerFinalTicks[0].map.get(cfg.end_tick);
    if (firstRec?.snapshot?.players && lastRec?.snapshot?.players) {
      for (const lp of lastRec.snapshot.players) {
        if (lp.id < 10_000_000) continue;
        const fp = firstRec.snapshot.players.find((x) => x.id === lp.id);
        if (fp) {
          const dist = Math.hypot(lp.position[0] - fp.position[0], lp.position[2] - fp.position[2]);
          if (dist > 0.25) extraUnitsMovedCount++;
        }
      }
      if (extraUnitsMovedCount === 0) {
        failures.push(`extra_units=${cfg.units - cfg.peers} configured, but 0 extra units moved > 0.25m`);
      }
    }
  }

  const correctnessPassed = failures.length === 0;
  const budgetPassed = correctnessPassed && budgetViolations.length === 0;

  // Worst-peer rollups (never average away a slow peer!).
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
    budget_passed: budgetApplicable ? budgetPassed : null,
    checked_confirmed_ticks: isReference ? null : checkedConfirmedTicks,
    expected_confirmed_ticks: isReference ? null : cfg.end_tick,
    extra_units_moved: extraUnitsMovedCount,
    reference_pairwise_pos_err_m: isReference ? computeDistribution(referencePosErrs, "m") : null,
    netem_proof: netemProof,
    worst_peer: {
      direct_control_local_p95_ms: worstOf((p) => p.direct_control_local_ms.p95),
      rts_order_local_p95_ms: worstOf((p) => p.rts_order_local_ms.p95),
      confirmation_p95_ms: isReference ? null : worstOf((p) => p.all_confirmed_ms?.p95),
      step_plus_save_p95_ms: worstOf((p) => (p.step_plus_save_cpu_us.p95 != null ? p.step_plus_save_cpu_us.p95 / 1000.0 : null)),
      rollback_replay_frame_p95_ms: isReference
        ? null
        : worstOf((p) => (p.rollback_replay_frame_us_when_replayed?.p95 != null ? p.rollback_replay_frame_us_when_replayed.p95 / 1000.0 : null)),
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
    first_diff: firstDiff,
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
  const cfgL = readJson(path.join(lockstepDir, "config.json"));
  const cfgR = readJson(path.join(rollbackDir, "config.json"));
  const failures = [];
  let firstDiff = null;

  for (const key of ["hz", "delay", "seed", "peers", "units", "end_tick"]) {
    if (cfgL[key] !== cfgR[key]) {
      failures.push(`cross-mode config mismatch on '${key}': lockstep=${cfgL[key]} rollback=${cfgR[key]}`);
    }
  }
  const ticksL = new Map();
  const parsedL = readJsonlChecked(path.join(lockstepDir, "peer-0-ticks.jsonl"));
  if (parsedL.parseError) failures.push(`lockstep ticks JSONL error: ${parsedL.parseError}`);
  for (const rec of parsedL.records) {
    ticksL.set(rec.gameplay_tick, rec);
  }
  const ticksR = new Map();
  const parsedR = readJsonlChecked(path.join(rollbackDir, "peer-0-ticks.jsonl"));
  if (parsedR.parseError) failures.push(`rollback ticks JSONL error: ${parsedR.parseError}`);
  for (const rec of parsedR.records) {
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
    passed: failures.length === 0 && matched === cfgL.end_tick,
    matched_ticks: matched,
    expected_ticks: cfgL.end_tick,
    failures,
    first_diff: firstDiff,
  };
}

function resolveBinaries() {
  const harness =
    process.env.SR2_MEASURE_HARNESS || path.join(ROOT, "target/debug/sr2-p2p-harness");
  const signaling = path.join(path.dirname(harness), "sr2-signaling");
  if (!fs.existsSync(harness)) {
    throw new Error(`missing harness binary: ${harness}`);
  }
  if (!fs.existsSync(signaling)) {
    throw new Error(`missing signaling binary: ${signaling}`);
  }
  return { harness, signaling };
}

async function spawnSignaling(signalingBin, logFile) {
  const logStream = fs.createWriteStream(logFile);
  const child = spawn(signalingBin, ["127.0.0.1:0"], {
    stdio: ["ignore", "pipe", "pipe"],
  });
  let url = null;
  let buffer = "";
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
    child.once("exit", (code) => {
      if (!url) {
        clearTimeout(timer);
        reject(new Error(`sr2-signaling exited early with code ${code}`));
      }
    });
  });
  await ready;
  return {
    url,
    child,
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

  // If netem is requested and we are NOT yet inside the isolated unshare namespace,
  // wrap this single iteration inside scripts/netem-p2p.sh (zero host network changes!).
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
    const child = spawn(
      netemScript,
      [opts.profile, String(seedInt), netemDir, "--", ...innerArgs],
      {
        cwd: ROOT,
        env: { ...process.env, SR2_NETEM_ACTIVE: "1" },
        stdio: "inherit",
      }
    );
    await new Promise((resolve) => child.once("exit", resolve));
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
      opts.profile === "extreme"
        ? 45_000
        : opts.profile === "poor"
          ? 32_000
          : 22_000;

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

    // Spawn N independent OS peer processes.
    for (let slot = 0; slot < opts.peers; slot++) {
      const stdoutStream = fs.createWriteStream(path.join(iterDir, `peer-${slot}.stdout.log`));
      const stderrStream = fs.createWriteStream(path.join(iterDir, `peer-${slot}.stderr.log`));
      const child = spawn(harness, ["measure-peer", iterDir, String(slot)], {
        cwd: ROOT,
        stdio: ["ignore", "pipe", "pipe"],
      });
      child.stdout.pipe(stdoutStream);
      child.stderr.pipe(stderrStream);
      const entry = { slot, child, exited: false, exitCode: null, stdoutStream, stderrStream };
      child.once("exit", (code) => {
        entry.exited = true;
        entry.exitCode = code;
      });
      children.push(entry);
    }

    // 1. Handshake ready barrier: wait for all N peer-{i}-ready.json files.
    const readyDeadline = Date.now() + 28_000;
    while (Date.now() < readyDeadline) {
      const allReady = children.every((c) => fs.existsSync(path.join(iterDir, `peer-${c.slot}-ready.json`)));
      if (allReady) break;
      const dead = children.find((c) => c.exited && !fs.existsSync(path.join(iterDir, `peer-${c.slot}-ready.json`)));
      if (dead) break;
      await sleep(15);
    }

    // 2. Release start barrier simultaneously for all peers.
    fs.writeFileSync(path.join(iterDir, "start"), String(Date.now()));

    // 3. Wait for all N peer-{i}-report.json files (or timeout / fatal early crash).
    const reportDeadline = Date.now() + timeoutMs + 15_000;
    while (Date.now() < reportDeadline) {
      const allReported = children.every((c) => fs.existsSync(path.join(iterDir, `peer-${c.slot}-report.json`)));
      if (allReported) break;
      const deadWithoutReport = children.find(
        (c) => c.exited && !fs.existsSync(path.join(iterDir, `peer-${c.slot}-report.json`))
      );
      if (deadWithoutReport) {
        // Give remaining peers 1.5s to flush diagnostics before stopping.
        await sleep(1500);
        break;
      }
      await sleep(25);
    }

    // 4. Release finish barrier so completed peers exit cleanly after serving tail repairs.
    fs.writeFileSync(path.join(iterDir, "finish"), String(Date.now()));
    const exitDeadline = Date.now() + 5000;
    while (Date.now() < exitDeadline && children.some((c) => !c.exited)) {
      await sleep(20);
    }
  } finally {
    for (const c of children) {
      try {
        if (!c.exited) c.child.kill("SIGKILL");
      } catch {}
      c.stdoutStream.end();
      c.stderrStream.end();
    }
    sig.cleanup();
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
      next();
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

  // Strict parameter validation (never silently substitute!).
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
  if (!Number.isInteger(opts.history) || opts.history < 16 || opts.history < opts.window) {
    throw new Error(`invalid --history ${opts.history} (must be >= 16 and >= window=${opts.window})`);
  }
  if (!(opts.profile in NETWORK_PROFILES)) {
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
  if (!Number.isInteger(opts.repeat) || opts.repeat < 1) {
    throw new Error(`invalid --repeat ${opts.repeat}`);
  }
  return opts;
}

function runSelfTests() {
  const tmpBase = fs.mkdtempSync(path.join("/tmp", "sr2-bench-selftest-"));
  try {
    // 1. Distribution stats exactness.
    const dist = computeDistribution([10, 20, 30, 40, 50, 60, 70, 80, 90, 100], "ms");
    assert.equal(dist.n, 10);
    assert.equal(dist.mean, 55);
    assert.equal(dist.p50, 50);
    assert.equal(dist.p95, 100);
    assert.equal(dist.max, 100);
    assert.equal(computeDistribution([], "ms").n, 0);

    // 2. Scenario script guarantees strictly increasing ticks > delay and valid formula.
    for (const hz of [15, 30, 60]) {
      for (const delay of [0, 1, 2]) {
        const sc = buildScenarioScript({ peers: 4, hz, delay, durationMs: 5000, seed: 12345 });
        assert.equal(sc.actions.length, 4);
        for (const pa of sc.actions) {
          let prev = delay;
          for (const a of pa) {
            assert.ok(a.tick > prev, `tick ${a.tick} must exceed prev ${prev} (hz=${hz} delay=${delay})`);
            assert.ok(a.tick < sc.end_tick);
            prev = a.tick;
          }
        }
      }
    }

    // Helper to synthesize a valid 2-peer rollback iteration directory.
    const writeFixture = (dir, mutateFn = () => {}) => {
      fs.mkdirSync(dir, { recursive: true });
      const sc = buildScenarioScript({ peers: 2, hz: 30, delay: 1, durationMs: 4000, seed: 12345 });
      const endTick = 20;
      sc.actions = [
        [
          { at_ms: 100, tick: 4, input: { forward: 1, strafe: 0, turn: 0, world_relative: true }, order: null },
          { at_ms: 300, tick: 10, input: null, order: [1001, [1.5, 1.5]] },
        ],
        [
          { at_ms: 100, tick: 4, input: { forward: -1, strafe: 0, turn: 0, world_relative: true }, order: null },
          { at_ms: 300, tick: 10, input: null, order: [2001, [-1.5, -1.5]] },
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
        actions: sc.actions,
      };
      const makePeer = (slot) => {
        const id = 1001 + slot;
        const other = slot === 0 ? 1002 : 1001;
        const ticks = [];
        for (let t = 1; t <= endTick; t++) {
          const inpA = t === 4 ? { held: sc.actions[0][0].input, orders: [] } : t === 10 ? { held: { forward: 1, strafe: 0, turn: 0, world_relative: true }, orders: [{ id: 1001, kind: { move: { target: [1.5, 1.5] } }, units: [1001] }] } : { held: { forward: 0, strafe: 0, turn: 0, world_relative: true }, orders: [] };
          const inpB = t === 4 ? { held: sc.actions[1][0].input, orders: [] } : t === 10 ? { held: { forward: -1, strafe: 0, turn: 0, world_relative: true }, orders: [{ id: 2001, kind: { move: { target: [-1.5, -1.5] } }, units: [1002] }] } : { held: { forward: 0, strafe: 0, turn: 0, world_relative: true }, orders: [] };
          ticks.push({
            epoch: 1,
            gameplay_tick: t,
            state_hash: `sh-${t}`,
            extended_state_hash: `eh-${t}`,
            inputs_by_player: { "1001": inpA, "1002": inpB },
            applied_orders: t === 10 ? [{ tick: 10, player: 1001, order_id: 1001 }, { tick: 10, player: 1002, order_id: 2001 }] : [],
            snapshot: { players: [{ id: 1001, position: [t * 0.1, 0.6, 0] }, { id: 1002, position: [-t * 0.1, 0.6, 0] }] },
          });
        }
        const report = {
          initial: {
            slot,
            pid: 5000 + slot,
            id,
            roster: [1001, 1002],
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
            hash: "init-hash",
            neighbors: [other],
          },
          elapsed_us: 1_000_000,
          calculated_end_us: 900_000,
          confirmed: endTick,
          complete: true,
          failure: null,
          submitted: 2,
          records_dropped: 0,
          tx_bytes: 20_000,
          rx_bytes: 20_000,
          commands: [
            { tick: 10, player: 1001, id: 1001, epoch: 1 },
            { tick: 10, player: 1002, id: 2001, epoch: 1 },
          ],
          pauses: [],
          impairment: { packets_seen: 40, packets_delayed: 40, packets_dropped: 1 },
          peak_history: { total_history_bytes: 128_000, snapshot_serialized_bytes: 512, checkpoint_serialized_bytes: 1024 },
          perf: {
            step_samples: Array.from({ length: endTick }, (_, idx) => ({ tick: idx + 1, step_us: 1000, snapshot_save_us: 200, total_us: 1200 })),
            rollback_samples: [{ restore_tick: 8, replay_from_tick: 9, replay_to_tick: 11, depth: 3, restore_us: 300, replay_frame_us: 2400, max_provisional_pos_err_m: 0.12 }],
            command_latencies: [
              { kind: "direct_control", apply_tick: 4, order_id: null, local_effect_us: 35_000, confirmed_us: 95_000 },
              { kind: "rts_order", apply_tick: 10, order_id: id, local_effect_us: 40_000, confirmed_us: 110_000 },
            ],
            confirm_lag_ticks_samples: [2, 2, 1],
          },
        };
        const frames = [{ frame: 1, wall_us: 16_000, replay_us: 2400, work_us: 3000 }];
        return { report, ticks, frames };
      };
      const peers = [makePeer(0), makePeer(1)];
      mutateFn(cfg, peers);
      fs.writeFileSync(path.join(dir, "config.json"), JSON.stringify(cfg));
      peers.forEach((p, idx) => {
        fs.writeFileSync(path.join(dir, `peer-${idx}-report.json`), JSON.stringify(p.report));
        fs.writeFileSync(path.join(dir, `peer-${idx}-ticks.jsonl`), p.ticks.map((x) => JSON.stringify(x)).join("\n") + "\n");
        fs.writeFileSync(path.join(dir, `peer-${idx}-frames.jsonl`), p.frames.map((x) => JSON.stringify(x)).join("\n") + "\n");
      });
    };

    // 3. Valid fixture passes both correctness AND budgets.
    const dOk = path.join(tmpBase, "ok");
    writeFixture(dOk);
    const vOk = analyzeIterationDir(dOk);
    assert.equal(vOk.correctness_passed, true, `valid fixture failed: ${vOk.failures}`);
    assert.equal(vOk.budget_passed, true, `valid fixture violated budgets: ${JSON.stringify(vOk.budget_violations)}`);

    // 4. Slow single peer MUST fail budget even if peer 0 is super fast (never hide behind mean!).
    const dSlow = path.join(tmpBase, "slow-peer");
    writeFixture(dSlow, (_cfg, peers) => {
      peers[0].report.perf.command_latencies[0].local_effect_us = 10_000;
      peers[1].report.perf.command_latencies[0].local_effect_us = 120_000; // > 85 ms budget!
    });
    const vSlow = analyzeIterationDir(dSlow);
    assert.equal(vSlow.correctness_passed, true);
    assert.equal(vSlow.budget_passed, false);
    assert.ok(vSlow.budget_violations.some((b) => b.slot === 1 && b.metric === "direct_control_local_p95_ms"));

    // 5. Missing tick gap MUST fail correctness.
    const dGap = path.join(tmpBase, "gap");
    writeFixture(dGap, (_cfg, peers) => {
      peers[1].ticks = peers[1].ticks.filter((r) => r.gameplay_tick !== 12);
    });
    const vGap = analyzeIterationDir(dGap);
    assert.equal(vGap.correctness_passed, false);
    assert.ok(vGap.failures.some((f) => f.includes("gap on peer 1 at tick 12")));

    // 6. Extended hash divergence MUST produce exact first_diff at tick 14.
    const dDiff = path.join(tmpBase, "diff");
    writeFixture(dDiff, (_cfg, peers) => {
      peers[1].ticks[13].extended_state_hash = "corrupted-eh-14";
    });
    const vDiff = analyzeIterationDir(dDiff);
    assert.equal(vDiff.correctness_passed, false);
    assert.equal(vDiff.first_diff?.tick, 14);
    assert.equal(vDiff.first_diff?.field, "extended_state_hash");

    // 7. Duplicate OrderApplied MUST fail exact-once check.
    const dDup = path.join(tmpBase, "dup");
    writeFixture(dDup, (_cfg, peers) => {
      peers[0].report.commands.push({ tick: 11, player: 1001, id: 1001, epoch: 1 });
    });
    const vDup = analyzeIterationDir(dDup);
    assert.equal(vDup.correctness_passed, false);
    assert.ok(vDup.failures.some((f) => f.includes("exact-once")));

    // 8. Silent config override (actual window != requested) MUST fail correctness.
    const dCfg = path.join(tmpBase, "bad-cfg");
    writeFixture(dCfg, (_cfg, peers) => {
      peers[0].report.initial.window = 8;
    });
    const vCfg = analyzeIterationDir(dCfg);
    assert.equal(vCfg.correctness_passed, false);
    assert.ok(vCfg.failures.some((f) => f.includes("actual window=8 != requested 4")));

    // 9. Cross-mode Lockstep vs Rollback diff detection.
    const dL = path.join(tmpBase, "pair-lockstep");
    const dR = path.join(tmpBase, "pair-rollback");
    writeFixture(dL, (cfg) => { cfg.sync = "lockstep"; cfg.window = 0; });
    writeFixture(dR, (_cfg, peers) => { peers[0].ticks[7].state_hash = "diverged-8"; });
    const cmp = compareLockstepVsRollbackDirs(dL, dR);
    assert.equal(cmp.passed, false);
    assert.equal(cmp.first_diff?.tick, 8);

    console.log("  [PASS] bench-network.mjs analytics & verifier self-tests (9/9)");
  } finally {
    fs.rmSync(tmpBase, { recursive: true, force: true });
  }
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (opts.selfTest) {
    runSelfTests();
    return;
  }

  if (opts.analyzeDir) {
    const dir = opts.analyzeDir;
    const isSingle = fs.existsSync(path.join(dir, "config.json"));
    if (isSingle) {
      const verdict = analyzeIterationDir(dir);
      console.log(JSON.stringify(verdict, null, 2));
      process.exitCode = verdict.correctness_passed ? 0 : 1;
    } else {
      const subdirs = fs
        .readdirSync(dir)
        .filter((name) => fs.existsSync(path.join(dir, name, "config.json")))
        .sort();
      if (subdirs.length === 0) {
        throw new Error(`no config.json found in ${dir} or immediate subdirectories`);
      }
      const verdicts = subdirs.map((s) => analyzeIterationDir(path.join(dir, s)));
      const allOk = verdicts.every((v) => v.correctness_passed);
      console.log(JSON.stringify({ dir, iterations: verdicts.length, all_correctness_passed: allOk, verdicts }, null, 2));
      process.exitCode = allOk ? 0 : 1;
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

  const verdicts = [];
  let pairCrossChecks = [];

  for (let i = 0; i < opts.repeat; i++) {
    const iterName = opts.repeat > 1 ? `iter-${String(i + 1).padStart(2, "0")}` : "iter-01";
    if (opts.comparePair && opts.provider === "lightyear") {
      const lDir = path.join(runRoot, `${iterName}-lockstep`);
      const rDir = path.join(runRoot, `${iterName}-rollback`);
      const vL = await runSingleIteration({ ...opts, sync: "lockstep", window: 0 }, i, lDir);
      const vR = await runSingleIteration({ ...opts, sync: "rollback", window: Math.max(1, opts.window) }, i, rDir);
      const cmp = compareLockstepVsRollbackDirs(lDir, rDir);
      verdicts.push(vL, vR);
      pairCrossChecks.push({ iter: i + 1, ...cmp });
      console.log(
        `  [${vL.correctness_passed && vR.correctness_passed && cmp.passed ? "PASS" : "FAIL"}] pair ${i + 1}/${opts.repeat} ` +
          `lockstep(ok=${vL.correctness_passed},conf_p95=${vL.worst_peer.confirmation_p95_ms?.toFixed(1)}ms) ` +
          `rollback(ok=${vR.correctness_passed},conf_p95=${vR.worst_peer.confirmation_p95_ms?.toFixed(1)}ms,rb=${vR.worst_peer.max_rollback_count}) ` +
          `cross=${cmp.matched_ticks}/${cmp.expected_ticks}`
      );
    } else {
      const iterDir = path.join(runRoot, iterName);
      const v = await runSingleIteration(opts, i, iterDir);
      verdicts.push(v);
      const wp = v.worst_peer;
      console.log(
        `  [${v.correctness_passed ? "PASS" : "FAIL"}] ${opts.provider}/${opts.sync} ${i + 1}/${opts.repeat} ` +
          `(${opts.peers}p/${opts.units}u ${opts.hz}Hz@${opts.fps}fps d=${opts.delay} W=${opts.window} H=${opts.history} ${opts.profile}/${opts.impairment}) ` +
          `dc_p95=${wp.direct_control_local_p95_ms?.toFixed(1) ?? "N/A"}ms ` +
          `rts_p95=${wp.rts_order_local_p95_ms?.toFixed(1) ?? "N/A"}ms ` +
          `conf_p95=${wp.confirmation_p95_ms?.toFixed(1) ?? "N/A"}ms ` +
          `step_p95=${wp.step_plus_save_p95_ms?.toFixed(2) ?? "N/A"}ms ` +
          `tx=${wp.outbound_app_kib_s?.toFixed(1) ?? "N/A"}KiB/s ` +
          `budget=${v.budget_applicable ? (v.budget_passed ? "OK" : "OVER") : "STRESS"}`
      );
      if (!v.correctness_passed) {
        console.log(`    Failures: ${v.failures.slice(0, 5).join("; ")}`);
      }
    }
  }

  const summary = {
    run_root: runRoot,
    git: gitMetadata(),
    options: opts,
    correctness_passed_count: verdicts.filter((v) => v.correctness_passed).length,
    total_runs: verdicts.length,
    all_correctness_passed:
      verdicts.every((v) => v.correctness_passed) && pairCrossChecks.every((c) => c.passed),
    all_budgets_passed: verdicts
      .filter((v) => v.budget_applicable)
      .every((v) => v.budget_passed),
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
