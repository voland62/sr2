#!/usr/bin/env node
// Phase 1.6 Task 1.6.6 — Staged benchmark matrix runner, failure-preserving recorder,
// offline re-analyzer (`--reanalyze <matrix_dir>`), and Markdown summary table builder.
//
// Modes:
//   node scripts/run-kp5-matrix.mjs --pilot [--artifacts-dir DIR]
//   node scripts/run-kp5-matrix.mjs --stage all|A|B|C|D|E|F [--artifacts-dir DIR]
//   node scripts/run-kp5-matrix.mjs --reanalyze <matrix_dir>

import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { analyzeIterationDir, compareLockstepVsRollbackDirs } from "./bench-network.mjs";

const ROOT = path.resolve(import.meta.dirname, "..");

function buildStageCells(stage) {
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
      provider: "lightyear", sync: "rollback",
      peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 4, history: 32,
      profile: "normal", impairment: "app", seed: 12345, repeat: 1,
    });
    add("PILOT-REF-LOCAL", "pilot", {
      provider: "reference", sync: "state-sync",
      peers: 2, units: 2, hz: 30, fps: 60, delay: 0, window: 0, history: 32,
      profile: "local", impairment: "none", seed: 12345, repeat: 1,
    });
    add("PILOT-UNITS-16", "pilot", {
      provider: "lightyear", sync: "rollback",
      peers: 2, units: 16, hz: 30, fps: 60, delay: 1, window: 4, history: 32,
      profile: "local", impairment: "none", seed: 12345, repeat: 1,
    });
    add("PILOT-NETEM-NORMAL", "pilot", {
      provider: "lightyear", sync: "rollback",
      peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 4, history: 32,
      profile: "normal", impairment: "netem", seed: 12345, repeat: 1,
    });
    return cells;
  }

  // Stage A: Control 2x30Hz x 5 repeats per provider (+ Lockstep<->Rollback parity)
  if (stage === "all" || stage === "A") {
    add("A-REF-2p-30hz", "A", {
      provider: "reference", sync: "state-sync",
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
        provider: "lightyear", sync: "rollback",
        peers: 2, units: 2, hz, fps: 60, delay: 1, window: 4, history: 32,
        profile: "normal", impairment: "app", seed: 12345, repeat: 1,
      });
      add(`B-LS-${hz}hz-d1-w0-h32`, "B", {
        provider: "lightyear", sync: "lockstep",
        peers: 2, units: 2, hz, fps: 60, delay: 1, window: 0, history: 32,
        profile: "normal", impairment: "app", seed: 12345, repeat: 1,
      });
    }
    for (const delay of [0, 2]) {
      add(`B-RB-30hz-d${delay}-w4-h32`, "B", {
        provider: "lightyear", sync: "rollback",
        peers: 2, units: 2, hz: 30, fps: 60, delay, window: 4, history: 32,
        profile: "normal", impairment: "app", seed: 12345, repeat: 1,
      });
      add(`B-LS-30hz-d${delay}-w0-h32`, "B", {
        provider: "lightyear", sync: "lockstep",
        peers: 2, units: 2, hz: 30, fps: 60, delay, window: 0, history: 32,
        profile: "normal", impairment: "app", seed: 12345, repeat: 1,
      });
    }
    add("B-RB-30hz-d1-w8-h32", "B", {
      provider: "lightyear", sync: "rollback",
      peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 8, history: 32,
      profile: "normal", impairment: "app", seed: 12345, repeat: 1,
    });
    add("B-RB-30hz-d1-w4-h16", "B", {
      provider: "lightyear", sync: "rollback",
      peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 4, history: 16,
      profile: "normal", impairment: "app", seed: 12345, repeat: 1,
    });
  }

  // Stage C: All 5 network profiles (local/good/normal/poor/extreme) across Rollback, Lockstep, Reference
  if (stage === "all" || stage === "C") {
    for (const profile of ["local", "good", "normal", "poor", "extreme"]) {
      const imp = profile === "local" ? "none" : "app";
      add(`C-RB-30hz-${profile}`, "C", {
        provider: "lightyear", sync: "rollback",
        peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 8, history: 32,
        profile, impairment: imp, seed: 12345, repeat: 1,
      });
      add(`C-LS-30hz-${profile}`, "C", {
        provider: "lightyear", sync: "lockstep",
        peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 0, history: 32,
        profile, impairment: imp, seed: 12345, repeat: 1,
      });
      add(`C-REF-30hz-${profile}`, "C", {
        provider: "reference", sync: "state-sync",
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
          provider: "lightyear", sync: "rollback",
          peers, units: peers, hz: 30, fps: 60, delay: 1, window: 8, history: 32,
          profile, impairment: imp, seed: 12345, repeat: peers === 6 && profile === "normal" ? 3 : 1,
        });
        if (profile !== "good") {
          add(`D-LS-${peers}p-30hz-${profile}`, "D", {
            provider: "lightyear", sync: "lockstep",
            peers, units: peers, hz: 30, fps: 60, delay: 1, window: 0, history: 32,
            profile, impairment: imp, seed: 12345, repeat: 1,
          });
        }
      }
    }
  }

  // Stage E: Real Linux kernel UDP packet loss/delay via isolated unshare tc netem
  if (stage === "all" || stage === "E") {
    for (const profile of ["good", "normal", "poor"]) {
      add(`E-NETEM-RB-2p-30hz-${profile}`, "E", {
        provider: "lightyear", sync: "rollback",
        peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 8, history: 32,
        profile, impairment: "netem", seed: 12345, repeat: 1,
      });
      add(`E-NETEM-LS-2p-30hz-${profile}`, "E", {
        provider: "lightyear", sync: "lockstep",
        peers: 2, units: 2, hz: 30, fps: 60, delay: 1, window: 0, history: 32,
        profile, impairment: "netem", seed: 12345, repeat: 1,
      });
    }
  }

  // Stage F: Independent frame rate (30/60/120 FPS) and unit count scaling (2/16/64/128 at fixed 2 peers)
  if (stage === "all" || stage === "F") {
    for (const fps of [30, 60, 120]) {
      add(`F-FPS-${fps}-30hz`, "F", {
        provider: "lightyear", sync: "rollback",
        peers: 2, units: 2, hz: 30, fps, delay: 1, window: 8, history: 32,
        profile: "normal", impairment: "app", seed: 12345, repeat: 1,
      });
    }
    for (const units of [2, 16, 64, 128]) {
      add(`F-UNITS-${units}-2p-30hz`, "F", {
        provider: "lightyear", sync: "rollback",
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
    `- Cells: ${matrixReport.cells.length} (correctness passed: ${matrixReport.cells.filter((c) => c.correctness_passed).length})`,
    "",
    "| Cell | Provider/Sync | Peers/Units | Hz/FPS | d/W/H | Profile/Imp | Corr | Budget | DC p95 (ms) | RTS p95 (ms) | Conf p95 (ms) | Step+Save p95 (ms) | Replay p95 (ms) | Hist (KiB) | TX (KiB/s) |",
    "|---|---|---:|---:|---:|---|---|---|---|---:|---:|---:|---:|---:|---:|---:|",
  ];
  for (const c of matrixReport.cells) {
    const wp = c.worst_peer || {};
    const histKib = typeof wp.peak_history_bytes === "number" ? (wp.peak_history_bytes / 1024).toFixed(1) : "N/A";
    const budgetLabel = c.budget_applicable ? (c.budget_passed ? "PASS" : "OVER") : "STRESS";
    lines.push(
      `| ${c.id} | ${c.provider}/${c.sync} | ${c.peers}/${c.units} | ${c.hz}/${c.fps} | ${c.delay}/${c.window}/${c.history} | ${c.profile}/${c.impairment} | ${c.correctness_passed ? "PASS" : "FAIL"} | ${budgetLabel} | ${formatMs(wp.direct_control_local_p95_ms)} | ${formatMs(wp.rts_order_local_p95_ms)} | ${formatMs(wp.confirmation_p95_ms)} | ${formatMs(wp.step_plus_save_p95_ms, 2)} | ${formatMs(wp.rollback_replay_frame_p95_ms, 2)} | ${histKib} | ${formatMs(wp.outbound_app_kib_s)} |`
    );
  }
  return lines.join("\n") + "\n";
}

function reanalyzeMatrixDir(matrixDir) {
  const manifestPath = path.join(matrixDir, "matrix-manifest.json");
  if (!fs.existsSync(manifestPath)) {
    throw new Error(`missing ${manifestPath}`);
  }
  const manifest = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
  const results = [];
  for (const entry of manifest.cells) {
    const cellRoot = entry.run_root;
    const subdirs = fs.existsSync(cellRoot)
      ? fs.readdirSync(cellRoot).filter((n) => fs.existsSync(path.join(cellRoot, n, "config.json"))).sort()
      : [];
    const verdicts = subdirs.map((s) => analyzeIterationDir(path.join(cellRoot, s)));
    const pairChecks = [];
    if (entry.comparePair) {
      for (const s of subdirs) {
        if (s.endsWith("-lockstep")) {
          const rb = s.replace(/-lockstep$/, "-rollback");
          if (subdirs.includes(rb)) {
            pairChecks.push(compareLockstepVsRollbackDirs(path.join(cellRoot, s), path.join(cellRoot, rb)));
          }
        }
      }
    }
    const worstPeer = {};
    for (const k of [
      "direct_control_local_p95_ms", "rts_order_local_p95_ms", "confirmation_p95_ms",
      "step_plus_save_p95_ms", "rollback_replay_frame_p95_ms", "peak_history_bytes", "outbound_app_kib_s",
    ]) {
      const vals = verdicts.map((v) => v.worst_peer?.[k]).filter((x) => typeof x === "number" && Number.isFinite(x));
      worstPeer[k] = vals.length > 0 ? Math.max(...vals) : null;
    }
    results.push({
      ...entry,
      iterations_found: verdicts.length,
      correctness_passed:
        verdicts.length > 0 && verdicts.every((v) => v.correctness_passed) && pairChecks.every((p) => p.passed),
      budget_applicable: verdicts.some((v) => v.budget_applicable),
      budget_passed: verdicts.length > 0 && verdicts.filter((v) => v.budget_applicable).every((v) => v.budget_passed),
      worst_peer: worstPeer,
      pair_checks: pairChecks,
      failures: verdicts.flatMap((v) => v.failures).slice(0, 10),
    });
  }
  const report = { stage: manifest.stage, matrix_dir: matrixDir, reanalyzed_at: new Date().toISOString(), cells: results };
  fs.writeFileSync(path.join(matrixDir, "matrix-report.json"), JSON.stringify(report, null, 2));
  fs.writeFileSync(path.join(matrixDir, "matrix-summary.md"), buildMarkdownSummary(report));
  console.log(buildMarkdownSummary(report));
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

  const exitCode = await new Promise((resolve) => {
    const child = spawn("node", args, { cwd: ROOT, stdio: "inherit" });
    child.once("exit", (code) => resolve(code ?? 1));
  });
  const created = fs.existsSync(cellBaseDir)
    ? fs.readdirSync(cellBaseDir).filter((n) => fs.existsSync(path.join(cellBaseDir, n, "summary.json"))).sort()
    : [];
  const runRoot = created.length > 0 ? path.join(cellBaseDir, created[created.length - 1]) : cellBaseDir;
  return { exitCode, runRoot };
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
    process.exitCode = rep.cells.every((c) => c.correctness_passed) ? 0 : 1;
    return;
  }

  const cells = buildStageCells(stage);
  if (cells.length === 0) throw new Error(`no matrix cells for stage '${stage}'`);
  const matrixDir = path.join(artifactsDir, `kp5-matrix-${stage}-${Date.now()}-${process.pid}`);
  fs.mkdirSync(matrixDir, { recursive: true });
  console.log(`=== KP-5 Matrix [${stage}] (${cells.length} cells) -> ${matrixDir} ===`);

  const manifestEntries = [];
  for (const cell of cells) {
    console.log(`\n--- Cell ${cell.id} ---`);
    const cellBase = path.join(matrixDir, cell.id);
    fs.mkdirSync(cellBase, { recursive: true });
    const { exitCode, runRoot } = await runCell(cell, cellBase);
    manifestEntries.push({ ...cell, exit_code: exitCode, run_root: runRoot });
    // Persist manifest after EVERY cell so partial/aborted matrices can always be reanalyzed!
    fs.writeFileSync(
      path.join(matrixDir, "matrix-manifest.json"),
      JSON.stringify({ stage, matrix_dir: matrixDir, cells: manifestEntries }, null, 2)
    );
  }

  const report = reanalyzeMatrixDir(matrixDir);
  console.log(`Matrix report saved to: ${path.join(matrixDir, "matrix-report.json")}`);
  process.exitCode = report.cells.every((c) => c.correctness_passed) ? 0 : 1;
}

main().catch((err) => {
  console.error(err?.stack || err);
  process.exitCode = 1;
});
