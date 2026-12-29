#!/usr/bin/env node
// Phase 1.6 Task 1.6.6 — Staged benchmark matrix runner, failure-preserving recorder,
// offline re-analyzer (`--reanalyze <matrix_dir>`), cross-mode Lockstep<->Rollback parity
// checker across ALL compatible matrix cells, and Markdown summary table builder.
//
// Modes:
//   node scripts/run-kp5-matrix.mjs --pilot [--artifacts-dir DIR]
//   node scripts/run-kp5-matrix.mjs --stage all|A|B|C|D|E|F [--artifacts-dir DIR]
//   node scripts/run-kp5-matrix.mjs --reanalyze <matrix_dir>

import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { analyzeRunDir, compareLockstepVsRollbackDirs, WORKING_BUDGETS } from "./bench-network.mjs";

const ROOT = path.resolve(import.meta.dirname, "..");

export function buildStageCells(stage) {
  const cells = [];
  const add = (id, stageName, opts) => cells.push({ id, stage: stageName, ...opts });

  if (stage === "pilot") {
    // Fast end-to-end pilot verifying Lockstep<->Rollback parity, reference, app impairment,
    // extra units, and isolated UDP netem!
    add("PILOT-PAIR-LOCAL", "pilot", {
      provider: "lightyear", sync: "rollback", comparePair: true,
      peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 4, history: 32,
      profile: "local", impairment: "none", seed: 12345, repeat: 1,
    });
    add("PILOT-RB-NORMAL-APP", "pilot", {
      provider: "lightyear", sync: "rollback", comparePair: false,
      peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 4, history: 32,
      profile: "normal", impairment: "app", seed: 12345, repeat: 1,
    });
    add("PILOT-REF-LOCAL", "pilot", {
      provider: "reference", sync: "state-sync", comparePair: false,
      peers: 2, units: 2, hz: 30, fps: 60, delay: 0, window: 0, history: 32,
      profile: "local", impairment: "none", seed: 12345, repeat: 1,
    });
    add("PILOT-UNITS-16", "pilot", {
      provider: "lightyear", sync: "rollback", comparePair: false,
      peers: 2, units: 16, hz: 30, fps: 60, delay: 1, window: 4, history: 32,
      profile: "local", impairment: "none", seed: 12345, repeat: 1,
    });
    add("PILOT-NETEM-NORMAL", "pilot", {
      provider: "lightyear", sync: "rollback", comparePair: false,
      peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 4, history: 32,
      profile: "normal", impairment: "netem", seed: 12345, repeat: 1,
    });
    return cells;
  }

  // Stage A: Control 2x30Hz x 5 repeats per provider (+ Lockstep<->Rollback parity)
  if (stage === "all" || stage === "A") {
    add("A-REF-2p-30hz", "A", {
      provider: "reference", sync: "state-sync", comparePair: false,
      peers: 2, units: 2, hz: 30, fps: 60, delay: 0, window: 0, history: 32,
      profile: "local", impairment: "none", seed: 12345, repeat: 5,
    });
    add("A-PAIR-2p-30hz-d1-w4", "A", {
      provider: "lightyear", sync: "rollback", comparePair: true,
      peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 4, history: 32,
      profile: "local", impairment: "none", seed: 12345, repeat: 5,
    });
  }

  // Stage B: Screening (15/30/60 Hz, delay 0/1/2, W=0 vs 4/8, history 16 vs 32 under normal app profile)
  if (stage === "all" || stage === "B") {
    for (const hz of [15, 30, 60]) {
      add(`B-RB-${hz}hz-d1-w4-h32`, "B", {
        provider: "lightyear", sync: "rollback", comparePair: false,
        peers: 2, units: 2, hz, fps: 60, delay: 1, window: 4, history: 32,
        profile: "normal", impairment: "app", seed: 12345, repeat: 1,
      });
      add(`B-LS-${hz}hz-d1-w0-h32`, "B", {
        provider: "lightyear", sync: "lockstep", comparePair: false,
        peers: 2, units: 2, hz, fps: 60, delay: 1, window: 0, history: 32,
        profile: "normal", impairment: "app", seed: 12345, repeat: 1,
      });
    }
    for (const delay of [0, 2]) {
      add(`B-RB-30hz-d${delay}-w4-h32`, "B", {
        provider: "lightyear", sync: "rollback", comparePair: false,
        peers: 2, units: 2, hz: 30, fps: 60, delay, window: 4, history: 32,
        profile: "normal", impairment: "app", seed: 12345, repeat: 1,
      });
      add(`B-LS-30hz-d${delay}-w0-h32`, "B", {
        provider: "lightyear", sync: "lockstep", comparePair: false,
        peers: 2, units: 2, hz: 30, fps: 60, delay, window: 0, history: 32,
        profile: "normal", impairment: "app", seed: 12345, repeat: 1,
      });
    }
    add("B-RB-30hz-d1-w8-h32", "B", {
      provider: "lightyear", sync: "rollback", comparePair: false,
      peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 8, history: 32,
      profile: "normal", impairment: "app", seed: 12345, repeat: 1,
    });
    add("B-RB-30hz-d1-w4-h16", "B", {
      provider: "lightyear", sync: "rollback", comparePair: false,
      peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 4, history: 16,
      profile: "normal", impairment: "app", seed: 12345, repeat: 1,
    });
  }

  // Stage C: All 5 network profiles (local/good/normal/poor/extreme) across Rollback, Lockstep, Reference
  if (stage === "all" || stage === "C") {
    for (const profile of ["local", "good", "normal", "poor", "extreme"]) {
      const imp = profile === "local" ? "none" : "app";
      add(`C-RB-30hz-${profile}`, "C", {
        provider: "lightyear", sync: "rollback", comparePair: false,
        peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 8, history: 32,
        profile, impairment: imp, seed: 12345, repeat: 1,
      });
      add(`C-LS-30hz-${profile}`, "C", {
        provider: "lightyear", sync: "lockstep", comparePair: false,
        peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 0, history: 32,
        profile, impairment: imp, seed: 12345, repeat: 1,
      });
      add(`C-REF-30hz-${profile}`, "C", {
        provider: "reference", sync: "state-sync", comparePair: false,
        peers: 2, units: 2, hz: 30, fps: 60, delay: 0, window: 0, history: 32,
        profile, impairment: imp, seed: 12345, repeat: 1,
      });
    }
  }

  // Stage D: Peer scaling (2/4/6 peers) for finalists under local, good, normal
  if (stage === "all" || stage === "D") {
    for (const peers of [2, 4, 6]) {
      for (const profile of ["local", "good", "normal"]) {
        const imp = profile === "local" ? "none" : "app";
        add(`D-RB-${peers}p-30hz-${profile}`, "D", {
          provider: "lightyear", sync: "rollback", comparePair: false,
          peers, units: peers, hz: 30, fps: 60, delay: 1, window: 8, history: 32,
          profile, impairment: imp, seed: 12345, repeat: peers === 6 && profile === "normal" ? 3 : 1,
        });
        add(`D-LS-${peers}p-30hz-${profile}`, "D", {
          provider: "lightyear", sync: "lockstep", comparePair: false,
          peers, units: peers, hz: 30, fps: 60, delay: 1, window: 0, history: 32,
          profile, impairment: imp, seed: 12345, repeat: 1,
        });
      }
    }
  }

  // Stage E: Real Linux kernel UDP packet loss/delay via isolated unshare tc netem
  if (stage === "all" || stage === "E") {
    for (const profile of ["good", "normal", "poor"]) {
      add(`E-NETEM-RB-2p-30hz-${profile}`, "E", {
        provider: "lightyear", sync: "rollback", comparePair: false,
        peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 8, history: 32,
        profile, impairment: "netem", seed: 12345, repeat: 1,
      });
      add(`E-NETEM-LS-2p-30hz-${profile}`, "E", {
        provider: "lightyear", sync: "lockstep", comparePair: false,
        peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 0, history: 32,
        profile, impairment: "netem", seed: 12345, repeat: 1,
      });
    }
  }

  // Stage F: Independent frame rate (30/60/120 FPS) and unit count scaling (2/16/64/128 at fixed 2 peers)
  if (stage === "all" || stage === "F") {
    for (const fps of [30, 60, 120]) {
      add(`F-FPS-${fps}-30hz`, "F", {
        provider: "lightyear", sync: "rollback", comparePair: false,
        peers: 2, units: 2, hz: 30, fps, delay: 1, window: 8, history: 32,
        profile: "normal", impairment: "app", seed: 12345, repeat: 1,
      });
    }
    for (const units of [2, 16, 64, 128]) {
      add(`F-UNITS-${units}-2p-30hz`, "F", {
        provider: "lightyear", sync: "rollback", comparePair: false,
        peers: 2, units, hz: 30, fps: 60, delay: 1, window: 8, history: 32,
        profile: "local", impairment: "none", seed: 12345, repeat: 1,
      });
    }
  }

  return cells;
}

function formatMs(v, digits = 1) {
  return typeof v === "number" && Number.isFinite(v) ? v.toFixed(digits) : "N/A";
}

function buildMarkdownSummary(matrixReport) {
  const lines = [
    `# KP-5 Benchmark Matrix Summary (${matrixReport.stage})`,
    "",
    `- Matrix dir: \`${matrixReport.matrix_dir}\``,
    `- Overall correctness: **${matrixReport.all_correctness_passed ? "PASS" : "FAIL"}**`,
    `- Cells: ${matrixReport.cells.length} (completed: ${matrixReport.cells.filter((c) => c.status === "completed").length}, correctness passed: ${matrixReport.cells.filter((c) => c.correctness_passed).length})`,
    `- Cross-mode Lockstep <-> Rollback pairs verified: ${matrixReport.cross_mode_pairs.filter((p) => p.passed).length}/${matrixReport.cross_mode_pairs.length}`,
    "",
    "| Cell | Status | Provider/Sync | Peers/Units | Hz/FPS | d/W/H | Profile/Imp | Corr | Budget | Ref P1.5 | DC p95 (ms) | RTS p95 (ms) | Conf p95 (ms) | Step+Save p95 (ms) | Replay p95 (ms) | Hist (KiB) | TX (KiB/s) |",
    "|---|---|---|---:|---:|---:|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|",
  ];
  for (const c of matrixReport.cells) {
    const wp = c.worst_peer || {};
    const histKib = typeof wp.peak_history_bytes === "number" ? (wp.peak_history_bytes / 1024).toFixed(1) : "N/A";
    const budgetLabel = c.budget_applicable ? (c.budget_passed ? "PASS" : "OVER") : "STRESS";
    const p15Label =
      c.reference_p15_passed === true ? "PASS" : c.reference_p15_passed === false ? "FAIL" : "N/A";
    lines.push(
      `| ${c.id} | ${c.status} | ${c.provider}/${c.sync} | ${c.peers}/${c.units} | ${c.hz}/${c.fps} | ${c.delay}/${c.window}/${c.history} | ${c.profile}/${c.impairment} | ${c.correctness_passed ? "PASS" : "FAIL"} | ${budgetLabel} | ${p15Label} | ${formatMs(wp.direct_control_local_p95_ms)} | ${formatMs(wp.rts_order_local_p95_ms)} | ${formatMs(wp.confirmation_p95_ms)} | ${formatMs(wp.step_plus_save_p95_ms, 2)} | ${formatMs(wp.rollback_replay_frame_p95_ms, 2)} | ${histKib} | ${formatMs(wp.outbound_app_kib_s)} |`
    );
  }
  if (matrixReport.cross_mode_pairs.length > 0) {
    lines.push("", "## Cross-Mode Lockstep <-> Rollback Parity", "");
    lines.push("| Lockstep Cell | Rollback Cell | Iter | Matched/Expected | Verdict |");
    lines.push("|---|---|---:|---:|---|");
    for (const p of matrixReport.cross_mode_pairs) {
      lines.push(
        `| ${p.lockstep_cell} | ${p.rollback_cell} | ${p.iter} | ${p.matched_ticks}/${p.expected_ticks} | ${p.passed ? "PASS" : "FAIL"} |`
      );
    }
  }
  return lines.join("\n") + "\n";
}

function scenarioKey(cell) {
  return [cell.peers, cell.units, cell.hz, cell.delay, cell.seed].join("|");
}

function exactProfileKey(cell) {
  return [cell.stage, cell.peers, cell.units, cell.hz, cell.delay, cell.seed, cell.profile, cell.impairment].join("|");
}

// Check the fixture across providers using the requested slot, never the random
// transport id or array order. All peers must see the same initial transforms.
function checkLayouts(cells) {
  const layouts = new Map(), errors = [];
  let checked = 0;
  for (const cell of cells) {
    if (!cell.run_root || !fs.existsSync(cell.run_root)) continue;
    for (const name of fs.readdirSync(cell.run_root).filter(n => n.startsWith("iter-"))) {
      const dir = path.join(cell.run_root, name);
      try {
        const read = file => JSON.parse(fs.readFileSync(path.join(dir, file), "utf8"));
        const cfg = read("config.json");
        const peers = Array.from({length: cfg.peers}, (_, i) => read(`peer-${i}-ready.json`));
        for (const peer of peers) {
          const pose = peers.map(owner => {
            const p = peer.poses.players.find(p => (p.id_str ?? String(p.id)) === owner.id_str);
            if (!p || !p.position.every(Number.isFinite) || !Number.isFinite(p.yaw)) throw Error("missing spawn");
            return [p.color_index, ...p.position, p.yaw];
          });
          const key = [cfg.seed, cfg.peers].join("/");
          const first = layouts.get(key);
          if (first && first.some((p,i) => p.some((x,j) => Math.abs(x-pose[i][j]) > 1e-5))) {
            throw Error("spawn differs for seed/peers " + key);
          }
          layouts.set(key, pose);
          checked++;
        }
      } catch (e) {
        errors.push([cell.id, name, String(e)]);
      }
    }
  }
  return { checked, errors };
}

export function reanalyzeMatrixDir(matrixDir, { quiet = false } = {}) {
  const manifestPath = path.join(matrixDir, "matrix-manifest.json");
  if (!fs.existsSync(manifestPath)) {
    throw new Error(`missing ${manifestPath}`);
  }
  const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
  if (!Array.isArray(manifest.cells) || manifest.cells.length === 0) {
    throw new Error(`matrix-manifest.json has no planned cells`);
  }

  const results = [];
  const crossModePairs = [];

  for (const entry of manifest.cells) {
    const cellFailures = [];
    const status = entry.status || "unknown";
    if (status !== "completed") {
      cellFailures.push(`cell not completed (status='${status}')`);
    }
    if (entry.exit_code !== 0) {
      cellFailures.push(`bench-network exited with code=${entry.exit_code}`);
    }
    if (!entry.run_root || !fs.existsSync(entry.run_root)) {
      cellFailures.push(`missing run_root directory '${entry.run_root}'`);
    }

    const runAnalysis =
      entry.run_root && fs.existsSync(entry.run_root)
        ? analyzeRunDir(entry.run_root, entry)
        : {
            correctness_passed: false,
            budget_applicable: WORKING_BUDGETS.budget_profiles.includes(entry.profile),
            budget_passed: false,
            expected_iterations: entry.comparePair ? entry.repeat * 2 : entry.repeat,
            iterations_found: 0,
            pair_cross_checks: [],
            verdicts: [],
            failures: ["run_root unavailable"],
          };

    const verdicts = runAnalysis.verdicts || [];
    for (const pc of runAnalysis.pair_cross_checks || []) {
      crossModePairs.push({
        kind: "compare_pair",
        lockstep_cell: `${entry.id}[lockstep]`,
        rollback_cell: `${entry.id}[rollback]`,
        iter: pc.iter,
        matched_ticks: pc.matched_ticks,
        expected_ticks: pc.expected_ticks,
        passed: pc.passed,
        first_diff: pc.first_diff ?? null,
        failures: pc.failures || [],
      });
    }

    const worstPeer = {};
    for (const k of [
      "direct_control_local_p95_ms", "rts_order_local_p95_ms", "confirmation_p95_ms",
      "step_plus_save_p95_ms", "rollback_replay_frame_p95_ms", "peak_history_bytes", "outbound_app_kib_s",
    ]) {
      const vals = verdicts.map((v) => v.worst_peer?.[k]).filter((x) => typeof x === "number" && Number.isFinite(x));
      worstPeer[k] = vals.length > 0 ? Math.max(...vals) : null;
    }

    const refP15Vals = verdicts
      .map((v) => v.reference_deviation?.phase15_tolerance?.passed)
      .filter((x) => typeof x === "boolean");
    const refP15Passed =
      entry.provider === "reference"
        ? refP15Vals.length === runAnalysis.expected_iterations && refP15Vals.length > 0 && refP15Vals.every(Boolean)
        : null;

    // Never overwrite a non-zero exit code or incomplete cell with an offline PASS!
    const allCellFailures = [...cellFailures, ...(runAnalysis.failures || [])];
    const correctnessPassed = cellFailures.length === 0 && runAnalysis.correctness_passed === true;

    results.push({
      ...entry,
      status,
      expected_iterations: runAnalysis.expected_iterations,
      iterations_found: runAnalysis.iterations_found,
      correctness_passed: correctnessPassed,
      budget_applicable: runAnalysis.budget_applicable,
      budget_passed: runAnalysis.budget_passed,
      reference_p15_passed: refP15Passed,
      worst_peer: worstPeer,
      pair_checks: runAnalysis.pair_cross_checks || [],
      failures: allCellFailures.slice(0, 15),
    });
  }

  // Automatically cross-compare ALL compatible Lockstep <-> Rollback cells across the entire matrix!
  // 1) Exact same (stage, peers, units, hz, delay, seed, profile, impairment) Lockstep <-> Rollback pairs.
  // 2) For any remaining Rollback cell (e.g., F-FPS-30/60/120 or PILOT-RB-NORMAL-APP / PILOT-NETEM-NORMAL)
  //    that shares the exact deterministic scenario (peers, units, hz, delay, seed) with a Lockstep cell
  //    (including comparePair's lockstep half), cross-compare against that canonical Lockstep baseline too!
  const lsSources = [];
  for (const c of results) {
    if (c.provider !== "lightyear") continue;
    if (c.comparePair) {
      lsSources.push({
        cell: c,
        label: `${c.id}[lockstep]`,
        iterDirFor: (i) => (c.run_root ? path.join(c.run_root, `iter-${String(i).padStart(2, "0")}-lockstep`) : ""),
      });
    } else if (c.sync === "lockstep") {
      lsSources.push({
        cell: c,
        label: c.id,
        iterDirFor: (i) => (c.run_root ? path.join(c.run_root, `iter-${String(i).padStart(2, "0")}`) : ""),
      });
    }
  }
  const rbCells = results.filter((c) => c.provider === "lightyear" && !c.comparePair && c.sync === "rollback");
  const seenCrossPairs = new Set();
  const addCrossCheck = (lsSrc, rb, kind) => {
    const sharedRepeats = Math.min(lsSrc.cell.repeat || 0, rb.repeat || 0);
    for (let i = 1; i <= sharedRepeats; i++) {
      const dedup = `${lsSrc.label}=>${rb.id}#${i}`;
      if (seenCrossPairs.has(dedup)) continue;
      seenCrossPairs.add(dedup);
      const iterName = `iter-${String(i).padStart(2, "0")}`;
      const lDir = lsSrc.iterDirFor(i);
      const rDir = rb.run_root ? path.join(rb.run_root, iterName) : "";
      const cmp =
        lDir && rDir && fs.existsSync(lDir) && fs.existsSync(rDir)
          ? compareLockstepVsRollbackDirs(lDir, rDir)
          : {
              passed: false,
              matched_ticks: 0,
              expected_ticks: 0,
              failures: [`missing cross-cell iter dir (${lsSrc.label} or ${rb.id} ${iterName})`],
              first_diff: null,
            };
      crossModePairs.push({
        kind,
        lockstep_cell: lsSrc.label,
        rollback_cell: rb.id,
        iter: i,
        matched_ticks: cmp.matched_ticks,
        expected_ticks: cmp.expected_ticks,
        passed: cmp.passed,
        first_diff: cmp.first_diff ?? null,
        failures: cmp.failures || [],
      });
    }
  };

  for (const rb of rbCells) {
    const exactMatches = lsSources.filter((ls) => exactProfileKey(ls.cell) === exactProfileKey(rb));
    for (const lsSrc of exactMatches) {
      addCrossCheck(lsSrc, rb, "cross_cell");
    }
    // Also check against canonical local/same-scenario Lockstep baseline when no exact-profile match existed.
    if (exactMatches.length === 0) {
      const sameScenario = lsSources.filter((ls) => scenarioKey(ls.cell) === scenarioKey(rb));
      const baseline = sameScenario.find((ls) => ls.cell.profile === "local") || sameScenario[0];
      if (baseline) {
        addCrossCheck(baseline, rb, "cross_scenario_baseline");
      }
    }
  }

  const layouts = checkLayouts(results);
  const allCorrect =
    layouts.errors.length === 0 &&
    results.length > 0 &&
    results.every((c) => c.correctness_passed) &&
    crossModePairs.every((p) => p.passed);
  const allBudgetsOk =
    results.length > 0 &&
    results.filter((c) => c.budget_applicable).every((c) => c.budget_passed === true);

  const report = {
    stage: manifest.stage,
    matrix_dir: matrixDir,
    reanalyzed_at: new Date().toISOString(),
    all_correctness_passed: allCorrect,
    all_budgets_passed: allBudgetsOk,
    cells: results,
    cross_mode_pairs: crossModePairs,
    layouts,
  };
  fs.writeFileSync(path.join(matrixDir, "matrix-report.json"), JSON.stringify(report, null, 2));
  const md = buildMarkdownSummary(report);
  fs.writeFileSync(path.join(matrixDir, "matrix-summary.md"), md);
  if (!quiet) console.log(md);
  return report;
}

async function runCell(cell, cellBaseDir) {
  const args = [
    path.join(ROOT, "scripts/bench-network.mjs"),
    "--provider", cell.provider,
    "--sync", cell.sync,
    "--peers", String(cell.peers),
    "--units", String(cell.units),
    "--hz", String(cell.hz),
    "--fps", String(cell.fps),
    "--delay", String(cell.delay),
    "--window", String(cell.window),
    "--history", String(cell.history),
    "--profile", cell.profile,
    "--impairment", cell.impairment,
    "--seed", String(cell.seed),
    "--repeat", String(cell.repeat),
    "--artifacts-dir", cellBaseDir,
  ];
  if (cell.comparePair) args.push("--compare-pair");

  const { exitCode, signal } = await new Promise((resolve) => {
    const child = spawn("node", args, { cwd: ROOT, stdio: "inherit" });
    child.once("exit", (code, sig) => resolve({ exitCode: code ?? 1, signal: sig }));
  });
  const created = fs.existsSync(cellBaseDir)
    ? fs
        .readdirSync(cellBaseDir)
        .filter((n) => fs.existsSync(path.join(cellBaseDir, n, "run-manifest.json")))
        .sort()
    : [];
  const runRoot = created.length > 0 ? path.join(cellBaseDir, created[created.length - 1]) : null;
  return { exitCode, signal, runRoot };
}

async function main() {
  const argv = process.argv.slice(2);
  let stage = "pilot";
  let artifactsDir = path.join(ROOT, "target/test-artifacts/p2p");
  let reanalyzeDir = null;

  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--pilot") stage = "pilot";
    else if (a === "--stage") stage = argv[++i];
    else if (a === "--artifacts-dir") artifactsDir = path.resolve(ROOT, argv[++i]);
    else if (a === "--reanalyze") reanalyzeDir = path.resolve(ROOT, argv[++i]);
    else throw new Error(`unknown option: ${a}`);
  }

  if (reanalyzeDir) {
    const rep = reanalyzeMatrixDir(reanalyzeDir);
    process.exitCode = rep.all_correctness_passed ? 0 : 1;
    return;
  }

  const cells = buildStageCells(stage);
  if (cells.length === 0) throw new Error(`no matrix cells for stage '${stage}'`);
  const matrixDir = path.join(artifactsDir, `kp5-matrix-${stage}-${Date.now()}-${process.pid}`);
  fs.mkdirSync(matrixDir, { recursive: true });
  console.log(`=== KP-5 Matrix [${stage}] (${cells.length} cells) -> ${matrixDir} ===`);

  // Write complete matrix manifest BEFORE starting cell 0 so aborted/incomplete runs are explicitly marked!
  const manifest = {
    stage,
    matrix_dir: matrixDir,
    started_at: new Date().toISOString(),
    completed_at: null,
    status: "running",
    cells: cells.map((cell) => ({
      ...cell,
      status: "pending",
      exit_code: null,
      signal: null,
      run_root: null,
    })),
  };
  const writeManifest = () =>
    fs.writeFileSync(path.join(matrixDir, "matrix-manifest.json"), JSON.stringify(manifest, null, 2));
  writeManifest();

  for (let idx = 0; idx < manifest.cells.length; idx++) {
    const entry = manifest.cells[idx];
    console.log(`\n--- Cell ${entry.id} (${idx + 1}/${manifest.cells.length}) ---`);
    entry.status = "running";
    writeManifest();

    const cellBase = path.join(matrixDir, entry.id);
    fs.mkdirSync(cellBase, { recursive: true });
    const { exitCode, signal, runRoot } = await runCell(entry, cellBase);
    entry.exit_code = exitCode;
    entry.signal = signal;
    entry.run_root = runRoot;
    entry.status = exitCode === 0 ? "completed" : "failed";
    writeManifest();
  }

  manifest.status = manifest.cells.every((c) => c.status === "completed") ? "completed" : "failed";
  manifest.completed_at = new Date().toISOString();
  writeManifest();

  const report = reanalyzeMatrixDir(matrixDir);
  console.log(`Matrix report saved to: ${path.join(matrixDir, "matrix-report.json")}`);
  process.exitCode = report.all_correctness_passed ? 0 : 1;
}

if (import.meta.url === `file://${process.argv[1]}`) {
  main().catch((err) => {
    console.error(err?.stack || err);
    process.exitCode = 1;
  });
}
