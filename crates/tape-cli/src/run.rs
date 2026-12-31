//! `tape run`: backtest a strategy on stored data.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context as _, Result, bail};
use clap::{Args, ValueEnum};
use tape_core::{Instrument, InstrumentId, MarketEvent, Money};
use tape_data::binance::Period;
use tape_data::{BarDataset, Fetcher};
use tape_engine::{Backtest, BacktestConfig, BacktestResult, ExecutionModel};
use tape_metrics::{Metrics, Periods, period_returns};
use tape_strategies::BuyAndHold;

use crate::manifest::{
    self, EngineInfo, Experiment, Manifest, StrategySpec, describe_data, describe_window,
};
use crate::trust::{Trust, assess};

#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum StrategyName {
    BuyAndHold,
    SmaCross,
    /// A strategy compiled to WebAssembly, run in the sandbox (needs --module).
    Wasm,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum Model {
    Naive,
    Realistic,
    /// Run both and compare them side by side.
    Both,
}

#[derive(Args)]
pub struct RunArgs {
    strategy: StrategyName,
    #[arg(long, default_value = "BTCUSDT")]
    symbol: String,
    /// First month, as YYYY-MM.
    #[arg(long)]
    from: String,
    /// Last month (inclusive), as YYYY-MM. Defaults to --from.
    #[arg(long)]
    to: Option<String>,
    #[arg(long, default_value = "1m")]
    interval: String,
    #[arg(long, value_enum, default_value = "both")]
    model: Model,
    #[arg(long, default_value = "10000")]
    cash: Money,
    /// Fast moving average length, in bars (sma-cross).
    #[arg(long, default_value_t = 20)]
    fast: usize,
    /// Slow moving average length, in bars (sma-cross).
    #[arg(long, default_value_t = 60)]
    slow: usize,
    /// How many strategies or settings you tried before this one. The best of
    /// many tries looks good by luck alone, so the verdict depends on it.
    #[arg(long, default_value_t = 1)]
    trials: usize,
    /// The compiled strategy to run with `wasm`.
    #[arg(long, required_if_eq("strategy", "wasm"))]
    module: Option<PathBuf>,
    /// Write full results (orders, fills, equity curve) as JSON.
    #[arg(long)]
    json: Option<PathBuf>,
    /// Write a manifest that `tape replay` can run again, plus the orders,
    /// fills and equity it should reproduce. With --model both there is one
    /// per model: out.json becomes out.naive.json and out.realistic.json.
    #[arg(long)]
    manifest: Option<PathBuf>,
}

/// Trading rules for symbols we know; others need to be added here.
pub(crate) fn instrument(symbol: &str) -> Result<Instrument> {
    let (tick, lot) = match symbol {
        "BTCUSDT" => ("0.01", "0.00001"),
        "ETHUSDT" => ("0.01", "0.0001"),
        "SOLUSDT" => ("0.01", "0.001"),
        other => bail!("no trading rules for {other}; add its tick and lot size in run.rs"),
    };
    Ok(Instrument::new(
        InstrumentId(1),
        symbol,
        tick.parse()?,
        lot.parse()?,
    ))
}

/// Opens stored bars, checks them and reports anything unusual on stderr.
pub(crate) fn open_dataset(
    data_dir: &Path,
    symbol: &str,
    interval: &str,
    periods: &[Period],
) -> Result<BarDataset> {
    let dataset = BarDataset::open(&Fetcher::new(data_dir), symbol, interval, periods)?;
    for note in dataset.notes() {
        eprintln!("note: {note}");
    }
    Ok(dataset)
}

pub(crate) fn events(
    dataset: &BarDataset,
) -> Result<impl Iterator<Item = Result<MarketEvent, tape_data::DataError>> + use<>> {
    let bars = dataset.bars(InstrumentId(1))?;
    Ok(bars.map(|bar| bar.map(MarketEvent::Bar)))
}

pub(crate) fn load(
    data_dir: &Path,
    symbol: &str,
    interval: &str,
    periods: &[Period],
) -> Result<impl Iterator<Item = Result<MarketEvent, tape_data::DataError>> + use<>> {
    events(&open_dataset(data_dir, symbol, interval, periods)?)
}

impl RunArgs {
    pub fn from(&self) -> &str {
        &self.from
    }

    pub fn to(&self) -> Option<&str> {
        self.to.as_deref()
    }
}

/// The strategy the arguments ask for, and its module if it has one.
fn strategy_spec(args: &RunArgs) -> Result<(StrategySpec, Option<Vec<u8>>)> {
    let builtin = |name: &str, params: &[(&str, usize)]| StrategySpec::Builtin {
        name: name.into(),
        params: params
            .iter()
            .map(|(key, value)| ((*key).to_owned(), *value))
            .collect::<BTreeMap<_, _>>(),
    };
    Ok(match args.strategy {
        StrategyName::BuyAndHold => (builtin("buy-and-hold", &[]), None),
        StrategyName::SmaCross => {
            let params = [("fast", args.fast), ("slow", args.slow)];
            (builtin("sma-cross", &params), None)
        }
        StrategyName::Wasm => {
            let path = args.module.as_ref().expect("clap requires --module");
            let bytes =
                fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
            let spec = StrategySpec::Wasm {
                module_sha256: manifest::sha256(&bytes),
                path: path.clone(),
                limits: tape_wasm::Limits::default(),
            };
            (spec, Some(bytes))
        }
    })
}

/// `out.json` for one model, `out.naive.json` and so on for several.
fn manifest_path(base: &Path, label: &str, several: bool) -> PathBuf {
    if several {
        base.with_extension(format!("{label}.json"))
    } else {
        base.to_owned()
    }
}

struct Outcome {
    label: &'static str,
    experiment: Experiment,
    result: BacktestResult,
    metrics: Option<Metrics>,
    benchmark: Option<Metrics>,
    trust: Trust,
    seconds: f64,
}

pub(crate) fn money(value: f64) -> String {
    let cents = (value * 100.0).round() as i64;
    let (whole, frac) = (cents.abs() / 100, cents.abs() % 100);
    let digits = whole.to_string();
    let mut grouped = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("{}{grouped}.{frac:02}", if cents < 0 { "-" } else { "" })
}

pub(crate) fn pct(value: f64) -> String {
    format!("{:+.2}%", value * 100.0)
}

pub(crate) fn ratio(value: Option<f64>) -> String {
    value.map_or("n/a".into(), |v| format!("{v:.2}"))
}

pub fn run(data_dir: &Path, args: RunArgs, periods: Vec<Period>) -> Result<()> {
    let instrument = instrument(&args.symbol)?;
    let models: Vec<(&'static str, ExecutionModel)> = match args.model {
        Model::Naive => vec![("naive", ExecutionModel::naive())],
        Model::Realistic => vec![("realistic", ExecutionModel::realistic())],
        Model::Both => vec![
            ("naive", ExecutionModel::naive()),
            ("realistic", ExecutionModel::realistic()),
        ],
    };

    let (strategy, module) = strategy_spec(&args)?;
    let dataset = open_dataset(data_dir, &args.symbol, &args.interval, &periods)?;
    let data = describe_data(&dataset);
    let window = describe_window(&dataset)?;

    let mut outcomes = Vec::new();
    for (label, execution) in models {
        let experiment = Experiment {
            format: manifest::FORMAT,
            engine: EngineInfo::current(),
            data: data.clone(),
            instruments: vec![instrument.clone()],
            config: BacktestConfig {
                initial_cash: args.cash,
                execution,
                ..BacktestConfig::default()
            },
            strategy: strategy.clone(),
            window: window.clone(),
        };

        let started = Instant::now();
        let result = manifest::execute(&experiment, &dataset, module.as_deref())
            .with_context(|| format!("backtest failed under the {label} model"))?;
        let seconds = started.elapsed().as_secs_f64();

        let benchmark = Backtest::new(experiment.config.clone(), [instrument.clone()])
            .run(&mut BuyAndHold::new(InstrumentId(1)), events(&dataset)?)
            .context("benchmark failed")?;
        outcomes.push(Outcome {
            label,
            metrics: tape_metrics::compute(&result.equity, Periods::DAILY_24_7),
            benchmark: tape_metrics::compute(&benchmark.equity, Periods::DAILY_24_7),
            trust: assess(
                &period_returns(&result.equity, Periods::DAILY_24_7.length),
                &period_returns(&benchmark.equity, Periods::DAILY_24_7.length),
                args.trials,
                Periods::DAILY_24_7,
            ),
            experiment,
            result,
            seconds,
        });
    }

    print_summary(&args, &outcomes);

    if let Some(path) = &args.json {
        let results: Vec<_> = outcomes
            .iter()
            .map(|o| serde_json::json!({ "model": o.label, "experiment_id": o.experiment.id(), "result": o.result, "metrics": o.metrics, "trust": o.trust }))
            .collect();
        fs::write(path, serde_json::to_vec_pretty(&results)?)
            .with_context(|| format!("failed to write {}", path.display()))?;
        eprintln!("wrote {}", path.display());
    }
    if let Some(base) = &args.manifest {
        for o in &outcomes {
            let path = manifest_path(base, o.label, outcomes.len() > 1);
            Manifest::write(&path, &o.experiment, &o.result, o.metrics.as_ref())?;
            eprintln!("wrote {}", path.display());
        }
    }
    Ok(())
}

fn print_summary(args: &RunArgs, outcomes: &[Outcome]) {
    let first = &outcomes[0].result;
    println!("strategy   {}", first.strategy);
    if let Some((start, end)) = first.span {
        println!(
            "data       {} {}  {start} → {end}  ({} events)",
            args.symbol, args.interval, first.events
        );
    }
    println!("capital    {}", money(args.cash.to_f64()));
    println!();

    let width = 18;
    let header: String = outcomes
        .iter()
        .map(|o| format!("{:>width$}", o.label))
        .collect();
    println!("{:<22}{header}", "");
    let row = |name: &str, cell: &dyn Fn(&Outcome) -> String| {
        let cells: String = outcomes
            .iter()
            .map(|o| format!("{:>width$}", cell(o)))
            .collect();
        println!("{name:<22}{cells}");
    };
    let metric =
        |f: fn(&Metrics) -> String| move |o: &Outcome| o.metrics.as_ref().map_or("n/a".into(), f);
    row("final equity", &|o| money(o.result.final_equity.to_f64()));
    row("return", &metric(|m| pct(m.total_return)));
    row("buy & hold return", &|o| {
        o.benchmark
            .as_ref()
            .map_or("n/a".into(), |m| pct(m.total_return))
    });
    row("sharpe (daily)", &metric(|m| ratio(m.sharpe)));
    row("sortino (daily)", &metric(|m| ratio(m.sortino)));
    row("max drawdown", &metric(|m| pct(-m.max_drawdown)));
    row("fills", &|o| o.result.fills.len().to_string());
    row("fees paid", &|o| money(o.result.fees_paid.to_f64()));
    row("events / second", &|o| {
        format!("{:.1}M", o.result.events as f64 / o.seconds / 1e6)
    });
    row("run hash", &|o| o.result.run_hash.clone());
    println!();
    // Judge the most realistic run; a naive one can't be trusted by design.
    let last = outcomes.last().expect("at least one model ran");
    let total = |o: &Outcome| o.metrics.as_ref().map(|m| m.total_return);
    let naive = (outcomes.len() > 1).then(|| total(&outcomes[0])).flatten();
    last.trust.print(total(last), naive);
    println!();
    for o in outcomes {
        println!("experiment {:<11}{}", o.label, o.experiment.id());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_model_gets_its_own_manifest() {
        let base = Path::new("runs/out.json");
        assert_eq!(manifest_path(base, "naive", false), base);
        assert_eq!(
            manifest_path(base, "naive", true),
            Path::new("runs/out.naive.json")
        );
    }
}
