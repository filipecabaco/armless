#!/usr/bin/env node
// armless.js in a real browser: what tests/js/run-bare.mjs and boot.mjs do under Node. The page (browser.html)
// runs each machine and sends back how it ended, so this needs the browser and nothing else.
//
//   node tests/js/browser.mjs GUEST_DIR                    the self-test guest (guest/build.sh's OUT) in each
//                                                          form of compiled code, a user-mode program, the benchmark
//   node tests/js/browser.mjs --boot KERNEL INITRD [--expect TEXT]    boot Linux, with 1 and 2 CPUs
//
// --browser is chrome (the default), firefox or safari: the first two headless, with a profile of their own;
// Safari in a tab of the user's, which stays open. BROWSER_PROGRAM is the browser's program, if it isn't where
// it usually is. Needs build/armless.wasm and build/armless-smp.wasm (build-wasm.sh).
import http from "node:http";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { spawn, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../..");
const args = process.argv.slice(2);
const opt = (name) => { const i = args.indexOf(name); return i >= 0 ? args.splice(i, 2)[1] : undefined; };
const expect = opt("--expect") ?? "";
const browser = opt("--browser") ?? "chrome";
const boot = args[0] === "--boot" && args.shift();
const LIMIT_MS = 10 * 60_000;

const files = {}; // the guests, by the path the page asks for
const plan = [];
/** What must hold of each result, by name: a message when it doesn't */
const checks = {};
const add = (name, options, check, user) => { plan.push({ name, options, user }); checks[name] = check; };
const compiled = (r) => r.compiled && !(r.compiled.modules > 0 && r.compiled.runs > 0) && "no compiled code ran";

if (boot) {
  [files["/guest/kernel"], files["/guest/initrd"]] = args;
  for (const cpus of [1, 2]) {
    add(`Linux, ${cpus} CPU(s)`, {
      memory_mb: 512, cpus, boot: { kernel: "/guest/kernel", initrd: "/guest/initrd", cmdline: "console=ttyS0 rdinit=/init quiet" },
    }, (r) => compiled(r) || (r.stop.reason !== "poweroff" && `stopped: ${r.stop.reason}`) || (!r.out.includes(expect) && `no ${expect}`));
  }
} else {
  files["/guest/tests.bin"] = path.join(args[0], "tests.bin");
  files["/guest/bench.bin"] = path.join(args[0], "bench.bin");
  const suite = { memory_mb: 512, boot: { raw: "/guest/tests.bin", addr: 0x200000 } };
  const every = { ...suite, jit_threshold: 1, jit_sync: true };
  const passed = (r) => (r.stop.reason !== "poweroff" && `stopped: ${r.stop.reason}`) || (!/passed \d+, failed 0/.test(r.out) && "failures");
  add("self-tests, interpreted", { ...suite, jit: false }, passed);
  for (const [name, options] of [
    ["compiled", {}], ["compiled, jit_compact off", { jit_compact: false }], ["compiled, large_tlb off", { large_tlb: false }],
    ["compiled, low_memory off", { low_memory: false }], ["compiled, jit_merge off", { jit_merge: false }],
    ["compiled, jit_link off", { jit_link: false }], ["compiled, jit_simd off", { jit_simd: false }],
    ["compiled, long_runs off", { long_runs: false }],
    ["compiled, jit_sqrt and write_filter off", { jit_sqrt: false, write_filter: false }],
    ["compiled, linked by a loop", { jit_link: "loop", jit_refresh: true }],
  ]) add(`self-tests, ${name}`, { ...every, ...options }, (r) => passed(r) || compiled(r));
  add("self-tests, 2 CPUs", { ...suite, jit_threshold: 1, cpus: 2 }, passed);
  add("self-tests, 2 CPUs, jit_smp_stores off", { ...suite, jit_threshold: 1, cpus: 2, jit_smp_stores: false }, passed);
  // (jit_link undefined: as the browser does best)
  for (const jit_compact of [true, false]) for (const jit_link of [undefined, "loop"]) {
    add(`exclusives in user mode, jit_compact ${jit_compact}${jit_link ? ", linked by a loop" : ""}`,
      { memory_mb: 64, jit_threshold: 64, jit_compact, jit_link },
      (r) => compiled(r) || (r.stop.code !== 3_000_000 && JSON.stringify(r.stop)), "exclusives");
  }
  add("exclusives in user mode, 2 CPUs", { memory_mb: 64, jit_threshold: 64, cpus: 2 },
    (r) => r.stop.code !== 3_000_000 && JSON.stringify(r.stop), "exclusives");
  // Four processes that count: both CPUs have their share
  add("processes in user mode, 2 CPUs", { memory_mb: 64, cpus: 2 }, (r) => (r.stop.code !== 4 && JSON.stringify(r.stop)) ||
    (Math.min(...r.run_ms) < Math.max(...r.run_ms) / 4 && `one CPU did it: ${r.run_ms} ms`), "forks");
  add("benchmark", { memory_mb: 512, boot: { raw: "/guest/bench.bin", addr: 0x200000 } },
    (r) => compiled(r) || (!r.out.includes("bench total") && "not finished"));
}

const types = { ".html": "text/html", ".js": "text/javascript", ".mjs": "text/javascript", ".wasm": "application/wasm", ".json": "application/json" };
const results = [];
let finish;
const finished = new Promise((r) => (finish = r));
const server = http.createServer(async (req, res) => {
  const { pathname } = new URL(req.url, "http://x");
  // (Several CPUs share their memory, which a page may only when it is isolated)
  const headers = { "cross-origin-opener-policy": "same-origin", "cross-origin-embedder-policy": "require-corp" };
  if (req.method === "POST") {
    const parts = [];
    for await (const part of req) parts.push(part);
    const body = JSON.parse(Buffer.concat(parts));
    res.writeHead(204, headers).end();
    if (pathname === "/done") return finish(body);
    const wrong = body.error || checks[body.name](body);
    results.push({ ...body, wrong });
    const c = body.compiled;
    console.log(`${wrong ? "FAIL" : "ok  "} ${body.name}${body.ms ? `: ${(body.ms / 1000).toFixed(1)} s` : ""}${c ? `, ${c.modules} modules, ${c.runs} runs` : ""}`);
    if (wrong) console.log(`     ${wrong}\n${(body.out || "").slice(-3000)}`);
    return;
  }
  if (pathname === "/plan.json") return res.writeHead(200, { ...headers, "content-type": types[".json"] }).end(JSON.stringify(plan));
  const file = files[pathname] ?? path.join(root, pathname);
  const ours = files[pathname] || ["/js/", "/build/armless", "/tests/js/"].some((p) => pathname.startsWith(p)) && file.startsWith(root + path.sep);
  if (!ours || !fs.existsSync(file) || !fs.statSync(file).isFile()) return res.writeHead(404, headers).end();
  res.writeHead(200, { ...headers, "content-type": types[path.extname(file)] ?? "application/octet-stream", "content-length": fs.statSync(file).size });
  fs.createReadStream(file).pipe(res);
});
await new Promise((r) => server.listen(0, "127.0.0.1", r));

const url = `http://127.0.0.1:${server.address().port}/tests/js/browser.html`;
const profile = fs.mkdtempSync(path.join(os.tmpdir(), "armless-browser-"));
const known = {
  chrome: {
    programs: ["google-chrome", "google-chrome-stable", "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"],
    args: [
      "--headless=new", `--user-data-dir=${profile}`, "--no-first-run", "--no-default-browser-check", "--disable-extensions",
      "--disable-background-networking", "--disable-component-update", url,
    ],
  },
  firefox: {
    programs: ["firefox", "/Applications/Firefox.app/Contents/MacOS/firefox"],
    args: ["--headless", "--no-remote", "--profile", profile, url],
  },
  // `open` has Safari show the page, and waits (-W) until Safari ends
  safari: { programs: ["/usr/bin/open"], args: ["-W", "-a", "Safari", url] },
}[browser];
if (!known) throw new Error(`no browser ${browser}: chrome, firefox or safari`);
const runs = (p) => (path.isAbsolute(p) ? fs.existsSync(p) : spawnSync(p, ["--version"]).status === 0);
const program = process.env.BROWSER_PROGRAM ?? known.programs.find(runs);
if (!program) throw new Error(`no ${browser}: set BROWSER_PROGRAM to its program`);
const child = spawn(program, known.args, { stdio: ["ignore", "ignore", "pipe"] });
let log = "";
child.stderr.on("data", (b) => (log += b));
const gone = new Promise((r) => {
  child.on("error", (e) => r({ error: String(e) }));
  child.on("exit", (code) => r({ error: `${browser} ended by itself (${code})` }));
});
const late = new Promise((r) => setTimeout(r, LIMIT_MS, { error: `not finished after ${LIMIT_MS / 60_000} minutes` }).unref());

const end = await Promise.race([finished, gone, late]);
if (end.agent) console.log(end.agent);
if (child.exitCode === null) {
  child.kill();
  await gone;
}
server.close();
// (The browser's other processes end a little after it, and write there until then)
for (let i = 0; i < 20 && fs.existsSync(profile); i++) {
  try { fs.rmSync(profile, { recursive: true, force: true }); } catch { await new Promise((r) => setTimeout(r, 250)); }
}
const benchmark = results.find((r) => r.name === "benchmark");
if (benchmark?.out) console.log(benchmark.out.trim());
if (end.error) console.log(`FAIL ${end.error}\n${log.slice(-3000)}`);
const missing = plan.filter((p) => !results.some((r) => r.name === p.name));
if (missing.length) console.log(`FAIL never ended: ${missing.map((p) => p.name).join("; ")}`);
process.exitCode = end.error || missing.length || results.some((r) => r.wrong) ? 1 : 0;
