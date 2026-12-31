//! `tape replay`: run a recorded experiment again and check that it comes
//! out the same.
//!
//! Different data or a different strategy module is refused: the result
//! would say nothing about the recorded one. A different engine or compiler
//! is only a warning, because that is often the question being asked: does
//! this version still produce that result?

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use clap::Args;
use tape_data::binance::Period;
use tape_data::{BarDataset, Fetcher};
use tape_metrics::Periods;

use crate::manifest::{
    EngineInfo, Expected, Experiment, Headline, Manifest, Outputs, StrategySpec, describe_data,
    execute, sha256,
};

/// Largest relative difference allowed in a statistic. They are computed in
/// floating point, whose last digits may depend on the machine.
const TOLERANCE: f64 = 1e-9;

#[derive(Args)]
pub struct ReplayArgs {
    /// A manifest written by `tape run --manifest`.
    manifest: PathBuf,
    /// Where the strategy module is now, if it has moved.
    #[arg(long)]
    module: Option<PathBuf>,
}

/// How this engine differs from the recorded one.
fn engine_warnings(recorded: &EngineInfo, current: &EngineInfo) -> Vec<String> {
    let mut out = Vec::new();
    let mut compare = |what: &str, recorded: Option<&str>, current: Option<&str>| {
        let show = |value: Option<&str>| value.unwrap_or("unknown").to_owned();
        if recorded != current || recorded.is_none() {
            out.push(format!(
                "{what} differs or is unknown: recorded {}, this is {}",
                show(recorded),
                show(current)
            ));
        }
    };
    compare(
        "engine version",
        Some(&recorded.version),
        Some(&current.version),
    );
    compare(
        "engine commit",
        recorded.git_commit.as_deref(),
        current.git_commit.as_deref(),
    );
    compare(
        "Cargo.lock",
        recorded.cargo_lock_sha256.as_deref(),
        current.cargo_lock_sha256.as_deref(),
    );
    compare(
        "compiler",
        recorded.rustc.as_deref(),
        current.rustc.as_deref(),
    );
    if recorded.git_dirty == Some(true) {
        out.push(
            "the recorded engine had uncommitted changes, so its commit doesn't fully identify it"
                .into(),
        );
    }
    if current.git_dirty == Some(true) {
        out.push("this engine has uncommitted changes".into());
    }
    out
}

/// Opens the recorded data and refuses it unless every file holds exactly
/// the recorded rows.
fn open_data(data_dir: &Path, experiment: &Experiment) -> Result<BarDataset> {
    let recorded = &experiment.data;
    let first = recorded.first().context("the manifest names no data")?;
    ensure!(
        recorded
            .iter()
            .all(|f| f.symbol == first.symbol && f.interval == first.interval),
        "the manifest mixes symbols or intervals, which this version can't replay"
    );
    let periods = recorded
        .iter()
        .map(|file| {
            Period::parse(&file.period).with_context(|| format!("bad period {:?}", file.period))
        })
        .collect::<Result<Vec<_>>>()?;
    let dataset = BarDataset::open(
        &Fetcher::new(data_dir),
        &first.symbol,
        &first.interval,
        &periods,
    )?;
    for (recorded, found) in recorded.iter().zip(describe_data(&dataset)) {
        ensure!(
            recorded.rows_sha256 == found.rows_sha256 && recorded.rows == found.rows,
            "refusing to replay: {} {} {} holds different data\n  \
             recorded  {} rows, sha256 {}\n  found     {} rows, sha256 {}",
            recorded.symbol,
            recorded.interval,
            recorded.period,
            recorded.rows,
            recorded.rows_sha256,
            found.rows,
            found.rows_sha256
        );
    }
    Ok(dataset)
}

/// Finds the recorded module: where the caller says, where it was, or
/// beside the manifest.
fn open_module(args: &ReplayArgs, path: &Path, expected: &str) -> Result<Vec<u8>> {
    let beside = args
        .manifest
        .parent()
        .unwrap_or(Path::new("."))
        .join(path.file_name().unwrap_or_default());
    let path = match &args.module {
        Some(path) => path.clone(),
        None if path.exists() => path.to_owned(),
        None if beside.exists() => beside,
        None => bail!(
            "the strategy module isn't at {} any more; say where it is with --module",
            path.display()
        ),
    };
    let bytes = fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
    let found = sha256(&bytes);
    ensure!(
        found == expected,
        "refusing to replay: {} is a different module\n  recorded  sha256 {expected}\n  found     sha256 {found}",
        path.display()
    );
    Ok(bytes)
}

fn metric_differences(recorded: &Headline, replayed: &Headline) -> Vec<String> {
    let pairs = [
        (
            "total return",
            Some(recorded.total_return),
            Some(replayed.total_return),
        ),
        (
            "annualized return",
            recorded.annualized_return,
            replayed.annualized_return,
        ),
        ("sharpe", recorded.sharpe, replayed.sharpe),
        ("sortino", recorded.sortino, replayed.sortino),
        (
            "max drawdown",
            Some(recorded.max_drawdown),
            Some(replayed.max_drawdown),
        ),
    ];
    pairs
        .into_iter()
        .filter(|(_, a, b)| match (a, b) {
            (Some(a), Some(b)) => (a - b).abs() > TOLERANCE * a.abs().max(b.abs()).max(1.0),
            (None, None) => false,
            _ => true,
        })
        .map(|(name, a, b)| {
            let show = |v: Option<f64>| v.map_or("n/a".to_owned(), |v| v.to_string());
            format!("{name}: recorded {}, replayed {}", show(a), show(b))
        })
        .collect()
}

/// Says where two runs with different hashes part ways.
fn explain_mismatch(manifest: &Path, expected: &Expected, replayed: &Outputs) -> String {
    let Some(reference) = &expected.outputs else {
        return "the manifest has no recorded outputs, so the first difference can't be shown"
            .into();
    };
    let path = manifest
        .parent()
        .unwrap_or(Path::new("."))
        .join(&reference.file);
    let recorded = match Outputs::read(&path, &reference.sha256) {
        Ok(recorded) => recorded,
        Err(err) => return format!("the first difference can't be shown: {err:#}"),
    };
    let differences = recorded.differences(replayed);
    let Some(first) = differences.first() else {
        return "every order, fill and equity point is the same, so the way runs are hashed \
                must have changed"
            .into();
    };
    let mut out = format!(
        "first difference: {} at {}\n  recorded  {}\n  replayed  {}",
        first.what, first.at, first.recorded, first.replayed
    );
    for later in &differences[1..] {
        out.push_str(&format!("\nthen: {} at {}", later.what, later.at));
    }
    out
}

pub fn replay(data_dir: &Path, args: &ReplayArgs) -> Result<()> {
    let (manifest, mut warnings) = Manifest::read(&args.manifest)?;
    let Manifest {
        experiment_id,
        experiment,
        expected,
    } = &manifest;
    println!("experiment  {experiment_id}");

    let module = match &experiment.strategy {
        StrategySpec::Wasm {
            module_sha256,
            path,
            ..
        } => Some(open_module(args, path, module_sha256)?),
        StrategySpec::Builtin { .. } => {
            ensure!(
                args.module.is_none(),
                "--module given, but this experiment ran a built-in strategy"
            );
            None
        }
    };
    let dataset = open_data(data_dir, experiment)?;
    println!(
        "data        {} files, {} rows, identical to the recorded ones",
        experiment.data.len(),
        experiment.data.iter().map(|file| file.rows).sum::<u64>()
    );

    warnings.extend(engine_warnings(&experiment.engine, &EngineInfo::current()));
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }

    let result = execute(experiment, &dataset, module.as_deref())?;
    if result.run_hash != expected.run_hash {
        bail!(
            "the replay came out differently\n  recorded  run hash {}, final equity {}\n  \
             replayed  run hash {}, final equity {}\n{}",
            expected.run_hash,
            expected.final_equity,
            result.run_hash,
            result.final_equity,
            explain_mismatch(&args.manifest, expected, &Outputs::new(&result)?)
        );
    }
    println!("run hash    {} matches", result.run_hash);

    let metrics = tape_metrics::compute(&result.equity, Periods::DAILY_24_7);
    match (&expected.metrics, metrics.as_ref().map(Headline::new)) {
        (Some(recorded), Some(replayed)) => {
            let differences = metric_differences(recorded, &replayed);
            ensure!(
                differences.is_empty(),
                "the run is identical, but its statistics are computed differently now:\n  {}",
                differences.join("\n  ")
            );
        }
        (None, None) => {}
        _ => bail!("only one of the two runs has statistics"),
    }
    println!("statistics  match within {TOLERANCE:e}");
    println!(
        "reproduced  {} orders, {} fills, final equity {}",
        result.orders.len(),
        result.fills.len(),
        result.final_equity
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> EngineInfo {
        EngineInfo {
            version: "0.1.0".into(),
            git_commit: Some("abc".into()),
            git_dirty: Some(false),
            cargo_lock_sha256: Some("def".into()),
            rustc: Some("rustc 1".into()),
        }
    }

    #[test]
    fn only_a_different_or_unknown_engine_warns() {
        assert!(engine_warnings(&engine(), &engine()).is_empty());
        let other = EngineInfo {
            git_commit: Some("xyz".into()),
            rustc: Some("rustc 2".into()),
            ..engine()
        };
        assert_eq!(engine_warnings(&engine(), &other).len(), 2);
        // Two unknown commits aren't the same commit.
        let unknown = EngineInfo {
            git_commit: None,
            ..engine()
        };
        assert_eq!(engine_warnings(&unknown, &unknown).len(), 1);
        let dirty = EngineInfo {
            git_dirty: Some(true),
            ..engine()
        };
        assert_eq!(engine_warnings(&dirty, &engine()).len(), 1);
    }

    #[test]
    fn statistics_may_differ_in_the_last_digits_only() {
        let a = Headline {
            total_return: 0.1,
            annualized_return: Some(1.2),
            sharpe: Some(2.0),
            sortino: None,
            max_drawdown: 0.3,
        };
        let mut b = a.clone();
        b.sharpe = Some(2.0 + 1e-13);
        assert!(metric_differences(&a, &b).is_empty());
        b.sharpe = Some(2.001);
        b.sortino = Some(1.0);
        assert_eq!(metric_differences(&a, &b).len(), 2);
    }
}
