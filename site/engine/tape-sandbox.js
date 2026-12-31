// The realm a custom strategy runs in, and the pass that runs there.
//
// tape-engine.js starts a new worker for every pass of a custom strategy
// (the chosen settings and the naive comparison are separate passes), so
// nothing one pass learned can reach the next. In that worker, before any of
// the strategy's code is evaluated, lockdown():
//
// - removes every global that isn't part of the JavaScript language itself,
//   from the global object and everything it inherits from. It works from a
//   list of what to keep, so whatever a browser adds later goes too;
// - removes the ways to compile code from text (eval and the four function
//   constructors), and refuses code that mentions `import`, the one way to
//   load code that is syntax and can't be removed;
// - seeds Math.random, takes the clock and the local time zone out of Date,
//   and makes locale-dependent methods locale-independent;
// - freezes the language's built-in objects. This is what keeps the engine's
//   memory, which holds the whole month, out of reach: the engine's glue
//   runs in the same realm, and a strategy that could replace, say,
//   Uint8Array.prototype.set would be handed that memory by the next call.
//
// It then checks its own work and refuses to run anything if a global it
// meant to remove is still there.
//
// What this doesn't do: it isn't a defence against bugs in the browser
// itself, and how deep recursion can go or how much memory there is still
// varies from run to run, so code that measures those can behave
// differently each time.

import { StrategyError, createInstance } from "./tape-engine.js";

// Things the glue needs that lockdown() removes.
const compileFunction = globalThis.Function;
const clock = performance.now.bind(performance);
const encoder = new TextEncoder();

const HOOKS = ["setup", "onBar", "onFill", "onOrder", "onFinish"];
// Lines Function() adds before the code, plus the "use strict" line.
const LINE_OFFSET = 3;

// Codes from tape_core::abi.
const SIDE = { buy: 0, sell: 1 };
const ORDER = { market: 0, limit: 1, stop: 2 };
const TIF = { gtc: 0, ioc: 1 };
const UPDATES = ["accepted", "rejected", "cancelled", "filled"];
const REJECT_REASONS = ["unknown instrument", "invalid quantity", "invalid price", "insufficient cash", "insufficient position"];
const CANCEL_REASONS = ["requested", "immediate or cancel", "insufficient cash", "insufficient position", "end of data"];
const REFUSED = {
  "-1": "orders can only be sent from inside a callback",
  "-2": "that order has an invalid quantity, price or id",
  "-3": "a callback can send at most 1000 orders and cancels",
};

// --- The realm -------------------------------------------------------------------

// The language's own globals. Left out on purpose: eval; SharedArrayBuffer and
// Atomics, which can be made into a clock; WeakRef and FinalizationRegistry,
// which reveal when memory is reclaimed; Intl and Temporal, which know the
// time, time zone and locale; and WebAssembly.
const KEEP = [
  "globalThis", "undefined", "NaN", "Infinity",
  "Object", "Function", "Array", "String", "Number", "Boolean", "Symbol", "BigInt",
  "Math", "JSON", "Reflect", "Proxy", "RegExp", "Date", "Promise", "Iterator",
  "Map", "Set", "WeakMap", "WeakSet",
  "Error", "AggregateError", "EvalError", "RangeError", "ReferenceError", "SuppressedError", "SyntaxError", "TypeError", "URIError",
  "ArrayBuffer", "DataView", "Int8Array", "Uint8Array", "Uint8ClampedArray", "Int16Array", "Uint16Array", "Int32Array", "Uint32Array",
  "BigInt64Array", "BigUint64Array", "Float16Array", "Float32Array", "Float64Array",
  "parseInt", "parseFloat", "isNaN", "isFinite", "encodeURI", "encodeURIComponent", "decodeURI", "decodeURIComponent",
  "console",
];

// Everything not kept is removed, but a JavaScript engine can leave a global
// out when asked to list them (JavaScriptCore's shell does), so these are
// also removed, and checked for, by name.
const NEVER = [
  "performance", "Temporal", "Intl", "Event", "MessageEvent", "File", "SharedArrayBuffer", "Atomics", "WeakRef", "FinalizationRegistry",
  "crypto", "navigator", "location", "origin", "self", "process", "require", "Buffer",
  "fetch", "Request", "Response", "XMLHttpRequest", "WebSocket", "WebSocketStream", "WebTransport", "EventSource", "importScripts",
  "indexedDB", "caches", "cookieStore", "Worker", "SharedWorker", "BroadcastChannel", "MessageChannel", "postMessage", "close",
  "setTimeout", "setInterval", "setImmediate", "queueMicrotask", "requestAnimationFrame", "scheduler", "structuredClone",
  "eval", "ShadowRealm", "WebAssembly", "gc",
];

function seededRandom(seed) {
  // mulberry32
  return function random() {
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

// The global object and what it inherits from, up to Object.prototype.
function globalChain() {
  const chain = [];
  for (let o = globalThis; o && o !== Object.prototype; o = Object.getPrototypeOf(o)) chain.push(o);
  return chain;
}

function removeGlobals() {
  const keep = new Set(KEEP);
  for (const holder of globalChain()) {
    for (const key of [...Reflect.ownKeys(holder), ...NEVER]) {
      if (holder !== globalThis || !keep.has(key)) Reflect.deleteProperty(holder, key);
    }
  }
}

function set(target, key, value) {
  Object.defineProperty(target, key, { value, writable: true, enumerable: false, configurable: true });
}

function keepOnly(target, keys) {
  for (const key of Reflect.ownKeys(target)) {
    if (!keys.includes(key)) Reflect.deleteProperty(target, key);
  }
}

// Replaces the constructors every function inherits, which compile text.
function tameFunction() {
  const kinds = [function () {}, async function () {}, function* () {}, async function* () {}];
  for (const kind of kinds) {
    const prototype = Object.getPrototypeOf(kind);
    const constructor = function Function() {
      throw new TypeError("strategies can't compile code from text");
    };
    Object.defineProperty(constructor, "prototype", { value: prototype });
    set(prototype, "constructor", constructor);
  }
  set(globalThis, "Function", Function.prototype.constructor);
  delete Function.prototype.caller;
  delete Function.prototype.arguments;
}

// Date without a clock, a time zone or a locale: everything is UTC.
function tameDate() {
  const RealDate = Date;
  const { UTC, parse } = RealDate;
  const proto = RealDate.prototype;
  const { getTime, toISOString } = proto;

  const noClock = () => {
    throw new Error("strategies have no clock; use bar.time or ctx.time");
  };
  // Other formats, and ISO times without a zone, are read as local time.
  const ISO = /^\d{4}-\d\d-\d\d(T\d\d:\d\d(:\d\d(\.\d+)?)?(Z|[+-]\d\d:\d\d)?)?$/;
  const parseUtc = (text) => {
    const match = ISO.exec(text);
    if (!match) throw new Error(`dates must look like 2024-01-31 or 2024-01-31T09:30:00Z, got ${text}`);
    return parse(match[1] && !match[4] ? `${text}Z` : text);
  };
  const toMs = (value) => {
    if (typeof value === "object" && value !== null) {
      try {
        return getTime.call(value);
      } catch {
        value = String(value);
      }
    }
    return typeof value === "string" ? parseUtc(value) : Number(value);
  };

  function TamedDate(...args) {
    if (!new.target || args.length === 0) noClock();
    return Reflect.construct(RealDate, [args.length === 1 ? toMs(args[0]) : UTC(...args)], new.target);
  }
  Object.defineProperty(TamedDate, "name", { value: "Date" });
  Object.defineProperty(TamedDate, "prototype", { value: proto, writable: false });
  set(TamedDate, "now", noClock);
  set(TamedDate, "UTC", UTC);
  set(TamedDate, "parse", (text) => parseUtc(String(text)));

  const parts = ["FullYear", "Month", "Date", "Hours", "Minutes", "Seconds", "Milliseconds"];
  const text = (date, from, to) => (Number.isNaN(getTime.call(date)) ? "Invalid Date" : toISOString.call(date).slice(from, to));
  keepOnly(proto, [
    "constructor", "getTime", "setTime", "valueOf", "toISOString", "toUTCString", "toJSON", Symbol.toPrimitive, "getUTCDay",
    ...parts.flatMap((p) => [`getUTC${p}`, `setUTC${p}`]),
  ]);
  for (const part of parts) {
    set(proto, `get${part}`, proto[`getUTC${part}`]);
    set(proto, `set${part}`, proto[`setUTC${part}`]);
  }
  set(proto, "getDay", proto.getUTCDay);
  set(proto, "getTimezoneOffset", { getTimezoneOffset: () => 0 }.getTimezoneOffset);
  for (const [name, from, to] of [
    ["toString", 0, 24], ["toDateString", 0, 10], ["toTimeString", 11, 24],
    ["toLocaleString", 0, 24], ["toLocaleDateString", 0, 10], ["toLocaleTimeString", 11, 24],
  ]) {
    set(proto, name, { [name]() { return text(this, from, to); } }[name]);
  }
  set(proto, "constructor", TamedDate);
  set(globalThis, "Date", TamedDate);
}

function tameLocale() {
  const { toUpperCase, toLowerCase } = String.prototype;
  set(String.prototype, "toLocaleUpperCase", toUpperCase);
  set(String.prototype, "toLocaleLowerCase", toLowerCase);
  set(String.prototype, "localeCompare", {
    localeCompare(other) {
      const a = String(this);
      const b = String(other);
      return a < b ? -1 : a > b ? 1 : 0;
    },
  }.localeCompare);
  const plain = { toLocaleString() { return this.toString(); } }.toLocaleString;
  set(Number.prototype, "toLocaleString", plain);
  set(BigInt.prototype, "toLocaleString", plain);
}

// Freezing a prototype also stops ordinary code from giving its own objects
// a property of the same name by assignment (`err.name = "Oops"`). These are
// the ones people do assign, so make each an accessor that allows it.
function allowOverrides(proto) {
  for (const key of Reflect.ownKeys(proto)) {
    const { value, enumerable, configurable, writable } = Object.getOwnPropertyDescriptor(proto, key);
    if (!writable || !configurable) continue;
    Object.defineProperty(proto, key, {
      get: () => value,
      set(replacement) {
        if (this === proto) throw new TypeError(`strategies can't change the built-in ${String(key)}`);
        Object.defineProperty(this, key, { value: replacement, writable: true, enumerable: true, configurable: true });
      },
      enumerable,
      configurable,
    });
  }
}

function freezeIntrinsics() {
  const seen = new Set([globalThis]);
  const queue = [];
  const add = (value) => {
    if (((typeof value === "object" && value !== null) || typeof value === "function") && !seen.has(value)) {
      seen.add(value);
      queue.push(value);
    }
  };
  for (const name of KEEP) add(globalThis[name]);
  // Built-in objects that have no global name.
  const array = [];
  for (const value of [
    function* () {}, (function* () {})(), async function () {}, async function* () {}, (async function* () {})(),
    array.values(), new Map().entries(), new Set().values(), ""[Symbol.iterator](), "".matchAll(/x/g),
    array.values().map?.((v) => v), globalThis.Iterator?.from?.({ next() {} }),
  ]) {
    if (value) add(Object.getPrototypeOf(value));
  }
  while (queue.length) {
    const object = queue.pop();
    add(Object.getPrototypeOf(object));
    for (const key of Reflect.ownKeys(object)) {
      const { value, get, set } = Object.getOwnPropertyDescriptor(object, key);
      add(value);
      add(get);
      add(set);
    }
    Object.freeze(object);
  }
}

// Throws unless the only globals left are the ones meant to be, each fixed
// in place. Constants that can't be removed are fine (Chrome's workers have
// TEMPORARY and PERSISTENT, the numbers 0 and 1): they can't do or hold
// anything.
function verify() {
  const left = NEVER.filter((name) => name in globalThis);
  for (const holder of globalChain()) {
    for (const key of Reflect.ownKeys(holder)) {
      const { value, writable, configurable, get, set } = Object.getOwnPropertyDescriptor(holder, key);
      const fixed = !writable && !configurable && !get && !set;
      const constant = ["number", "string", "boolean", "undefined"].includes(typeof value);
      if (!fixed || !(constant || (holder === globalThis && KEEP.includes(key)))) left.push(String(key));
    }
  }
  for (const name of KEEP) {
    const value = globalThis[name];
    if (value && value !== globalThis && !Object.isFrozen(value)) left.push(name);
  }
  if (left.length) {
    throw new Error(`this browser won't let tape isolate a custom strategy, so it wasn't run (couldn't lock ${left.slice(0, 5).join(", ")})`);
  }
}

let locked = false;

/** Turns this realm, for good, into one a strategy can run in. */
function lockdown(log) {
  if (locked) throw new Error("a realm can only run one pass");
  locked = true;
  removeGlobals();
  set(globalThis, "console", { log, info: log, warn: log, error: log, debug: log });
  tameFunction();
  tameDate();
  tameLocale();
  set(Math, "random", seededRandom(0x7a9e));
  // Without stackTraceLimit, Chrome records no stacks, and so no lines.
  keepOnly(Error, ["prototype", "length", "name", "isError", "stackTraceLimit"]);
  // The rest are the text of the last match, by anyone.
  keepOnly(RegExp, ["prototype", "length", "name", "escape", Symbol.species]);
  allowOverrides(Object.prototype);
  for (const name of KEEP.filter((n) => n.endsWith("Error"))) {
    if (globalThis[name]) allowOverrides(globalThis[name].prototype);
  }
  freezeIntrinsics();
  for (const name of KEEP) {
    if (Object.hasOwn(globalThis, name)) {
      Object.defineProperty(globalThis, name, { value: globalThis[name], writable: false, configurable: false });
    }
  }
  verify();
}

// --- The strategy's code -----------------------------------------------------------

// The line in the strategy's code an error came from, if the browser says.
function errorLine(err) {
  const match = /(?:<anonymous>|> Function):(\d+):\d+/.exec(err?.stack ?? "");
  const line = match ? Number(match[1]) - LINE_OFFSET : 0;
  return line > 0 ? line : undefined;
}

// Says what the strategy threw. That can be anything, including an object
// that throws again when it's read.
function describe(err) {
  try {
    const text = err instanceof Error ? `${err.name}: ${err.message}` : `threw ${String(err)}`;
    const line = errorLine(err);
    return line ? `${text} (line ${line})` : text;
  } catch {
    return "threw something that can't be shown";
  }
}

function formatArg(value) {
  if (typeof value === "string") return value;
  try {
    return JSON.stringify(value) ?? String(value);
  } catch {
    return String(value);
  }
}

// Compiles a strategy's source into a function that runs its top level and
// returns its callbacks.
function compile(code) {
  if (typeof code !== "string" || !code.trim()) throw new StrategyError("the strategy has no code");
  // `import(...)` can't be removed from the language, only refused. The
  // word can't be written with escapes, so looking for it is enough.
  const at = code.search(/\bimport\b/);
  if (at >= 0) {
    throw new StrategyError("strategies can't load other code, so the word “import” can't appear, even in a comment", code.slice(0, at).split("\n").length);
  }
  try {
    return compileFunction(
      `"use strict";\n${code}\n;return { ${HOOKS.map((h) => `${h}: typeof ${h} === "function" ? ${h} : undefined`).join(", ")} };`,
    );
  } catch (err) {
    throw new StrategyError(`${err.name}: ${err.message}`, errorLine(err));
  }
}

// What a strategy can read and do. Values are dollars and bitcoin. `engine`
// has the module's functions; the strategy only ever gets their numbers.
function createContext(engine, log) {
  function order(side, qty, options = {}) {
    if (typeof qty !== "number" || !(qty > 0)) {
      throw new TypeError(`an order needs a positive quantity of bitcoin, got ${formatArg(qty)}`);
    }
    const { limit, stop, ioc } = options;
    if (limit !== undefined && stop !== undefined) throw new TypeError("an order can have a limit price or a stop price, not both");
    const kind = limit !== undefined ? ORDER.limit : stop !== undefined ? ORDER.stop : ORDER.market;
    const price = limit ?? stop ?? 0;
    if (kind !== ORDER.market && !(typeof price === "number" && price > 0)) {
      throw new TypeError(`a ${kind === ORDER.limit ? "limit" : "stop"} price must be a positive number, got ${formatArg(price)}`);
    }
    // Market orders take what's there and cancel the rest, as the built-in
    // strategies' do; limit and stop orders wait until cancelled.
    const tif = (ioc ?? kind === ORDER.market) ? TIF.ioc : TIF.gtc;
    const id = engine.submit(side, kind, qty, price, tif);
    if (id < 0) throw new Error(REFUSED[id]);
    return id;
  }

  return Object.freeze({
    /** Close time of the bar being handled, in ms since 1970. */
    get time() { return engine.now(); },
    get cash() { return engine.cash(); },
    /** Bitcoin held. */
    get position() { return engine.position(); },
    /** Cash plus the position at the last price. */
    get equity() { return engine.equity(); },
    /** The last bar's close. */
    get price() { return engine.price(); },
    /** Orders sent and not yet finished, including ones on their way. */
    get openOrders() { return engine.openOrders(); },
    /** Buys `qty` bitcoin: at market, or pass { limit } or { stop }. Returns the order id. */
    buy: (qty, options) => order(SIDE.buy, qty, options),
    sell: (qty, options) => order(SIDE.sell, qty, options),
    cancel(id) {
      const result = engine.cancel(Number(id));
      if (result < 0) throw new Error(REFUSED[result]);
    },
    /** The most bitcoin all the cash buys at `price` (default: the last price), after fees. */
    maxBuy: (price) => engine.maxBuy(Number(price ?? NaN)),
    log,
  });
}

// --- The pass ----------------------------------------------------------------------

/**
 * Runs one pass of a custom strategy, once, in this realm. `module` is the
 * compiled engine, `data` a month's bars, `params` the run (its `pass` says
 * which of the two), and `report` receives { running } when the strategy
 * starts, then { result } or { error }.
 */
export async function runPass({ module, data, params, code }, report) {
  let hooks = null;
  let fault = null; // an error to report as it is, not as the engine words it
  let inside = false;

  // Calls into the module. If one is ever cut short (a strategy can run out
  // of stack inside it), the module's state can't be trusted after that.
  const INTERRUPTED = "the strategy ran out of stack in the middle of a call to the engine; check for recursion that never ends";
  const enter = (fn) => (...args) => {
    if (inside) throw new Error(INTERRUPTED);
    inside = true;
    const result = fn(...args);
    inside = false;
    return result;
  };

  // Each callback returns 0, or the length of an error message it wrote to
  // the module's input buffer.
  const attempt = (action) => {
    let message;
    try {
      action();
      if (!inside) return 0;
      message = INTERRUPTED;
    } catch (err) {
      message = describe(err) || "threw an error";
    }
    return write(encoder.encode(message));
  };
  const call = (hook, ...args) => attempt(() => hook?.(...args, ctx));
  const imports = {
    on_start: () =>
      attempt(() => {
        let made;
        try {
          made = factory();
        } catch (err) {
          fault = new StrategyError(describe(err));
          fault.line = errorLine(err);
          throw fault;
        }
        // Read each callback once, so it can't change between reads.
        hooks = {};
        for (const name of HOOKS) {
          const hook = made?.[name];
          if (typeof hook === "function") hooks[name] = hook;
        }
        if (!hooks.onBar) {
          fault = new StrategyError("define a function onBar(bar, ctx); it's called after every one-minute bar");
          throw fault;
        }
        const { setup } = hooks;
        setup?.(ctx);
      }),
    on_bar: (time, open, high, low, close, volume) => call(hooks.onBar, { time, open, high, low, close, volume }),
    on_fill: (id, time, side, price, qty, fee, liquidity) =>
      call(hooks.onFill, { id, time, side: side === SIDE.buy ? "buy" : "sell", price, qty, fee, maker: liquidity === 0 }),
    on_order(id, time, update, reason, remaining) {
      const status = UPDATES[update];
      const reasons = status === "rejected" ? REJECT_REASONS : status === "cancelled" ? CANCEL_REASONS : [];
      return call(hooks.onOrder, { id, time, status, reason: reasons[reason], remaining });
    },
    on_finish: () => call(hooks.onFinish),
  };

  const { x, write, readOutput, loadBars } = await createInstance(module, imports);
  loadBars(data, params.month);

  // Everything from here to the last report happens in one go, so code the
  // strategy left waiting on a promise can't run before the result is sent.
  const writeLog = enter((bytes) => x.tape_log(write(bytes)));
  const log = (...args) => writeLog(encoder.encode(args.map(formatArg).join(" ")));
  const ctx = createContext(
    {
      now: enter(x.tape_now),
      cash: enter(x.tape_cash),
      position: enter(x.tape_position),
      equity: enter(x.tape_equity),
      price: enter(x.tape_price),
      openOrders: enter(x.tape_open_orders),
      maxBuy: enter(x.tape_max_buy),
      submit: enter(x.tape_submit),
      cancel: enter(x.tape_cancel),
    },
    log,
  );

  lockdown(log);
  const factory = compile(code);
  report({ running: true });
  const length = write(encoder.encode(JSON.stringify(params)));
  const started = clock();
  let result;
  try {
    result = JSON.parse(readOutput(x.tape_run(length)));
  } catch (err) {
    throw inside ? new StrategyError(INTERRUPTED) : err;
  }
  if (fault) throw fault;
  if (result.error) {
    // A strategy that threw aborts the backtest; say so in its terms.
    const aborted = /^strategy aborted at (\S+): (.*) \(in (\w+)\)$/s.exec(result.error);
    if (!aborted) throw new Error(result.error);
    const [, when, message, hook] = aborted;
    const error = new StrategyError(`${message}, in ${hook} at ${when}`);
    const line = /\(line (\d+)\)$/.exec(message);
    if (line) error.line = Number(line[1]);
    throw error;
  }
  report({ result: { ...result, elapsedMs: clock() - started } });
}
