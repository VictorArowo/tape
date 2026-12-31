#!/bin/sh
# Re-scores the published experiment from its saved strategies, in place, and
# updates the site's copy. No model calls; a few minutes in total.
#
#   ./results/lab/regenerate.sh [run]      (default: full-1)
#
# Needs BTCUSDT one-minute bars for the training, warm-up and test months in
# data/, or wherever TAPE_DATA_DIR points. Set WORKERS to use more threads.
set -eu
cd "$(dirname "$0")/../.."
run="results/lab/${1:-full-1}"

cargo run --release --locked -p tape-cli -- \
  lab evaluate --run "$run" --out "$run" --workers "${WORKERS:-4}"
cp "$run/experiment.json" site/data/results/experiment.json
