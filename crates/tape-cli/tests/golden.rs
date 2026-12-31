//! Reproducibility, end to end, through the real `tape` program on a small
//! committed fixture: the first ten hours of BTC/USDT in January 2024.
//!
//! `golden.json` holds the expected run hashes. They are the same on every
//! platform, and change only when the engine's rules or the reference
//! strategies do. After such a change, on purpose:
//!
//! ```sh
//! TAPE_UPDATE_GOLDEN=1 cargo test --locked -p tape-cli --test golden
//! ```
//!
//! and commit the new file with the change that caused it. Everything else
//! here compares runs with each other, so it needs no updating.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

use serde_json::Value;
use tape_core::{Bar, InstrumentId, Qty};
use tape_data::Fetcher;
use tape_data::binance::{ArchiveFile, KlineReader};
use tape_data::store::{self, Origin};
use tempfile::TempDir;

const HERE: &str = env!("CARGO_MANIFEST_DIR");
const CROSSOVER: [&str; 5] = ["sma-cross", "--fast", "5", "--slow", "20"];

/// A data directory holding the fixture, with `edit` applied to its bars.
fn data_dir(edit: impl FnOnce(&mut Vec<Bar>)) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let archive = ArchiveFile::from_stem("BTCUSDT-1m-2024-01").unwrap();
    let csv = Path::new(HERE).join("tests/fixtures/BTCUSDT-1m-2024-01.csv");
    let mut bars: Vec<Bar> = KlineReader::new(File::open(csv).unwrap(), InstrumentId(0), "fixture")
        .collect::<Result<_, _>>()
        .unwrap();
    edit(&mut bars);
    let origin = Origin {
        interval: Some("1m".into()),
        ..Origin::new("BTCUSDT")
    };
    let path = Fetcher::new(dir.path()).parquet_path(&archive);
    store::write_bars(&path, &origin, bars.into_iter().map(Ok)).unwrap();
    dir
}

fn tape(data: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tape"))
        .arg("--data-dir")
        .arg(data.path())
        .args(args)
        .output()
        .unwrap()
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Runs under both models and returns where the manifests are.
fn record(data: &TempDir, name: &str, strategy: &[&str]) -> [PathBuf; 2] {
    let base = data.path().join(format!("{name}.json"));
    let mut args = vec!["run"];
    args.extend(strategy);
    args.extend(["--from", "2024-01", "--manifest", base.to_str().unwrap()]);
    let output = tape(data, &args);
    assert!(output.status.success(), "{}", text(&output));
    let paths = ["naive", "realistic"].map(|m| base.with_extension(format!("{m}.json")));
    for path in &paths {
        let id = read(path)["experiment_id"].as_str().unwrap().to_owned();
        assert!(text(&output).contains(&id), "the run prints its ID");
    }
    paths
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

fn run_hash(path: &Path) -> String {
    read(path)["expected"]["run_hash"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn replay(data: &TempDir, manifest: &Path) -> Output {
    tape(data, &["replay", manifest.to_str().unwrap()])
}

fn assert_refused(output: &Output, reason: &str) {
    let text = text(output);
    assert!(!output.status.success(), "should be refused:\n{text}");
    assert!(text.contains(reason), "expected {reason:?} in:\n{text}");
}

fn sma_cross_module() -> &'static Path {
    static MODULE: OnceLock<PathBuf> = OnceLock::new();
    MODULE.get_or_init(|| {
        let script = Path::new(HERE).join("../../guests/build.sh");
        let output = Command::new(script)
            .arg("sma-cross")
            .env("CARGO", env!("CARGO"))
            .stderr(Stdio::inherit())
            .output()
            .unwrap();
        assert!(output.status.success(), "building the guest failed");
        String::from_utf8(output.stdout).unwrap().trim().into()
    })
}

#[test]
fn results_match_the_golden_hashes() {
    let data = data_dir(|_| {});
    let mut found = BTreeMap::new();
    for (name, strategy) in [
        ("sma-cross", &CROSSOVER[..]),
        ("buy-and-hold", &["buy-and-hold"]),
    ] {
        let [naive, realistic] = record(&data, name, strategy);
        let rows = &read(&naive)["data"][0]["rows_sha256"];
        found.insert("fixture rows sha256".into(), rows.as_str().unwrap().into());
        found.insert(format!("{name} naive"), run_hash(&naive));
        found.insert(format!("{name} realistic"), run_hash(&realistic));
    }

    let path = Path::new(HERE).join("tests/golden.json");
    if std::env::var_os("TAPE_UPDATE_GOLDEN").is_some() {
        let text = serde_json::to_string_pretty(&found).unwrap();
        fs::write(&path, text + "\n").unwrap();
        return;
    }
    let golden: BTreeMap<String, String> =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        found, golden,
        "results changed (left: now, right: golden.json). If that was the point, run\n  \
         TAPE_UPDATE_GOLDEN=1 cargo test --locked -p tape-cli --test golden\n"
    );
}

#[test]
fn a_sandboxed_run_matches_the_native_one_and_replays() {
    let data = data_dir(|_| {});
    let module = data.path().join("cross.wasm");
    fs::copy(sma_cross_module(), &module).unwrap();
    let native = record(&data, "native", &CROSSOVER);
    let wasm = record(
        &data,
        "wasm",
        &["wasm", "--module", module.to_str().unwrap()],
    );
    for (native, wasm) in native.iter().zip(&wasm) {
        assert_eq!(run_hash(native), run_hash(wasm));
        assert_ne!(read(native)["experiment_id"], read(wasm)["experiment_id"]);
        let output = replay(&data, wasm);
        assert!(output.status.success(), "{}", text(&output));
    }

    // A module that has changed, even harmlessly, isn't the recorded one.
    let mut bytes = fs::read(&module).unwrap();
    bytes.extend([0, 2, 1, b'x']); // an empty custom section
    fs::write(&module, bytes).unwrap();
    assert_refused(&replay(&data, &wasm[0]), "is a different module");
    fs::remove_file(&module).unwrap();
    assert_refused(&replay(&data, &wasm[0]), "--module");
}

#[test]
fn a_replay_reproduces_the_run() {
    let data = data_dir(|_| {});
    for manifest in record(&data, "run", &CROSSOVER) {
        let output = replay(&data, &manifest);
        assert!(output.status.success(), "{}", text(&output));
        assert!(text(&output).contains("reproduced"), "{}", text(&output));
    }
    // The same inputs always make the same experiment.
    let again = data_dir(|_| {});
    let ids = [&data, &again].map(|data| {
        let [naive, _] = record(data, "same", &CROSSOVER);
        read(&naive)["experiment_id"].clone()
    });
    assert_eq!(ids[0], ids[1]);
}

#[test]
fn different_data_is_refused() {
    let original = data_dir(|_| {});
    let [_, manifest] = record(&original, "run", &CROSSOVER);
    // The smallest possible change: one unit of volume in one bar.
    let changed = data_dir(|bars| bars[300].volume += Qty::from_raw(1));
    assert_refused(&replay(&changed, &manifest), "holds different data");
}

#[test]
fn an_edited_manifest_is_refused() {
    let data = data_dir(|_| {});
    let [_, path] = record(&data, "run", &CROSSOVER);
    let mut manifest = read(&path);

    // Reformatting is fine.
    fs::write(&path, manifest.to_string()).unwrap();
    assert!(replay(&data, &path).status.success());

    manifest["config"]["execution"]["fees"]["taker_ppm"] = 0.into();
    fs::write(&path, manifest.to_string()).unwrap();
    assert_refused(&replay(&data, &path), "has been edited");
}

#[test]
fn a_different_result_is_traced_to_the_first_difference() {
    let data = data_dir(|_| {});
    let [_, path] = record(&data, "run", &CROSSOVER);
    let [_, other] = record(
        &data,
        "other",
        &["sma-cross", "--fast", "6", "--slow", "20"],
    );
    // Claim the other run's outcome for this experiment.
    let mut manifest = read(&path);
    manifest["expected"] = read(&other)["expected"].clone();
    fs::write(&path, manifest.to_string()).unwrap();

    let output = replay(&data, &path);
    assert_refused(&output, "the replay came out differently");
    assert_refused(&output, "first difference: order ");

    // Without the recorded outputs the hash still tells them apart.
    let outputs = manifest["expected"]["outputs"]["file"].as_str().unwrap();
    fs::remove_file(data.path().join(outputs)).unwrap();
    assert_refused(&replay(&data, &path), "first difference can't be shown");
}
