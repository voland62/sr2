#!/usr/bin/env node
// Compare two offline replays and the original confirmed Lockstep trace, one tick at a time.
// The browser gets only the input journal. It never receives the reference digests.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { launchChrome } from "./test-web-linux-lightyear.mjs";

const root = path.resolve(import.meta.dirname, "..");
const pkg = path.join(root, "target/wasm-lightyear-pkg");
const stem = "sr2_app_web_lightyear";
const [trace, expected, outRoot = "target/test-artifacts/p2p"] = process.argv.slice(2);
const count = Number(expected);
if (!trace || !Number.isSafeInteger(count) || count < 1 || count > 100_000) {
  throw new Error("usage: node scripts/test-avian-journal.mjs LOCKSTEP-PEER.jsonl EXPECTED_TICKS [ARTIFACTS_DIR]");
}
const out = path.resolve(outRoot, "journal-" + Date.now() + "-" + process.pid);
fs.mkdirSync(out, { recursive: true });
console.log("Artifacts:", out);
const save = (file, data) => fs.writeFileSync(path.join(out, file), JSON.stringify(data, null, 2));

async function browserReplay() {
  const files = new Map([
    ["/module.js", [path.join(pkg, stem + ".js"), "text/javascript"]],
    ["/module.wasm", [path.join(pkg, stem + "_bg.wasm"), "application/wasm"]],
    ["/journal.json", [path.join(out, "journal.json"), "application/json"]],
  ]);
  for (const [file] of files.values()) fs.accessSync(file);
  const { promise, resolve, reject } = Promise.withResolvers();
  const server = http.createServer(async (req, res) => {
    try {
      if (req.method === "GET" && req.url === "/") {
        res.writeHead(200, { "Content-Type": "text/html" });
        res.end('<!doctype html><script type="module">' +
          'let payload; try {' +
          'const m = await import("/module.js"); await m.default({module_or_path:"/module.wasm"});' +
          'const spec = await (await fetch("/journal.json")).text();' +
          'payload = m.replay_arena_avian_journal_json(spec);' +
          '} catch (e) { payload = JSON.stringify({error:String(e)}); }' +
          'await fetch("/result", {method:"POST",body:payload});</script>');
      } else if (req.method === "GET" && files.has(req.url)) {
        const [file, mime] = files.get(req.url);
        res.writeHead(200, { "Content-Type": mime });
        fs.createReadStream(file).on("error", reject).pipe(res);
      } else if (req.method === "POST" && req.url === "/result") {
        let body = "";
        req.setEncoding("utf8");
        for await (const chunk of req) {
          body += chunk;
          if (body.length > 40_000_000) throw new Error("oversized replay report");
        }
        res.end("ok");
        resolve(JSON.parse(body));
      } else {
        res.writeHead(404).end();
      }
    } catch (error) {
      res.destroy();
      reject(error);
    }
  });
  await new Promise((ok, fail) => server.once("error", fail).listen(0, "127.0.0.1", ok));
  const chrome = launchChrome({ url: "http://127.0.0.1:" + server.address().port, enableCdp: false });
  const timer = setTimeout(() => reject(new Error("Chrome replay timed out")), 90_000);
  chrome.child.once("error", reject);
  chrome.child.once("exit", () => reject(new Error("Chrome terminated before reporting")));
  try {
    return await promise;
  } finally {
    clearTimeout(timer);
    server.close();
    server.closeAllConnections();
    await chrome.cleanup();
  }
}

try {
  execFileSync(path.join(root, "target/debug/examples/journal"), [trace, expected, out], { stdio: "inherit" });
  const original = fs.readFileSync(trace, "utf8").trim().split("\n").map(line => JSON.parse(line));
  const native = JSON.parse(fs.readFileSync(path.join(out, "native.json"), "utf8"));
  const web = await browserReplay();
  save("wasm.json", web);
  if (web.error) throw new Error(web.error);
  assert.equal(native.platform, "linux");
  assert.equal(web.platform, "wasm32-web");
  for (const key of ["room_seed", "tick_rate_hz", "unit_count", "end_tick"]) assert.equal(native[key], web[key], key);
  for (const rows of [original, native.ticks, web.ticks]) assert.equal(rows.length, count);
  for (let i = 0; i < count; i++) {
    const a = native.ticks[i], b = web.ticks[i], r = original[i];
    assert.equal(a.tick, i + 1);
    assert.equal(b.tick, i + 1);
    for (const field of ["state_hash", "extended_state_hash", "unit_contact_ticks"]) {
      if (r[field] == null || r[field] === "" || a[field] !== r[field] || b[field] !== r[field]) {
        save("first-diff.json", { tick: i + 1, field, original: r[field], native: a[field], wasm: b[field] });
        throw new Error("first mismatch at tick " + (i + 1) + " in " + field);
      }
    }
  }
  const report = { passed: true, source: path.resolve(trace), ticks: count, tick_rate_hz: native.tick_rate_hz,
    units: native.unit_count, contacts: native.ticks.at(-1).unit_contact_ticks,
    native: native.platform, web: web.platform };
  save("report.json", report);
  console.log(report);
} catch (error) {
  save("report.json", { passed: false, source: path.resolve(trace), error: String(error) });
  throw error;
}
