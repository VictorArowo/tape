// Checks the browser build. Run from the repository root:
//
//   node web/test.mjs [directory]
//
// The directory is a build from web/build.sh: web/dist if there is one,
// otherwise the committed site/engine, so nothing needs downloading. It
// checks that
//
// - every built-in strategy, under several execution settings, gives
//   identical run hashes and statistics in WebAssembly and natively (`tape
//   web run`; skipped, and it says so, if target/release/tape isn't built);
// - the crossover rewritten in JavaScript matches the native one exactly;
// - the example strategies run, mistakes are explained, and a runaway
//   strategy is stopped;
// - strategies that try to cheat can't (attacks.js).
//
// Custom strategies run through createWorkerEngine() as on the page, on
// Node's worker threads.

import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import { readFile } from "node:fs/promises";
import { pathToFileURL } from "node:url";
import { isDeepStrictEqual } from "node:util";
import { Worker as Thread } from "node:worker_threads";
import { runAttacks } from "./attacks.js";

const directory = process.argv[2] ?? (existsSync("web/dist/tape.wasm") ? "web/dist" : "site/engine");
const dist = new URL(`${pathToFileURL(directory).href}/`);
const { createEngine, createWorkerEngine } = await import(new URL("tape-engine.js", dist));
const { examples } = await import(new URL("strategies.js", dist));
const nativeBuilt = existsSync("target/release/tape");
console.log(`testing ${directory}\n`);

// Node's fetch doesn't read files, so serve the build directory by hand.
const fetchFile = async (url) => {
  try {
    const bytes = await readFile(new URL(url));
    return { ok: true, status: 200, arrayBuffer: async () => bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) };
  } catch {
    return { ok: false, status: 404 };
  }
};

// A browser's Worker, on a Node thread.
class NodeWorker extends EventTarget {
  constructor(url) {
    super();
    this.thread = new Thread(
      `const { parentPort } = require("node:worker_threads");
       globalThis.self = globalThis;
       self.postMessage = (message) => parentPort.postMessage(message);
       import(${JSON.stringify(String(url))}).then(() => {
         const { onmessage } = self;
         parentPort.on("message", (data) => onmessage({ data }));
       });`,
      { eval: true },
    );
    this.thread.on("message", (data) => this.dispatchEvent(Object.assign(new Event("message"), { data })));
    this.thread.on("error", (err) => this.dispatchEvent(Object.assign(new Event("error"), { message: err.message })));
  }
  postMessage(message) {
    this.thread.postMessage(message);
  }
  terminate() {
    this.thread.terminate();
  }
}

const engine = await createEngine({ base: dist.href, fetch: fetchFile });
const custom = createWorkerEngine({ base: dist.href, fetch: fetchFile, Worker: NodeWorker });

const realistic = { latencyMs: 100, feeBps: 10, slippageBps: 2, participationPct: 10, fillOnTouch: false };
const cases = [];
for (const [strategy, extra] of [
  ["sma", { fast: 20, slow: 100 }],
  ["meanrev", { window: 60, band: 2 }],
  ["breakout", { lookback: 240 }],
  ["hold", {}],
]) {
  for (const execution of [
    realistic,
    { ...realistic, fillOnTouch: true, participationPct: 100 },
    { latencyMs: 0, feeBps: 0, slippageBps: 0, participationPct: 100, fillOnTouch: true },
    { latencyMs: 750, feeBps: 25, slippageBps: 12.5, participationPct: 1, fillOnTouch: false },
  ]) {
    cases.push({ strategy, ...extra, month: strategy === "meanrev" ? "2024-03" : "2024-01", execution });
  }
}

let failures = 0;
const timings = [];
for (const params of cases) {
  const web = await engine.run(params);
  timings.push(web.elapsedMs);
  if (!nativeBuilt) continue;
  const native = JSON.parse(
    execFileSync("./target/release/tape", [
      "web", "run",
      "--data", new URL(`data/btcusdt-${params.month}.bin`, dist).pathname,
      "--params", JSON.stringify(params),
    ]).toString(),
  );
  const same =
    web.runHash === native.runHash &&
    web.naiveRunHash === native.naiveRunHash &&
    JSON.stringify(web.stats) === JSON.stringify(native.stats) &&
    JSON.stringify(web.equity) === JSON.stringify(native.equity);
  const label = `${params.strategy.padEnd(8)} ${params.month} fee ${String(params.execution.feeBps).padStart(4)} bps touch ${params.execution.fillOnTouch ? "y" : "n"}`;
  console.log(
    `${same ? "same" : "DIFFERENT"}  ${label}  return ${(web.stats.totalReturn * 100).toFixed(2).padStart(7)}%  naive ${(web.stats.naiveReturn * 100).toFixed(2).padStart(7)}%  trades ${String(web.stats.trades).padStart(5)}  ${web.elapsedMs.toFixed(0).padStart(4)} ms  ${web.runHash}`,
  );
  if (!same) failures += 1;
}
if (!nativeBuilt) console.log("SKIPPED  comparing with the native engine: target/release/tape isn't built");

// Bad input is reported, not thrown away.
try {
  await engine.run({ ...cases[0], slow: 5 });
  console.log("DIFFERENT  expected an error for fast >= slow");
  failures += 1;
} catch (err) {
  console.log(`error ok  ${err.message}`);
}

// The native crossover, in JavaScript: exact sums of closes in cents, and
// all-in sizing at the bar's close.
const cross = `
const FAST = 20, SLOW = 100;
const cents = [];
function onBar(bar, ctx) {
  cents.push(Math.round(bar.close * 100));
  const n = cents.length;
  if (n < SLOW || ctx.openOrders > 0) return;
  const sum = (len) => cents.slice(n - len).reduce((a, b) => a + b, 0);
  const wantLong = sum(FAST) * SLOW > sum(SLOW) * FAST;
  if (wantLong && ctx.position === 0) {
    const qty = ctx.maxBuy(bar.close);
    if (qty > 0) ctx.buy(qty);
  } else if (!wantLong && ctx.position > 0) {
    ctx.sell(ctx.position);
  }
}`;

console.log("");
for (const params of cases.filter((c) => c.strategy === "sma")) {
  const native = await engine.run(params);
  const js = await custom.run({ ...params, strategy: "custom", code: cross });
  const same =
    js.runHash === native.runHash &&
    js.naiveRunHash === native.naiveRunHash &&
    isDeepStrictEqual(js.stats, native.stats) &&
    isDeepStrictEqual([js.dates, js.equity, js.naiveEquity, js.fills], [native.dates, native.equity, native.naiveEquity, native.fills]);
  console.log(`${same ? "same" : "DIFFERENT"}  custom crossover vs native, fee ${String(params.execution.feeBps).padStart(4)} bps  ${js.elapsedMs.toFixed(0).padStart(4)} ms  ${js.runHash}`);
  if (!same) failures += 1;
}

for (const example of examples) {
  for (const month of ["2024-01", "2024-03"]) {
    try {
      const r = await custom.run({ strategy: "custom", code: example.code, month, execution: realistic });
      const again = await custom.run({ strategy: "custom", code: example.code, month, execution: realistic });
      const ok = r.stats.trades > 0 && again.runHash === r.runHash;
      console.log(`${ok ? "runs" : "DIFFERENT"}  ${example.id.padEnd(9)} ${month}  return ${(r.stats.totalReturn * 100).toFixed(2).padStart(7)}%  naive ${(r.stats.naiveReturn * 100).toFixed(2).padStart(7)}%  trades ${String(r.stats.trades).padStart(5)}  log ${r.log.length}  ${r.elapsedMs.toFixed(0).padStart(4)} ms`);
      if (!ok) failures += 1;
    } catch (err) {
      console.log(`FAILED  ${example.id} ${month}: ${err.message}`);
      failures += 1;
    }
  }
}

// Mistakes, and what the page is told about them.
const base = { strategy: "custom", month: "2024-01", execution: realistic };
const mistakes = [
  ["syntax error", "function onBar(bar, ctx) {", /SyntaxError/],
  ["no onBar", "function onbar() {}", /define a function onBar/],
  ["throws", "let n = 0;\nfunction onBar(bar, ctx) {\n  n += 1;\n  if (n === 500) null.price;\n}", /TypeError: .*null.*\(line 4\), in onBar at 2024-01-01T08:20:00Z/],
  ["bad quantity", "function onBar(bar, ctx) { ctx.buy(-1); }", /positive quantity/],
  ["limit and stop", "function onBar(bar, ctx) { ctx.buy(0.1, { limit: 1, stop: 2 }); }", /not both/],
  ["clock", "function onBar(bar, ctx) { Date.now(); }", /no clock/],
  ["network", "function onBar(bar, ctx) { fetch('https://api.binance.com'); }", /fetch is not defined/],
  ["top level", "throw new Error('nope');\nfunction onBar() {}", /nope/],
];
for (const [label, code, expected] of mistakes) {
  try {
    await custom.run({ ...base, code });
    console.log(`DIFFERENT  expected an error for ${label}`);
    failures += 1;
  } catch (err) {
    const ok = expected.test(err.message) && err.name === "StrategyError";
    console.log(`${ok ? "error ok" : "DIFFERENT"}  ${label.padEnd(14)} ${err.message}`);
    if (!ok) failures += 1;
  }
}

// Seeded randomness and logging: the same code gives the same run.
const coin = "function onBar(bar, ctx) {\n  if (ctx.openOrders > 0) return;\n  if (Math.random() < 0.01) ctx.position > 0 ? ctx.sell(ctx.position) : ctx.buy(ctx.maxBuy());\n}\nfunction onFill(fill, ctx) { console.log(fill.side, fill.qty, 'at', fill.price); }";
const flips = [await custom.run({ ...base, code: coin }), await custom.run({ ...base, code: coin })];
const seeded = flips[0].runHash === flips[1].runHash && flips[0].stats.trades > 10 && flips[0].log.length === flips[0].stats.trades && /^(buy|sell) [\d.]+ at [\d.]+$/.test(flips[0].log[0]);
console.log(`${seeded ? "same" : "DIFFERENT"}  random strategy twice: ${flips[0].stats.trades} trades, log "${flips[0].log[0]}"`);
if (!seeded) failures += 1;

// Ordinary code isn't tripped up by frozen built-ins, and dates work in UTC.
const ordinary = `
class Oops extends Error { constructor(m) { super(m); this.name = "Oops"; } }
function Old() {} Old.prototype.toString = function () { return "old"; };
const plain = {}; plain.toString = () => "plain"; plain.valueOf = () => 2;
function setup(ctx) {
  const d = new Date(Date.UTC(2024, 0, 31, 23, 30));
  ctx.log(new Oops("x").name, String(new Old()), String(plain), plain * 2, d.getHours(), d.getDay(), String(d), d instanceof Date, new Date("2024-01-31T23:30").getTime() === d.getTime(), [3, 1, 2].sort().join());
}
function onBar() {}`;
const plainRun = await custom.run({ ...base, code: ordinary });
const expected = "Oops old plain 4 23 3 2024-01-31T23:30:00.000Z true true 1,2,3";
console.log(`${plainRun.log[0] === expected ? "same" : "DIFFERENT"}  ordinary code: ${plainRun.log[0]}`);
if (plainRun.log[0] !== expected) failures += 1;

// Runaway code is stopped, on its own and on request, and the next run works.
const impatient = createWorkerEngine({ base: dist.href, fetch: fetchFile, Worker: NodeWorker, timeoutMs: 500 });
const endless = { ...base, code: "function onBar() { while (true) {} }" };
const outcome = (run) => run.then(() => "it finished", (err) => err.message);
const stopping = outcome(custom.run(endless));
setTimeout(() => custom.stop(), 300);
for (const [label, run, expected] of [
  ["endless loop", outcome(impatient.run(endless)), /stopped after 0.5 seconds/],
  ["stop button", stopping, /^stopped$/],
]) {
  const message = await run;
  const ok = expected.test(message);
  console.log(`${ok ? "error ok" : "DIFFERENT"}  ${label.padEnd(14)} ${message}`);
  if (!ok) failures += 1;
}

// Custom code never runs in the page's own realm.
const inPage = await outcome(engine.run({ ...base, code: coin }));
console.log(`${/createWorkerEngine/.test(inPage) ? "error ok" : "DIFFERENT"}  in the page    ${inPage}`);
if (!/createWorkerEngine/.test(inPage)) failures += 1;

console.log("");
await runAttacks(custom, (ok, label, detail) => {
  console.log(`${ok ? "blocked" : "ESCAPED"}  ${label}: ${detail}`);
  if (!ok) failures += 1;
});

timings.sort((a, b) => a - b);
console.log(`\n${cases.length} built-in runs, median ${timings[timings.length >> 1].toFixed(0)} ms per run (two backtests each)`);
if (failures) {
  console.log(`${failures} mismatches`);
  process.exit(1);
}
console.log(nativeBuilt ? "WebAssembly and native results are identical, and every attack failed" : "every attack failed; native results weren't compared");
process.exit(0);
