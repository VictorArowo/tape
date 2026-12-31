//! Experiment manifests: everything a backtest's result depends on, in one
//! file that `tape replay` can run again.
//!
//! The experiment ID is the SHA-256 of the manifest's canonical JSON (keys
//! sorted, no spaces) without the ID itself and without `expected`, the part
//! that describes the outcome. Same ID, same experiment; the file can be
//! reformatted without changing it, but not edited.
//!
//! Beside each manifest goes a compressed list of the run's orders, fills
//! and equity points. The run hash alone can say that a replay differed;
//! these let it say where.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tape_core::{Instrument, InstrumentId, MarketEvent, Money, Timestamp};
use tape_data::BarDataset;
use tape_engine::{Backtest, BacktestConfig, BacktestResult};
use tape_metrics::Metrics;
use tape_strategies::{BuyAndHold, SmaCross};
use tape_wasm::{Limits, Sandbox};

/// Bump when a field changes meaning.
pub const FORMAT: u32 = 1;

pub fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// JSON with one spelling: keys sorted, no spaces.
pub fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> = map.iter().collect();
            let fields: Vec<String> = sorted
                .into_iter()
                .map(|(key, value)| format!("{}:{}", Value::from(key.as_str()), canonical(value)))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(canonical).collect();
            format!("[{}]", items.join(","))
        }
        scalar => scalar.to_string(),
    }
}

/// The program that produced a result. `None` means it couldn't be told
/// when tape was built, for example outside a git checkout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineInfo {
    pub version: String,
    pub git_commit: Option<String>,
    /// Whether the source had changes that aren't in `git_commit`.
    pub git_dirty: Option<bool>,
    pub cargo_lock_sha256: Option<String>,
    pub rustc: Option<String>,
}

impl EngineInfo {
    /// This build of tape; see `build.rs`.
    pub fn current() -> Self {
        let known = |value: &str| (!value.is_empty()).then(|| value.to_owned());
        Self {
            version: env!("CARGO_PKG_VERSION").into(),
            git_commit: known(env!("TAPE_GIT_COMMIT")),
            git_dirty: known(env!("TAPE_GIT_DIRTY")).map(|dirty| dirty == "true"),
            cargo_lock_sha256: known(env!("TAPE_CARGO_LOCK_SHA256")),
            rustc: known(env!("TAPE_RUSTC")),
        }
    }
}

/// One file of market data, identified by its contents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataFile {
    pub symbol: String,
    pub interval: String,
    /// `2024-01`.
    pub period: String,
    pub source_url: String,
    /// `None` if the file was stored before tape recorded this.
    pub archive_sha256: Option<String>,
    pub rows_sha256: String,
    pub rows: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StrategySpec {
    Builtin {
        name: String,
        params: BTreeMap<String, usize>,
    },
    Wasm {
        module_sha256: String,
        /// Where the module was; replay looks here first.
        path: PathBuf,
        limits: Limits,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub from: String,
    pub to: String,
    pub first_event: String,
    pub last_event: String,
}

/// Everything a result depends on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Experiment {
    pub format: u32,
    pub engine: EngineInfo,
    pub data: Vec<DataFile>,
    pub instruments: Vec<Instrument>,
    pub config: BacktestConfig,
    pub strategy: StrategySpec,
    pub window: Window,
}

/// The headline statistics. They describe the run and are floating point,
/// so replay compares them within a tolerance.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Headline {
    pub total_return: f64,
    pub annualized_return: Option<f64>,
    pub sharpe: Option<f64>,
    pub sortino: Option<f64>,
    pub max_drawdown: f64,
}

impl Headline {
    pub fn new(metrics: &Metrics) -> Self {
        Self {
            total_return: metrics.total_return,
            annualized_return: metrics.annualized_return,
            sharpe: metrics.sharpe,
            sortino: metrics.sortino,
            max_drawdown: metrics.max_drawdown,
        }
    }
}

/// The run's orders, fills and equity points, in a file beside the manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputsRef {
    pub file: String,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Expected {
    pub run_hash: String,
    pub final_equity: Money,
    pub orders: usize,
    pub fills: usize,
    pub equity_points: usize,
    pub metrics: Option<Headline>,
    pub outputs: Option<OutputsRef>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub experiment_id: String,
    #[serde(flatten)]
    pub experiment: Experiment,
    pub expected: Expected,
}

impl Experiment {
    pub fn id(&self) -> String {
        experiment_id(&serde_json::to_value(self).expect("an experiment serializes"))
    }
}

/// ID of a manifest, or of the experiment inside one, as JSON.
fn experiment_id(manifest: &Value) -> String {
    let mut inputs = manifest.clone();
    if let Some(map) = inputs.as_object_mut() {
        map.remove("experiment_id");
        map.remove("expected");
    }
    sha256(canonical(&inputs).as_bytes())
}

/// Settings in `recorded` that are missing from `understood`.
fn missing_settings(recorded: &Value, understood: &Value, path: &str, out: &mut Vec<String>) {
    let (Value::Object(recorded), Value::Object(understood)) = (recorded, understood) else {
        return;
    };
    for (key, value) in recorded {
        let path = format!("{path}.{key}");
        match understood.get(key) {
            Some(other) => missing_settings(value, other, &path, out),
            None => out.push(path),
        }
    }
}

impl Manifest {
    /// Reads a manifest, and any warnings about it.
    pub fn read(path: &Path) -> Result<(Self, Vec<String>)> {
        let bytes = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
        let raw: Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("{} isn't JSON", path.display()))?;
        let format = raw["format"].as_u64();
        ensure!(
            format == Some(u64::from(FORMAT)) && raw["experiment_id"].is_string(),
            "{} isn't an experiment manifest this version of tape can read (format {FORMAT})",
            path.display()
        );
        let id = experiment_id(&raw);
        ensure!(
            raw["experiment_id"] == id.as_str(),
            "{} has been edited: its contents hash to {id}, not the recorded {}",
            path.display(),
            raw["experiment_id"]
        );
        let manifest: Self = serde_json::from_value(raw.clone())
            .with_context(|| format!("this version of tape can't read {}", path.display()))?;

        // A setting this engine would ignore, or fill in by itself, means
        // the replay isn't quite the recorded experiment.
        let understood = serde_json::to_value(&manifest.experiment)?;
        let mut ignored = Vec::new();
        missing_settings(
            &raw["config"],
            &understood["config"],
            "config",
            &mut ignored,
        );
        ensure!(
            ignored.is_empty(),
            "this engine doesn't have the recorded setting {}",
            ignored.join(", ")
        );
        let mut assumed = Vec::new();
        missing_settings(
            &understood["config"],
            &raw["config"],
            "config",
            &mut assumed,
        );
        let warnings = assumed
            .iter()
            .map(|name| format!("{name} wasn't recorded; using this engine's default"))
            .collect();
        Ok((manifest, warnings))
    }

    /// Writes the manifest, and the run's outputs beside it.
    pub fn write(
        path: &Path,
        experiment: &Experiment,
        result: &BacktestResult,
        metrics: Option<&Metrics>,
    ) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let outputs_path = path.with_extension("outputs.jsonl.zst");
        let sha256 = Outputs::new(result)?.write(&outputs_path)?;
        let file = outputs_path.file_name().context("no file name")?;
        let manifest = Self {
            experiment_id: experiment.id(),
            experiment: experiment.clone(),
            expected: Expected {
                run_hash: result.run_hash.clone(),
                final_equity: result.final_equity,
                orders: result.orders.len(),
                fills: result.fills.len(),
                equity_points: result.equity.len(),
                metrics: metrics.map(Headline::new),
                outputs: Some(OutputsRef {
                    file: file.to_string_lossy().into_owned(),
                    sha256,
                }),
            },
        };
        let mut text = serde_json::to_string_pretty(&manifest)?;
        text.push('\n');
        fs::write(path, text).with_context(|| format!("failed to write {}", path.display()))
    }
}

/// Describes a dataset by its contents.
pub fn describe_data(dataset: &BarDataset) -> Vec<DataFile> {
    dataset
        .files
        .iter()
        .map(|file| DataFile {
            symbol: file.archive.symbol.clone(),
            interval: file.archive.interval().unwrap_or_default().to_owned(),
            period: file.archive.period.suffix(),
            source_url: file.archive.url(),
            archive_sha256: file.scan.info.archive_sha256.clone(),
            rows_sha256: file.scan.rows_sha256.clone(),
            rows: file.scan.info.rows,
        })
        .collect()
}

pub fn describe_window(dataset: &BarDataset) -> Result<Window> {
    let (first, last) = dataset.span().context("no bars in the selected period")?;
    let period = |file: Option<&tape_data::dataset::DatasetFile>| {
        file.map(|f| f.archive.period.suffix()).unwrap_or_default()
    };
    Ok(Window {
        from: period(dataset.files.first()),
        to: period(dataset.files.last()),
        first_event: first.to_string(),
        last_event: last.to_string(),
    })
}

/// Runs an experiment. `tape run` and `tape replay` both come through here,
/// so a replay can't take a different path from the run it repeats.
pub fn execute(
    experiment: &Experiment,
    dataset: &BarDataset,
    module: Option<&[u8]>,
) -> Result<BacktestResult> {
    let [instrument] = &experiment.instruments[..] else {
        bail!(
            "expected one instrument, found {}",
            experiment.instruments.len()
        );
    };
    let id = instrument.id;
    let mut strategy = build(&experiment.strategy, id, module)?;
    let events = dataset.bars(id)?.map(|bar| bar.map(MarketEvent::Bar));
    Ok(
        Backtest::new(experiment.config.clone(), [instrument.clone()])
            .run(strategy.as_mut(), events)?,
    )
}

fn build(
    spec: &StrategySpec,
    id: InstrumentId,
    module: Option<&[u8]>,
) -> Result<Box<dyn tape_engine::Strategy>> {
    Ok(match spec {
        StrategySpec::Builtin { name, params } => {
            let param = |key: &str| {
                params
                    .get(key)
                    .copied()
                    .with_context(|| format!("{name} needs the parameter {key}"))
            };
            match name.as_str() {
                "buy-and-hold" => Box::new(BuyAndHold::new(id)),
                "sma-cross" => {
                    let (fast, slow) = (param("fast")?, param("slow")?);
                    ensure!(
                        0 < fast && fast < slow,
                        "sma-cross needs 0 < fast < slow, got {fast} and {slow}"
                    );
                    Box::new(SmaCross::new(id, fast, slow))
                }
                other => bail!("this version of tape has no strategy named {other:?}"),
            }
        }
        StrategySpec::Wasm {
            module_sha256,
            limits,
            path,
        } => {
            let module = module.context("a sandboxed strategy needs its module")?;
            let actual = sha256(module);
            ensure!(
                actual == *module_sha256,
                "the module has changed: {actual}, expected {module_sha256}"
            );
            let strategy = Sandbox::new(limits.clone())
                .load(module)
                .with_context(|| format!("failed to load {}", path.display()))?;
            Box::new(strategy)
        }
    })
}

/// A run's orders, fills and equity points.
///
/// Stored as zstd-compressed JSON lines: counts, then orders, fills and
/// equity points. Equity is stored as differences from the point before,
/// which compress far better than absolute values.
#[derive(Clone, Debug, PartialEq)]
pub struct Outputs {
    orders: Vec<Value>,
    fills: Vec<Value>,
    /// Nanoseconds and raw money.
    equity: Vec<(i64, i64)>,
}

/// One place where two runs differ.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    pub what: String,
    pub at: Timestamp,
    pub recorded: String,
    pub replayed: String,
}

impl Outputs {
    pub fn new(result: &BacktestResult) -> Result<Self> {
        let values = |items: Value| match items {
            Value::Array(items) => items,
            _ => Vec::new(),
        };
        Ok(Self {
            orders: values(serde_json::to_value(&result.orders)?),
            fills: values(serde_json::to_value(&result.fills)?),
            equity: result
                .equity
                .iter()
                .map(|point| (point.ts.as_nanos(), point.equity.raw()))
                .collect(),
        })
    }

    /// Writes the file and returns its SHA-256.
    fn write(&self, path: &Path) -> Result<String> {
        let mut text = format!(
            "{}\n",
            serde_json::json!({
                "orders": self.orders.len(),
                "fills": self.fills.len(),
                "equity": self.equity.len(),
            })
        );
        for value in self.orders.iter().chain(&self.fills) {
            text.push_str(&canonical(value));
            text.push('\n');
        }
        let mut last = (0, 0);
        for point in &self.equity {
            text.push_str(&format!("[{},{}]\n", point.0 - last.0, point.1 - last.1));
            last = *point;
        }
        let bytes = zstd::encode_all(text.as_bytes(), 9)?;
        fs::write(path, &bytes).with_context(|| format!("failed to write {}", path.display()))?;
        Ok(sha256(&bytes))
    }

    pub fn read(path: &Path, expected_sha256: &str) -> Result<Self> {
        let bytes = fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
        ensure!(
            sha256(&bytes) == expected_sha256,
            "{} isn't the file the manifest was written with",
            path.display()
        );
        let text = String::from_utf8(zstd::decode_all(&bytes[..])?)?;
        let mut lines = text.lines();
        let counts: Value = serde_json::from_str(lines.next().context("empty outputs file")?)?;
        let count = |key: &str| counts[key].as_u64().unwrap_or(0) as usize;
        let mut values = |n: usize| -> Result<Vec<Value>> {
            lines
                .by_ref()
                .take(n)
                .map(|line| Ok(serde_json::from_str(line)?))
                .collect()
        };
        let orders = values(count("orders"))?;
        let fills = values(count("fills"))?;
        let mut last = (0, 0);
        let equity = lines
            .map(|line| {
                let (ts, value): (i64, i64) = serde_json::from_str(line)?;
                last = (last.0 + ts, last.1 + value);
                Ok(last)
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            orders,
            fills,
            equity,
        })
    }

    /// The first order, fill and equity point that differ, earliest first.
    /// The earliest is usually the cause and the others its consequences.
    pub fn differences(&self, replayed: &Self) -> Vec<Difference> {
        let first = |what: &str, ts_key: &str, a: &[Value], b: &[Value]| {
            let i = (0..a.len().max(b.len())).find(|i| a.get(*i) != b.get(*i))?;
            let (a, b) = (a.get(i), b.get(i));
            let ts = a.or(b)?[ts_key].as_i64().unwrap_or(0);
            let (recorded, replayed) = describe_difference(a, b);
            Some(Difference {
                what: format!("{what} {}", i + 1),
                at: Timestamp::from_nanos(ts),
                recorded,
                replayed,
            })
        };
        let equity = || {
            let (a, b) = (&self.equity, &replayed.equity);
            let i = (0..a.len().max(b.len())).find(|i| a.get(*i) != b.get(*i))?;
            let show = |point: Option<&(i64, i64)>| {
                point.map_or("none".to_owned(), |(ts, value)| {
                    format!(
                        "{} at {}",
                        Money::from_raw(*value),
                        Timestamp::from_nanos(*ts)
                    )
                })
            };
            Some(Difference {
                what: format!("equity point {}", i + 1),
                at: Timestamp::from_nanos(a.get(i).or(b.get(i))?.0),
                recorded: show(a.get(i)),
                replayed: show(b.get(i)),
            })
        };
        let mut out: Vec<Difference> = [
            first("order", "submitted_at", &self.orders, &replayed.orders),
            first("fill", "ts", &self.fills, &replayed.fills),
            equity(),
        ]
        .into_iter()
        .flatten()
        .collect();
        out.sort_by_key(|difference| difference.at);
        out
    }
}

/// Shows two records by the fields that differ, or whole if one is missing.
fn describe_difference(a: Option<&Value>, b: Option<&Value>) -> (String, String) {
    if let (Some(Value::Object(a)), Some(Value::Object(b))) = (a, b) {
        let keys: Vec<&String> = a
            .keys()
            .chain(b.keys().filter(|key| !a.contains_key(*key)))
            .filter(|key| a.get(*key) != b.get(*key))
            .collect();
        let show = |map: &serde_json::Map<String, Value>| {
            let fields: Vec<String> = keys
                .iter()
                .map(|key| {
                    let value = map.get(*key).map_or("absent".to_owned(), canonical);
                    format!("{key} {value}")
                })
                .collect();
            fields.join(", ")
        };
        return (show(a), show(b));
    }
    let show = |value: Option<&Value>| value.map_or("none".to_owned(), canonical);
    (show(a), show(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_json_has_one_spelling() {
        let a: Value =
            serde_json::from_str(r#"{"b": [1, {"y": null, "x": "é\n"}], "a": 1.5}"#).unwrap();
        let b: Value = serde_json::from_str(r#"{"a":1.5,"b":[1,{"x":"é\n","y":null}]}"#).unwrap();
        assert_eq!(canonical(&a), canonical(&b));
        assert_eq!(canonical(&a), r#"{"a":1.5,"b":[1,{"x":"é\n","y":null}]}"#);
    }

    #[test]
    fn the_id_covers_inputs_and_not_outcomes() {
        let manifest =
            json!({"config": {"fee": 1}, "expected": {"run_hash": "a"}, "experiment_id": "x"});
        let mut other = manifest.clone();
        other["expected"]["run_hash"] = json!("b");
        assert_eq!(experiment_id(&manifest), experiment_id(&other));
        other["config"]["fee"] = json!(2);
        assert_ne!(experiment_id(&manifest), experiment_id(&other));
    }

    #[test]
    fn settings_only_one_side_knows_are_found() {
        let recorded = json!({"cash": "1", "execution": {"latency": 0, "queue": 3}});
        let understood = json!({"cash": "1", "execution": {"latency": 0}, "new": 1});
        let mut out = Vec::new();
        missing_settings(&recorded, &understood, "config", &mut out);
        assert_eq!(out, ["config.execution.queue"]);
        out.clear();
        missing_settings(&understood, &recorded, "config", &mut out);
        assert_eq!(out, ["config.new"]);
    }

    fn outputs() -> Outputs {
        Outputs {
            orders: vec![json!({"submitted_at": 10, "filled": "1"})],
            fills: vec![
                json!({"ts": 20, "price": "100", "qty": "1"}),
                json!({"ts": 40, "price": "101", "qty": "1"}),
            ],
            equity: vec![(20, 500), (30, 400), (40, -7)],
        }
    }

    #[test]
    fn outputs_survive_a_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.zst");
        let sha = outputs().write(&path).unwrap();
        assert_eq!(Outputs::read(&path, &sha).unwrap(), outputs());
        assert!(Outputs::read(&path, "other").is_err());
    }

    #[test]
    fn differences_come_earliest_first() {
        let recorded = outputs();
        assert!(recorded.differences(&recorded.clone()).is_empty());

        let mut replayed = outputs();
        replayed.fills[1]["price"] = json!("102");
        replayed.equity[1].1 = 401;
        replayed.orders.push(json!({"submitted_at": 50}));
        let found = recorded.differences(&replayed);
        let what: Vec<&str> = found.iter().map(|d| d.what.as_str()).collect();
        assert_eq!(what, ["equity point 2", "fill 2", "order 2"]);
        assert_eq!(found[1].recorded, r#"price "101""#);
        assert_eq!(found[1].replayed, r#"price "102""#);
        assert_eq!(found[2].recorded, "none");
    }
}
