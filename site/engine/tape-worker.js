// Runs backtests for createWorkerEngine() in tape-engine.js, off the page.
//
// A built-in strategy's run is { id, base, params }; one worker does many. A
// pass of a custom strategy is { id, custom }, and is the only thing its worker
// ever does: see tape-sandbox.js.
//
// The worker says when the data has loaded and the backtest itself starts,
// so the page can time the backtest alone and stop it if it hangs.

import { createEngine } from "./tape-engine.js";
import { runPass } from "./tape-sandbox.js";

// The realm of a custom strategy loses its globals; keep what's needed here.
const post = self.postMessage.bind(self);
const describe = (err) => ({ name: err?.name, message: err?.message ?? String(err), line: err?.line });

let engine = null;

self.onmessage = async ({ data: { id, base, params, custom } }) => {
  try {
    if (custom) {
      await runPass(custom, (message) => post({ id, ...message }));
      return;
    }
    engine ??= createEngine({ base }).catch((err) => {
      engine = null;
      throw err;
    });
    const ready = await engine;
    await ready.preload(params.month);
    post({ id, running: true });
    post({ id, result: await ready.run(params) });
  } catch (err) {
    post({ id, error: describe(err) });
  }
};
