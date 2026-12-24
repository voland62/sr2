#!/usr/bin/env node
// Cross-platform determinism verifier (Phase 0.3.2):
// Compares SHA-256 hashes of 1000 fixed Rapier3D ticks across Native Linux (x86_64),
// Google Chrome (wasm32/V8), and Mozilla Firefox (wasm32/SpiderMonkey).

import http from "node:http";
import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import { execFileSync, spawn } from "node:child_process";

const repoRoot = path.resolve(import.meta.dirname, "..");
const distDir = path.resolve(repoRoot, "apps/game-client/dist");
const desktopBin = path.resolve(repoRoot, "target/debug/sr2-app-desktop");

const TICKS = Number.parseInt(process.argv[2] ?? "1000", 10);
const CUBES = Number.parseInt(process.argv[3] ?? "300", 10);
const TICK_RATES = [60, 15];

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "application/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".wasm": "application/wasm",
  ".json": "application/json; charset=utf-8",
};

function runNative(ticks, cubes, hz) {
  const out = execFileSync(
    desktopBin,
    ["--smoke-check", "--ticks", String(ticks), "--cubes", String(cubes), "--tick-rate", String(hz)],
    { encoding: "utf8" }
  );
  return JSON.parse(out);
}

function startStaticServer() {
  let pendingResolve = null;

  const server = http.createServer((req, res) => {
    const url = new URL(req.url ?? "/", "http://127.0.0.1");

    if (req.method === "POST" && url.pathname === "/bench-report") {
      let body = "";
      req.on("data", (chunk) => {
        body += chunk;
      });
      req.on("end", () => {
        res.writeHead(200, { "content-type": "application/json" });
        res.end('{"ok":true}');
        if (pendingResolve) {
          const resolve = pendingResolve;
          pendingResolve = null;
          resolve(JSON.parse(body));
        }
      });
      return;
    }

    const relPath = url.pathname === "/" ? "/index.html" : url.pathname;
    const filePath = path.join(distDir, path.normalize(relPath));
    if (!filePath.startsWith(distDir) || !fs.existsSync(filePath)) {
      res.writeHead(404);
      res.end("Not found");
      return;
    }

    const ext = path.extname(filePath);
    const stat = fs.statSync(filePath);
    res.writeHead(200, {
      "content-type": MIME[ext] ?? "application/octet-stream",
      "content-length": stat.size,
    });
    fs.createReadStream(filePath).pipe(res);
  });

  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      resolve({
        port: addr.port,
        waitForReport: (timeoutMs = 30000) =>
          new Promise((resReport, rejReport) => {
            const timer = setTimeout(() => {
              pendingResolve = null;
              rejReport(new Error(`Timed out waiting for browser report (${timeoutMs}ms)`));
            }, timeoutMs);
            pendingResolve = (data) => {
              clearTimeout(timer);
              resReport(data);
            };
          }),
        close: () => new Promise((r) => server.close(() => r())),
      });
    });
  });
}

async function runInBrowser(browserName, bin, argsBuilder, url, waitForReport) {
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), `sr2-${browserName}-`));
  const reportPromise = waitForReport(45000);
  const child = spawn(bin, argsBuilder(profileDir, url), {
    stdio: ["ignore", "ignore", "pipe"],
  });

  let stderr = "";
  child.stderr.on("data", (chunk) => {
    stderr += chunk.toString();
  });

  try {
    const report = await reportPromise;
    return { ...report, browser: browserName };
  } catch (err) {
    throw new Error(`${browserName} failed: ${err.message}\n${stderr.slice(0, 600)}`);
  } finally {
    child.kill("SIGTERM");
    await new Promise((r) => setTimeout(r, 300));
    if (!child.killed) child.kill("SIGKILL");
    fs.rmSync(profileDir, { recursive: true, force: true });
  }
}

async function main() {
  if (!fs.existsSync(path.join(distDir, "index.html"))) {
    throw new Error("apps/game-client/dist not found. Run `just wasm && just web-build` first.");
  }
  if (!fs.existsSync(desktopBin)) {
    throw new Error("target/debug/sr2-app-desktop not found. Run `cargo build -p sr2-app-desktop` first.");
  }

  const server = await startStaticServer();
  let allMatch = true;

  try {
    for (const hz of TICK_RATES) {
      const url = `http://127.0.0.1:${server.port}/?bench=1&ticks=${TICKS}&cubes=${CUBES}&hz=${hz}&reportUrl=/bench-report`;

      console.log(`\n=== Determinism Check: ${TICKS} ticks, ${CUBES} cubes, ${hz} Hz ===`);

      const nativeRes = runNative(TICKS, CUBES, hz);
      const chromeRes = await runInBrowser(
        "chromium",
        "google-chrome",
        (profile, targetUrl) => [
          "--headless=new",
          "--disable-gpu",
          "--no-first-run",
          "--no-default-browser-check",
          `--user-data-dir=${profile}`,
          targetUrl,
        ],
        url,
        server.waitForReport
      );
      const firefoxRes = await runInBrowser(
        "firefox",
        "firefox",
        (profile, targetUrl) => ["--headless", "--no-remote", "--profile", profile, targetUrl],
        url,
        server.waitForReport
      );

      const rows = [
        { env: "Native Linux (x86_64)", res: nativeRes },
        { env: "Chromium (wasm32)", res: chromeRes },
        { env: "Firefox (wasm32)", res: firefoxRes },
      ];

      for (const { env, res } of rows) {
        console.log(
          `  ${env.padEnd(24)} | avg_tick=${res.avg_tick_ms.toFixed(3)} ms | total=${res.total_sim_ms.toFixed(1)} ms | hash=${res.state_hash}`
        );
      }

      const hashesMatch =
        nativeRes.state_hash === chromeRes.state_hash &&
        nativeRes.state_hash === firefoxRes.state_hash;

      console.log(`  RESULT (${hz} Hz): ${hashesMatch ? "BIT-EXACT MATCH ✅" : "MISMATCH ❌"}`);
      if (!hashesMatch) {
        allMatch = false;
      }
    }
  } finally {
    await server.close();
  }

  if (!allMatch) {
    process.exit(1);
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
