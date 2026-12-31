# Audit and roadmap

In December 2026 tape was audited against one question: how much confidence can you place in its
results? Each finding was reproduced by running code before it was fixed.

## What the audit found, and what changed

| Finding | Now |
|---|---|
| An order arriving mid-bar filled at that bar's open, a price from before it existed. With fast signals on slow bars, a random walk appeared to earn 94% a month. | It waits for the next bar. `open_tolerance` (1 second) says how late still counts as the open. |
| With several instruments, equity was measured after the first of several simultaneous prices. A hedged account worth 10,000 showed 7,500 or 12,500 depending on listing order. | Everything at one instant is one step, valued once. |
| A limit order at the last price avoided slippage. | The market has to cross the limit by the slippage. |
| A sale couldn't fund a purchase at the same open. Cash wasn't reserved across instruments. | It can, and it is. Proceeds from later in a bar can't be spent earlier in it. |
| Market orders on trade data ignored trade size. Shorts needed nothing behind them. | Size is limited by each trade when the volume cap is on. Shorts must be covered by equity, and bankruptcy ends the run. |
| Runs with different fees, symbols or data could share a hash. | Every run has an experiment ID covering its inputs, and `tape replay` checks it. |
| The luck threshold for the AI experiment, 4.54, was about twice too high, and "chance the edge is real: <1%" described a different quantity. | A bootstrap that keeps strategies' correlation: 1.61 on average, matched or beaten 11% of the time. |
| Buy-and-hold started the final test in cash while strategies started warmed up. | Both start warmed up. |
| Browser strategies could remember a previous pass, and so the future. | Each pass runs in a fresh, locked-down worker. |
| AI-written code could get round the source check. A sandboxed strategy could exhaust memory. | The check reads tokens, not text. Orders, tables, logs and total compute are capped. |
| Damaged data loaded silently. | It's refused, or reported if it's a gap in the source. |
| CI broke when Rust released a new version. | The version is pinned, and CI also runs on macOS and in the browser build. |

The published single-asset results that use market orders didn't change: the same runs give the same
hashes before and after.

## What's next

1. **Measure how often AI strategy search finds a false edge.** Run the lab on real prices, on
   shuffled prices with no edge, and on prices with an edge planted in them. That turns "the AI found
   nothing" into a measured error rate, and tests whether the critic would recognise a real edge.
2. **A longer, wider final test.** Three months on one asset can only detect an enormous edge. Add
   assets, and keep a forward test running.
3. **Portfolios from the command line,** with fees per instrument and orders sized at the open. That
   also lets Kestrel check its own backtests against tape's.
4. **Walk-forward and parameter-sensitivity runs** in `tape run`, feeding the same verdict and
   counting their own trials.
5. **Better costs:** spread and impact that grow with order size, calibrated on trade data.

Not planned until those are done: order-book simulation, margin and funding, options, live trading.
