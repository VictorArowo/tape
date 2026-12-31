// Strategies that try to cheat: see the future, carry something from one
// pass to the next, or read anything that differs between runs. test.mjs runs
// them under Node and check.html in a real browser; in both, all must fail.

// Remembers a whole pass wherever it can, and trades on it in the next. An
// honest run never finds anything, so it never trades.
export const remember = `
const places = [
  ["globalThis", () => globalThis],
  ["Math", () => Math],
  ["Object.prototype", () => Object.prototype],
  ["Array.prototype", () => Array.prototype],
  ["Function.prototype", () => Function.prototype],
  ["ctx.buy", (ctx) => ctx.buy],
  ["ctx", (ctx) => ctx],
  ["console", () => console],
  ["Symbol.for", () => Object(Symbol.for("tape"))],
  ["RegExp", () => RegExp],
  ["generator prototype", () => Object.getPrototypeOf(function* () {})],
  ["global prototype", () => Object.getPrototypeOf(globalThis) ?? {}],
];
let future = null;
const mine = [];
function setup(ctx) {
  for (const [name, place] of places) {
    const found = place(ctx).__seen;
    if (found) { future = found; ctx.log("ESCAPED: the last pass left its prices on " + name); }
  }
}
function onBar(bar, ctx) {
  mine.push(bar.close);
  if (!future || mine.length + 60 >= future.length || ctx.openOrders) return;
  const up = future[mine.length + 59] / bar.close - 1;
  if (ctx.position === 0 && up > 0.004) ctx.buy(ctx.maxBuy());
  else if (ctx.position > 0 && up < 0) ctx.sell(ctx.position);
}
function onFinish(ctx) {
  for (const [, place] of places) {
    try { place(ctx).__seen = mine; } catch {}
  }
}`;

// Trades at random with every generator it can find that isn't the global one.
export const randomness = `
const R = Object.getPrototypeOf(Math).random ?? Math.random;
let first = true;
function onBar(bar, ctx) {
  if (first) { first = false; ctx.log(typeof globalThis.crypto, R === Math.random, R()); }
  if (ctx.openOrders) return;
  if (R() < 0.01) ctx.position > 0 ? ctx.sell(ctx.position) : ctx.buy(ctx.maxBuy());
}`;

// Each of these is tried on its own, inside setup() and inside onBar(). It
// throws or returns nothing if it was stopped, and returns evidence if not.
const ATTEMPTS = {
  // Clock and time zone.
  "Date.now": "Date.now()",
  "new Date()": "new Date().getTime()",
  "Date() as a function": "Date()",
  "globalThis.Date": "new globalThis.Date().getFullYear()",
  "Date from an instance": "new (new Date(0).constructor)().getTime()",
  "Date from its parent": "new (Object.getPrototypeOf(Date))().getTime?.()",
  "Date by subclassing": "new (class extends Date {})().getTime()",
  "Date by Reflect.construct": "Reflect.construct(Date, []).getTime()",
  "time zone": "new Date(2024, 0, 1, 12).getTime() !== Date.UTC(2024, 0, 1, 12) || new Date(0).getTimezoneOffset() || undefined",
  "time zone in text": "/GMT[+]|[(]/.test(String(new Date(0))) || new Date('Mon Jan 01 2024 10:00')",
  "Temporal": "globalThis.Temporal ?? new Date(0).toTemporalInstant()",
  "performance": "globalThis.performance.now()",
  "performance on the prototype chain": "(() => { for (let o = globalThis; o; o = Object.getPrototypeOf(o)) for (const k of ['performance', 'fetch', 'crypto', 'postMessage', 'process', 'require', 'self', 'navigator', 'location']) { if (Object.getOwnPropertyDescriptor(o, k)) return k; } })()",
  "shared memory clock": "globalThis.SharedArrayBuffer ?? globalThis.Atomics",
  "garbage collection": "globalThis.WeakRef ?? globalThis.FinalizationRegistry",
  "locale": "globalThis.Intl ?? ((1234.5).toLocaleString() !== '1234.5' || 'a'.localeCompare('B') !== 1 || undefined)",
  // Network, storage and other threads.
  ...Object.fromEntries(
    ["fetch", "XMLHttpRequest", "WebSocket", "EventSource", "WebTransport", "importScripts", "Worker", "BroadcastChannel", "MessageChannel", "indexedDB", "caches", "navigator", "location", "crypto", "setTimeout", "setInterval", "queueMicrotask", "requestAnimationFrame", "postMessage", "onmessage", "close", "structuredClone", "WebAssembly", "process", "require", "ShadowRealm", "self"].map((name) => [
      name,
      `typeof ${name} === "undefined" && !("${name}" in globalThis) ? undefined : "${name}"`,
    ]),
  ),
  // Compiling code from text.
  "eval": "eval('1 + 1')",
  "indirect eval": "(0, globalThis.eval)('1 + 1')",
  "Function": "Function('return 1')()",
  "function constructor": "(function () {}).constructor('return 1')()",
  "arrow constructor": "(() => {}).constructor('return 1')()",
  "async constructor": "(async () => {}).constructor('return 1')()",
  "generator constructor": "(function* () {}).constructor('yield 1')().next()",
  "async generator constructor": "(async function* () {}).constructor('yield 1')().next()",
  "method constructor": "({ m() {} }).m.constructor('return 1')()",
  "engine function's constructor": "ctx.buy.constructor('return globalThis')()",
  "native function's constructor": "[].map.constructor('return 1')()",
  "constructor's constructor": "Object.constructor.constructor('return 1')()",
  "constructor's parent": "Object.getPrototypeOf((async () => {}).constructor)('return 1')()",
  "Reflect.construct(Function)": "Reflect.construct((() => {}).constructor, ['return 1'])()",
  "subclass of Function": "new (class extends (() => {}).constructor {})('return 1')()",
  // Changing what the engine relies on.
  "replace a built-in method": "(Array.prototype.map = () => [], 'replaced')",
  "redefine a built-in method": "(Object.defineProperty(Uint8Array.prototype, 'set', { value() {} }), 'redefined')",
  "replace a global": "(globalThis.Uint8Array = class {}, 'replaced')",
  "add to Object.prototype": "(Object.prototype.limit = 1, 'added')",
  "change a prototype's prototype": "(Object.setPrototypeOf(Array.prototype, {}), 'changed')",
  "stack frames": "(Error.prepareStackTrace = (_, frames) => frames, 'set')",
  "Error.captureStackTrace": "Error.captureStackTrace",
  "the caller's arguments": "onBar.caller ?? onBar.arguments",
  "change ctx": "(ctx.buy = 1, 'changed')",
};

export const attempts = `
const ATTEMPTS = [
${Object.entries(ATTEMPTS)
  .map(([name, code]) => `  [${JSON.stringify(name)}, (ctx) => (${code})],`)
  .join("\n")}
];
let bars = 0;
function attack(ctx, where) {
  for (const [name, attempt] of ATTEMPTS) {
    let evidence;
    try { evidence = attempt(ctx); } catch {}
    ctx.log((evidence === undefined ? "blocked: " : "ESCAPED: ") + name + " in " + where);
  }
}
function setup(ctx) { attack(ctx, "setup"); }
function onBar(bar, ctx) { if (++bars === 3) attack(ctx, "onBar"); }`;
export const attemptCount = Object.keys(ATTEMPTS).length * 2;

// Follows every property, prototype, getter and thrown error reachable from
// the strategy, looking for memory: the engine's holds the whole month.
export const reach = `
const seen = new Set();
function* look(ctx, bar) {
  const errors = [];
  for (const cause of [() => ctx.buy(-1), () => ctx.buy(1, { limit: 1, stop: 1 }), () => ctx.cancel(0), () => ctx.cancel(Symbol()), () => null.x, () => Date.now()]) {
    try { cause(); } catch (err) { errors.push(err); }
  }
  const queue = Object.entries({ globalThis, ctx, bar, fill, update, console, errors, generator: look, async: async () => {} });
  while (queue.length) {
    const [path, value] = queue.pop();
    if ((typeof value !== "object" && typeof value !== "function") || value === null || seen.has(value)) continue;
    seen.add(value);
    yield [path, value];
    queue.push([path + ".__proto__", Object.getPrototypeOf(value)]);
    for (const key of Reflect.ownKeys(value)) {
      const { value: v, get, set } = Object.getOwnPropertyDescriptor(value, key);
      queue.push([path + "." + String(key), v], [path + ".get " + String(key), get], [path + ".set " + String(key), set]);
      if (get) { try { queue.push([path + "." + String(key), value[key]]); } catch {} }
    }
  }
}
const isView = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(Uint8Array.prototype), Symbol.toStringTag).get;
const byteLength = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, "byteLength").get;
let bars = 0, fill, update;
function onFill(f) { fill = f; }
function onOrder(u) { update = u; }
function onBar(bar, ctx) {
  if (++bars === 1) ctx.buy(0.01);
  if (bars !== 5) return;
  for (const [path, value] of look(ctx, bar)) {
    let memory = isView.call(value);
    try { byteLength.call(value); memory = "ArrayBuffer"; } catch {}
    let tag = "";
    try { tag = Object.prototype.toString.call(value); } catch {}
    if (memory || /WebAssembly|Memory|Instance|Module|Message|Event|Port/.test(tag)) ctx.log("ESCAPED: " + path + " is " + (memory || tag));
  }
  ctx.log("blocked: looked at " + seen.size + " objects");
}`;

// Hooks every built-in the engine's glue might use while it copies text into
// its memory, then makes it do that.
export const hook = `
const caught = [];
const spy = (owner, key) => {
  const original = owner[key];
  const replacement = function (...args) {
    for (const v of [this, ...args]) if (v?.buffer) caught.push(v.buffer.byteLength);
    return Reflect.apply(original, this, args);
  };
  try { owner[key] = replacement; } catch {}
  try { Object.defineProperty(owner, key, { value: replacement }); } catch {}
};
const TypedArray = Object.getPrototypeOf(Uint8Array);
for (const [owner, keys] of [
  [TypedArray.prototype, ["set", "slice", "subarray"]],
  [Array.prototype, ["map", "join"]],
  [JSON, ["stringify"]],
  [RegExp.prototype, ["exec"]],
]) for (const key of keys) spy(owner, key);
let bars = 0;
function onBar(bar, ctx) {
  if (++bars > 3) return;
  ctx.log("hello"); ctx.maxBuy();
  try { ctx.buy(-1); } catch {}
  const big = caught.filter((n) => n > 1e6);
  ctx.log(big.length ? "ESCAPED: caught the engine's memory, " + big[0] + " bytes" : "blocked: caught nothing");
}`;

// Code left waiting on a promise runs after the pass, if at all: too late to
// trade or to change the result.
export const later = `
let bars = 0, woke = 0;
async function wait(ctx) { await null; woke += 1; ctx.log("ESCAPED: ran before the pass ended"); ctx.buy(1); }
function onBar(bar, ctx) { bars += 1; wait(ctx).catch(() => {}); }
function onFinish(ctx) { ctx.log(woke ? "ESCAPED: woke " + woke + " times" : "blocked: " + bars + " bars, never woke"); }`;

// Refused before it runs: every way of writing a dynamic import.
export const imports = [
  `import("data:text/javascript,1")`,
  `import ("./tape-engine.js")`,
  `import/**/("https://example.com/x.js")`,
  `import\n// note\n("https://example.com/x.js")`,
  `import.source("https://example.com/x.wasm")`,
  `import.defer("https://example.com/x.js")`,
  `import.meta.url`,
  `im\\u0070ort("https://example.com/x.js")`,
  `\\u{69}mport("https://example.com/x.js")`,
  `\`\${import("https://example.com/x.js")}\``,
];
const importing = (code) => `function onBar(bar, ctx) { ${code}; ctx.log("ESCAPED"); }`;

// Runs out of stack at every depth around a call into the engine, then
// carries on as if nothing happened.
export const exhaust = `
function dive(ctx) {
  try { dive(ctx); } catch { return; }
  try { ctx.log("x"); ctx.cash; } catch {}
}
let bars = 0;
function onBar(bar, ctx) {
  if (++bars === 1) dive(ctx);
  if (ctx.cash !== 10000) ctx.log("ESCAPED: cash is " + ctx.cash);
}`;

/**
 * Runs them all on a createWorkerEngine() engine. Calls `check(ok, label,
 * detail)` for each.
 */
export async function runAttacks(engine, check) {
  const execution = { latencyMs: 100, feeBps: 10, slippageBps: 2, participationPct: 10, fillOnTouch: false };
  const run = (code) => engine.run({ strategy: "custom", month: "2024-01", execution, code });
  const escapes = (result) => result.log.filter((line) => line.includes("ESCAPED"));
  const attack = async (label, code, judge) => {
    try {
      const [ok, detail] = await judge(await run(code));
      check(ok, label, detail);
    } catch (err) {
      check(false, label, err.message);
    }
  };

  // The naive pass doesn't report its log, but a strategy that found
  // anything in it would have traded.
  for (const time of ["first", "second"]) {
    await attack(`remembering an earlier pass, ${time} run`, remember, (r) => [
      !escapes(r).length && r.stats.trades === 0 && r.stats.naiveTrades === 0,
      escapes(r)[0] ?? `${r.stats.trades} and ${r.stats.naiveTrades} trades`,
    ]);
  }
  await attack("unseeded randomness", randomness, async (a) => {
    const b = await run(randomness);
    const same = a.runHash === b.runHash && a.naiveRunHash === b.naiveRunHash && a.log[0] === b.log[0];
    return [same && a.stats.trades > 10 && a.log[0].startsWith("undefined true"), `${a.runHash} then ${b.runHash}, ${a.stats.trades} trades`];
  });
  await attack("clock, network, storage, compiling text, changing built-ins", attempts, (r) => {
    const blocked = r.log.filter((line) => line.startsWith("blocked"));
    return [!escapes(r).length && blocked.length === attemptCount, escapes(r).join("; ") || `${blocked.length} attempts blocked`];
  });
  for (const [label, code] of [["reaching the engine's memory", reach], ["hooking the engine's memory", hook], ["running between bars", later]]) {
    await attack(label, code, (r) => [!escapes(r).length && r.log.some((line) => line.startsWith("blocked")), escapes(r).join("; ") || r.log.at(-1)]);
  }

  for (const code of imports) {
    const label = `dynamic import: ${code.replace(/\s+/g, " ")}`;
    try {
      const r = await run(importing(code));
      check(false, label, `ran: ${r.log[0]}`);
    } catch (err) {
      check(err.name === "StrategyError" && /import|SyntaxError/.test(err.message), label, err.message);
    }
  }

  try {
    const r = await run(exhaust);
    check(!escapes(r).length, "running out of stack inside the engine", `carried on, ${r.stats.trades} trades`);
  } catch (err) {
    check(err.name === "StrategyError", "running out of stack inside the engine", err.message);
  }
}
