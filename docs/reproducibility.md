# Reproducing a result

A backtest is only evidence if someone else can get the same answer. `tape run` can write down
everything a result depends on, and `tape replay` runs it again and checks it.

```sh
tape run sma-cross --from 2024-01 --to 2024-03 --model realistic --manifest runs/cross.json
tape replay runs/cross.json
```

With `--model both`, the default, there is one manifest per model: `cross.naive.json` and
`cross.realistic.json`.

## What a manifest pins

| Section | Contents |
|---|---|
| `engine` | tape's version, git commit, whether there were uncommitted changes, SHA-256 of `Cargo.lock`, compiler version |
| `data` | for each file: symbol, interval, month, source URL, SHA-256 of the downloaded archive, SHA-256 of the decoded rows, row count |
| `instruments` | symbol, tick size, lot size |
| `config` | starting cash, fees, slippage, latency and every other engine setting |
| `strategy` | name and parameters, or the WebAssembly module's SHA-256, path and sandbox limits |
| `window` | first and last month, first and last bar |
| `expected` | run hash, final equity, order and fill counts, headline statistics |

The **experiment ID** is the SHA-256 of everything except `expected`, written as JSON with sorted
keys and no spaces. `tape run` always prints it. You can reformat a manifest without changing its
ID. If you edit it, replay refuses it.

The ID includes the engine's commit and the module's path as it was given. The same strategy run by
two versions of tape is two experiments, which may or may not have the same run hash.

Engine details are recorded when tape is built. Outside a git checkout the commit is `null`, and
replay says so.

The run's orders, fills and equity go in a compressed file beside the manifest
(`cross.outputs.jsonl.zst`, 100 to 200 KB per month of one-minute bars). Replay needs it only to show
where two runs differ, so you can delete it.

## What replay does

1. Checks that the manifest matches its ID.
2. Refuses if the module or any data file isn't the recorded one. Data is compared by its decoded
   rows, so a Parquet file rewritten by another library version is fine and one changed digit is not.
   If the module has moved, use `--module`.
3. Warns if the engine commit, `Cargo.lock` or compiler is different. That isn't an error: checking
   that a new version still gives an old result is a good use of replay.
4. Runs the experiment. The run hash must match exactly, and the statistics to within one part in a
   billion.

If the hash is different, replay names the first order, fill or equity point that changed:

```
Error: the replay came out differently
  recorded  run hash 1192fdb7bc1801e1, final equity 555.31611706
  replayed  run hash 56390e03c566e9df, final equity 544.01400626
first difference: order 3 at 2024-01-01T03:06:00Z
  recorded  … qty "0.23347" … submitted_at 1704078360000000000
  replayed  … qty "0.23346" … submitted_at 1704078300000000000
then: equity point 186 at 2024-01-01T03:06:00Z
then: fill 3 at 2024-01-01T03:07:00Z
```

## What it proves

A successful replay shows that this engine, given this data, strategy and settings, produces this
result, and that nothing outside the manifest affected it.

It doesn't show:

- **That the result is meaningful.** An overfitted strategy replays perfectly.
- **That the engine is right.** A bug replays too.
- **That the data is true.** The hashes show that it is the same data, and that it matched Binance's
  published checksum when it was downloaded.
- **That the manifest is honest.** Anyone can write a new one with a valid ID. The run hash is 64 bits and
  meant to catch accidents, not forgery.
- **How many other things were tried.** A manifest describes one run, not the search that led to it.

## Data

`tape data fetch` checks each archive against Binance's checksum, including one that is already on
disk, before converting it. Conversion and every later load reject duplicate or conflicting bars,
prices that aren't positive, inconsistent bars, empty files, and data for another symbol, interval or
month.

Gaps and shortened bars are reported, not rejected, because some are real. Binance stopped trading
for 80 minutes on 24 March 2023, and the data shows it:

```
$ tape data info data/binance/spot/klines/BTCUSDT/1m/BTCUSDT-1m-2023-03.parquet
  note     80 bars missing between 2023-03-24T12:39:41.647Z and 2023-03-24T14:00:00Z
  note     irregular bar from 2023-03-24T12:39:00Z to 2023-03-24T12:39:41.647Z (41.647 s)
```

Files stored by older versions still work. They have no archive hash, so their manifests say `null`
there. `tape data fetch --refresh` converts them again and records it. The hash of their rows doesn't
change.

## Sandboxed strategies

Build modules with `./guests/build.sh <name>`. It uses the committed lockfile and removes local paths
from the module. Two checkouts in different directories still produce different bytes, because Cargo
names crates after their location. Keep the module itself with the manifest, not only its source.

## Golden hashes

`crates/tape-cli/tests/golden.json` holds the run hashes for a small committed fixture. CI checks them
on Linux and macOS, runs the same strategy in the sandbox, and compares the browser build with the
native engine. After an intentional change to the engine's rules:

```sh
TAPE_UPDATE_GOLDEN=1 cargo test --locked -p tape-cli --test golden
```
