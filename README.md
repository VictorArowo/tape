# tape

**How much should you trust a backtest?**

A backtest replays history to see how a trading strategy would have done. Most of them flatter the
strategy. tape runs the backtest and then tells you how far to believe it.

```
$ tape run sma-cross --from 2024-01 --to 2024-12 --fast 1440 --slow 10080 --trials 20

                                   naive         realistic
return                           +90.67%           +75.81%
buy & hold return               +120.62%          +120.38%
sharpe (daily)                      1.88              1.66

How far to trust this
  execution           +90.67% becomes +75.81% once fees, slippage and volume limits apply
  sharpe ratio        1.66, but anywhere from -0.25 to 3.57 fits 366 daily returns
  beyond holding      +16.33% a year (-27.45% to +60.12%), on top of 0.51x the asset's own moves
  luck                the best of 20 tries averages a Sharpe ratio of 1.90 with no edge at all
  verdict             Not yet: its lead over holding the asset could be chance; the best of 20 tries
                      could look this good by luck
```

A 76% return is usually where the story ends. Here it's where the questions start.

[**Try it in your browser**](https://tape.victorarowo.com), with your own strategy if you like. No
install.

## The three questions it answers

**1. Could those trades have happened?** Strategies only see events up to the current moment. An
order that arrives after a bar has opened can't have that bar's open. Fees, slippage, partial fills
and volume limits apply, and quoting a limit at the last price doesn't dodge the spread. Money is
counted in integers, so it always adds up.

**2. Is it just luck?** Try enough ideas and one will look brilliant. tape measures how good the
best of your tries would look with no edge at all, how wide the uncertainty is, and whether anything
is left once you subtract simply holding the asset. The maths is in
[docs/statistics.md](docs/statistics.md).

**3. Can anyone else get the same answer?** Every run has an ID covering its data, settings,
strategy and engine version. `tape replay` runs it again and requires an identical result, down to
the last fill. If anything differs, it names the first thing that did. See
[docs/reproducibility.md](docs/reproducibility.md).

```sh
tape run sma-cross --from 2024-01 --model realistic --manifest run.json
tape replay run.json
```

## First experiment: can an AI find an edge?

AI agents proposed, wrote and tested 200 strategies on two years of bitcoin prices, inside a sandbox
and with tape as referee. Then every strategy got one run on three months the model couldn't have
seen.

**No edge beyond owning bitcoin was detected.** The best strategy had a Sharpe ratio of 2.14 in
training. With no edge at all, the best of these strategies averages 1.61, and does at least as well
as 2.14 about 11% of the time. That isn't proof that no edge exists: three months is far too short to
settle it, and the results say so.

Every strategy, return and statistic is in [results/lab/full-1](results/lab/full-1), and
`./results/lab/regenerate.sh` recomputes them.

An audit in December 2026 found that the first published version of this result overstated its case.
It claimed luck alone would reach 4.54, about twice the right figure. The conclusion survived; the
number and its label didn't. [docs/roadmap.md](docs/roadmap.md) lists what the audit found and what
changed.

## Get started

You need [Rust](https://rustup.rs). Data comes from Binance's public archive, no account needed.

```sh
cargo run --release -p tape-cli -- data fetch BTCUSDT --from 2024-01
cargo run --release -p tape-cli -- run sma-cross --from 2024-01 --fast 30 --slow 120
```

That moving-average crossover makes +12.4% with the assumptions most quick backtests use, and loses
35.2% with realistic ones.

To test your own strategy, implement the `Strategy` trait in Rust, compile one to WebAssembly (start
from [guests/sma-cross](guests/sma-cross)), or write one in JavaScript on the site.

```sh
module=$(./guests/build.sh sma-cross)
cargo run --release -p tape-cli -- run wasm --from 2024-01 --module "$module"
```

## What it can't tell you

- **What will happen next.** "So far, yes" means the past result is hard to explain away. Nothing
  more.
- **How many things you tried.** Tell it with `--trials`. If you understate it, the verdict is too
  kind.
- **Fine detail inside a bar.** Bars don't record it, so tape assumes the less flattering order of
  events. Use trade data when that matters.
- **Market impact, queue position, funding and borrowing costs.** They aren't modelled yet. Shorts
  must be fully covered by equity.
- **Portfolios, from the command line.** The engine handles several instruments. The CLI runs one.

## The sandbox

Strategies nobody has reviewed, such as ones an AI just wrote, can run safely. A WebAssembly module
can only call the functions tape provides: no clock, randomness, files or network. Compute, memory
and orders are capped, and results are bit-identical to native code.

In the browser, each backtest of a custom strategy runs in its own fresh Web Worker, so nothing it
saw in one can reach another. Before the code runs, the worker removes the clock, the network and
everything else that isn't part of the JavaScript language, seeds `Math.random`, and freezes the
built-ins so the engine's memory, which holds later bars, is out of reach. If a browser won't allow
that, the strategy isn't run. `web/test.mjs` runs strategies that try to cheat and checks that they
fail. This keeps backtests honest; it isn't a security boundary against browser bugs.

## Using the statistics elsewhere

`tape-stats` works on plain lists of returns and depends on nothing else here.
[Kestrel](https://github.com/VictorArowo/kestrel), which helps you decide whether a trading idea is
worth pursuing, uses it for its verdicts.

```toml
tape-stats = { git = "https://github.com/VictorArowo/tape", rev = "<commit>" }
```

## Layout

```
crates/
  tape-core        fixed-point numbers, timestamps, market events, orders
  tape-data        Binance data: checked downloads, Parquet storage, provenance
  tape-engine      event loop, simulated exchange, portfolio accounting
  tape-stats       uncertainty, luck across many tries, tests against a benchmark
  tape-metrics     returns, Sharpe, Sortino, drawdowns from an equity curve
  tape-strategies  reference strategies
  tape-guest       SDK for strategies compiled to WebAssembly
  tape-wasm        the sandbox that runs them
  tape-lab         the AI experiment: propose, write, backtest, critique, final test
  tape-web         the engine compiled to WebAssembly for the browser
  tape-cli         the `tape` command
guests/            strategies compiled for the sandbox
web/               the browser engine's JavaScript and its tests
site/              tape.victorarowo.com
results/           published experiments
```

## Development

```sh
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo fmt --all
./web/build.sh && node web/test.mjs
```

Research and education only. Nothing here is investment advice. MIT licence.
