// tape's backtesting engine, compiled to WebAssembly, for the browser.
//
//   import { createEngine } from "./engine/tape-engine.js";
//   const engine = await createEngine({ base: "./engine/" });
//   const result = await engine.run({ strategy: "sma", fast: 20, slow: 100,
//     month: "2024-01", execution: { latencyMs: 100, feeBps: 10,
//     slippageBps: 2, participationPct: 10, fillOnTouch: false } });
//
// `base` is where tape.wasm and data/ live. Months are fetched on first use
// and cached. A run happens synchronously inside the module; a month takes
// tens of milliseconds.
//
// Custom strategies. createWorkerEngine() also takes `strategy: "custom"` and
// `code`, and runs your JavaScript instead of a built-in strategy:
//
//   const engine = createWorkerEngine({ base: "./engine/" });
//   engine.run({ strategy: "custom", code: `
//     function onBar(bar, ctx) {
//       if (ctx.position === 0) ctx.buy(ctx.maxBuy());
//     }`, month: "2024-01", execution })
//
// The code may define setup(ctx), onBar(bar, ctx), onFill(fill, ctx),
// onOrder(update, ctx) and onFinish(ctx); only onBar is required. A run is
// two backtests, the chosen settings and naive execution, and each gets a
// new worker with everything but the language itself removed, so the code
// can't carry what it saw in one into the other, or read a clock, the
// network or the engine's memory. See tape-sandbox.js, including for what
// `ctx` offers.

const decoder = new TextDecoder();
const encoder = new TextEncoder();

export class StrategyError extends Error {
  constructor(message, line) {
    super(line ? `${message} (line ${line})` : message);
    this.name = "StrategyError";
    this.line = line;
  }
}

// Fetches the engine and each month's bars once, and keeps them.
function createLoader({ base, fetch: fetchImpl, symbol }) {
  const root = new URL(base, globalThis.location?.href ?? "file:///");
  const files = new Map();
  const load = (path, convert) => {
    if (!files.has(path)) {
      const file = (async () => {
        const response = await fetchImpl(new URL(path, root).toString());
        if (!response.ok) throw new Error(`couldn't load ${path}: HTTP ${response.status}`);
        return convert(new Uint8Array(await response.arrayBuffer()));
      })();
      files.set(path, file);
      // A failed download can be tried again.
      file.catch(() => files.delete(path));
    }
    return files.get(path);
  };
  return {
    module: () => load("tape.wasm", (bytes) => WebAssembly.compile(bytes)),
    async month(month) {
      if (!/^\d{4}-\d{2}$/.test(month)) throw new Error(`month should look like 2024-01, got ${month}`);
      return load(`data/${symbol}-${month}.bin`, (bytes) => bytes);
    },
  };
}

/** Starts the compiled engine. `strategy` has the callbacks a custom strategy needs. */
export async function createInstance(module, strategy) {
  const { exports: x } = await WebAssembly.instantiate(module, { strategy });

  // Copies bytes into the module's input buffer. Reads memory.buffer after
  // every call, since the module's memory can grow and move.
  const write = (bytes) => {
    const ptr = x.tape_input(bytes.length);
    new Uint8Array(x.memory.buffer, ptr, bytes.length).set(bytes);
    return bytes.length;
  };
  const readOutput = (len) => decoder.decode(new Uint8Array(x.memory.buffer, x.tape_output(), len).slice());

  const loadBars = (bytes, month) => {
    const count = x.tape_load(write(bytes));
    if (count < 0) {
      // A negative count is minus the length of a JSON error.
      const { error } = JSON.parse(readOutput(-count));
      throw new Error(`couldn't read the data for ${month}: ${error}`);
    }
  };
  return { x, write, readOutput, loadBars };
}

export async function createEngine({ base = "./", fetch = globalThis.fetch, symbol = "btcusdt" } = {}) {
  const files = createLoader({ base, fetch, symbol });
  const unused = () => 0;
  const { x, write, readOutput, loadBars } = await createInstance(await files.module(), {
    on_start: unused,
    on_bar: unused,
    on_fill: unused,
    on_order: unused,
    on_finish: unused,
  });
  let loaded = null;

  async function loadMonth(month) {
    if (loaded === month) return;
    const bytes = await files.month(month);
    if (loaded === month) return;
    loaded = null;
    loadBars(bytes, month);
    loaded = month;
  }

  async function run({ code, ...params }) {
    if (params.strategy === "custom") throw new Error("custom strategies only run in a worker of their own; use createWorkerEngine()");
    await loadMonth(params.month);
    const len = write(encoder.encode(JSON.stringify(params)));
    const started = performance.now();
    const out = readOutput(x.tape_run(len));
    const elapsedMs = performance.now() - started;
    const result = JSON.parse(out);
    if (result.error) throw new Error(result.error);
    return { ...result, elapsedMs };
  }

  return { run, preload: loadMonth };
}

// The engine off the page, so that a slow or stuck strategy can't freeze
// it: a run that takes longer than `timeoutMs` (after its month has loaded)
// is stopped. Built-in strategies share one worker; every pass of a custom
// strategy gets its own, and both are stopped as soon as they're done.
//
//   const engine = createWorkerEngine({ base: "./engine/" });
//   const result = await engine.run(params);
export function createWorkerEngine({ base = "./", timeoutMs = 10_000, fetch = globalThis.fetch.bind(globalThis), Worker = globalThis.Worker, symbol = "btcusdt" } = {}) {
  const workerUrl = new URL("./tape-worker.js", import.meta.url);
  const baseUrl = new URL(base, globalThis.location?.href).href;
  const files = createLoader({ base: baseUrl, fetch, symbol });
  const jobs = new Set(); // everything stop() has to stop
  let shared = null; // the worker for built-in strategies
  let nextId = 0;

  const stopAll = (error) => {
    for (const job of [...jobs]) job.stop(error);
  };

  // Sends `message` to a worker and waits for the result it reports.
  // Stopping a request stops its worker, and anything else that was using it.
  function request(worker, message) {
    const id = ++nextId;
    const job = { worker };
    job.result = new Promise((resolve, reject) => {
      let timer = null;
      const finish = (settle, value) => {
        clearTimeout(timer);
        jobs.delete(job);
        worker.removeEventListener("message", onMessage);
        worker.removeEventListener("error", onError);
        settle(value);
      };
      const onMessage = ({ data }) => {
        if (data.id !== id) return;
        if (data.running) {
          timer = setTimeout(() => {
            job.stop(new StrategyError(`the backtest was stopped after ${timeoutMs / 1000} seconds; check for a loop that never ends`));
          }, timeoutMs);
        } else if (data.error) {
          const { message, name, line } = data.error;
          finish(reject, name === "StrategyError" ? Object.assign(new StrategyError(message), { line }) : new Error(message));
        } else {
          finish(resolve, data.result);
        }
      };
      const onError = (event) => {
        event.preventDefault?.();
        job.stop(new Error(`the engine worker failed: ${event.message ?? "unknown error"}`));
      };
      job.stop = (error) => {
        if (!jobs.has(job)) return;
        worker.terminate();
        if (shared === worker) shared = null;
        finish(reject, error);
        for (const other of [...jobs]) if (other.worker === worker) other.stop(error);
      };
      jobs.add(job);
      worker.addEventListener("message", onMessage);
      worker.addEventListener("error", onError);
      worker.postMessage({ id, ...message });
    });
    return job;
  }

  const startWorker = () => new Worker(workerUrl, { type: "module" });

  async function runCustom({ code, ...params }) {
    // Loading can be stopped too, though there's no worker yet.
    let loading;
    const [module, data] = await new Promise((resolve, reject) => {
      loading = { stop: reject };
      jobs.add(loading);
      Promise.all([files.module(), files.month(params.month)]).then(resolve, reject);
    }).finally(() => jobs.delete(loading));

    const passes = ["chosen", "naive"].map((pass) => request(startWorker(), { custom: { module, data, code, params: { ...params, pass } } }));
    const [chosen, naive] = passes.map((pass) => pass.result);
    // If the chosen pass fails, that's the error to show, not the other's.
    naive.catch(() => {});
    try {
      const a = await chosen;
      const b = await naive;
      return { ...a, ...b, stats: { ...a.stats, ...b.stats }, elapsedMs: Math.max(a.elapsedMs, b.elapsedMs) };
    } finally {
      for (const pass of passes) {
        pass.stop(new Error("stopped"));
        pass.worker.terminate();
      }
    }
  }

  return {
    run: (params) => (params.strategy === "custom" ? runCustom(params) : request((shared ??= startWorker()), { base: baseUrl, params }).result),
    stop: () => stopAll(new Error("stopped")),
  };
}
