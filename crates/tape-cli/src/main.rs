mod compare;
mod lab;
mod manifest;
mod replay;
mod run;
mod trust;
mod web;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use tape_data::Fetcher;
use tape_data::binance::{ArchiveFile, Dataset, Period};
use tape_data::store::{self, Scan};

#[derive(Parser)]
#[command(
    name = "tape",
    version,
    about = "Find out how much to trust a backtest"
)]
struct Cli {
    /// Where market data is stored.
    #[arg(long, global = true, default_value = "data", env = "TAPE_DATA_DIR")]
    data_dir: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Download and inspect market data.
    #[command(subcommand)]
    Data(DataCommand),
    /// Backtest a strategy on stored data.
    Run(run::RunArgs),
    /// Run a recorded experiment again and check it comes out the same.
    Replay(replay::ReplayArgs),
    /// Show how much of a strategy's backtest survives realistic
    /// execution, one assumption at a time.
    Compare(compare::CompareArgs),
    /// AI agents that propose, write and test strategies.
    #[command(subcommand)]
    Lab(LabCommand),
    /// Data and checks for the in-browser demo.
    #[command(subcommand)]
    Web(WebCommand),
}

#[derive(Subcommand)]
enum WebCommand {
    /// Write month files for the browser engine.
    Export(web::ExportArgs),
    /// Run the browser engine's code natively, for comparing results.
    Run(web::WebRunArgs),
}

#[derive(Subcommand)]
enum LabCommand {
    /// Run an experiment: ideas, code, backtests and critiques on the
    /// training period, then one look at the held-out test period.
    Run(lab::LabArgs),
    /// Re-score a finished run from its saved strategies, without calling
    /// the model: for example on a different test period.
    Evaluate(lab::EvaluateArgs),
}

/// The `count` months immediately before `first`.
fn months_before(first: &str, count: usize) -> Result<Vec<Period>> {
    let (mut year, mut month) = parse_month(first)?;
    let mut out = Vec::new();
    for _ in 0..count {
        (year, month) = if month == 1 {
            (year - 1, 12)
        } else {
            (year, month - 1)
        };
        out.insert(0, Period::Month { year, month });
    }
    Ok(out)
}

#[derive(Subcommand)]
enum DataCommand {
    /// Download monthly files from Binance's public archive and convert
    /// them to Parquet. Files already on disk are reused.
    Fetch(FetchArgs),
    /// Read stored Parquet files in full: what they contain, where it came
    /// from, and any gaps or irregular bars.
    Info { paths: Vec<PathBuf> },
}

#[derive(Args)]
struct FetchArgs {
    /// Symbol, e.g. BTCUSDT.
    symbol: String,
    /// First month, as YYYY-MM.
    #[arg(long)]
    from: String,
    /// Last month (inclusive), as YYYY-MM. Defaults to --from.
    #[arg(long)]
    to: Option<String>,
    /// Bar interval, e.g. 1m or 1h. Mutually exclusive with --trades.
    #[arg(long, conflicts_with = "trades", default_value = "1m")]
    klines: String,
    /// Fetch aggregated trades instead of bars. Much larger files.
    #[arg(long)]
    trades: bool,
    /// Convert files again even if they are already stored, for example to
    /// record where data fetched by an older version came from.
    #[arg(long)]
    refresh: bool,
}

fn parse_month(s: &str) -> Result<(i32, u32)> {
    let (year, month) = s
        .split_once('-')
        .with_context(|| format!("expected YYYY-MM, got {s:?}"))?;
    let year: i32 = year.parse().with_context(|| format!("bad year in {s:?}"))?;
    let month: u32 = month
        .parse()
        .with_context(|| format!("bad month in {s:?}"))?;
    if !(1..=12).contains(&month) {
        bail!("month out of range in {s:?}");
    }
    Ok((year, month))
}

fn months(from: (i32, u32), to: (i32, u32)) -> Result<Vec<Period>> {
    if to < from {
        bail!("--to is before --from");
    }
    let mut out = Vec::new();
    let (mut year, mut month) = from;
    while (year, month) <= to {
        out.push(Period::Month { year, month });
        (year, month) = if month == 12 {
            (year + 1, 1)
        } else {
            (year, month + 1)
        };
    }
    Ok(out)
}

fn print_scan(scan: &Scan) {
    let info = &scan.info;
    let span = match info.span {
        Some((first, last)) => format!("{first} → {last}"),
        None => "empty".to_owned(),
    };
    println!(
        "{}  {:?} {}{}  {} rows  {span}",
        info.path.display(),
        info.kind,
        info.symbol,
        info.interval
            .as_ref()
            .map_or(String::new(), |interval| format!(" {interval}")),
        info.rows
    );
    let hashed = if info.rows_sha256.is_some() {
        "matches the recorded hash"
    } else {
        "computed now; none was recorded"
    };
    println!("  rows     sha256 {}  ({hashed})", scan.rows_sha256);
    match (&info.source_url, &info.archive_sha256) {
        (Some(url), Some(sha)) => {
            println!("  source   {url}");
            println!("  archive  sha256 {sha}");
        }
        _ => println!("  source   not recorded; `tape data fetch --refresh` adds it"),
    }
    for note in scan.quality.notes() {
        println!("  note     {note}");
    }
}

fn fetch(data_dir: PathBuf, args: FetchArgs) -> Result<()> {
    let from = parse_month(&args.from)?;
    let to = args
        .to
        .as_deref()
        .map(parse_month)
        .transpose()?
        .unwrap_or(from);
    if !args.trades {
        tape_data::binance::interval_length(&args.klines).map_err(anyhow::Error::msg)?;
    }
    let dataset = if args.trades {
        Dataset::AggTrades
    } else {
        Dataset::Klines {
            interval: args.klines,
        }
    };
    let fetcher = Fetcher::new(data_dir);
    for period in months(from, to)? {
        let file = ArchiveFile::new(&args.symbol, dataset.clone(), period);
        eprintln!("fetching {}", file.stem());
        let info = if args.refresh {
            fetcher.rebuild(&file)
        } else {
            fetcher.ingest(&file)
        }
        .with_context(|| format!("failed to fetch {}", file.stem()))?;
        print_scan(&store::scan(&info.path, Some(&file))?);
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Data(DataCommand::Fetch(args)) => fetch(cli.data_dir, args),
        Command::Run(args) => {
            let from = parse_month(args.from())?;
            let to = args.to().map(parse_month).transpose()?.unwrap_or(from);
            run::run(&cli.data_dir, args, months(from, to)?)
        }
        Command::Replay(args) => replay::replay(&cli.data_dir, &args),
        Command::Lab(LabCommand::Run(args)) => {
            let span = |from: &str, to: &str| -> Result<Vec<Period>> {
                months(parse_month(from)?, parse_month(to)?)
            };
            let train = span(&args.train_from, &args.train_to)?;
            let test = span(&args.test_from, &args.test_to)?;
            let warmup = months_before(&args.test_from, args.warmup_months)?;
            lab::lab(&cli.data_dir, args, train, test, warmup)
        }
        Command::Lab(LabCommand::Evaluate(args)) => {
            let span = |from: &str, to: &str| -> Result<Vec<Period>> {
                months(parse_month(from)?, parse_month(to)?)
            };
            let train = span(&args.train_from, &args.train_to)?;
            let test = span(&args.test_from, &args.test_to)?;
            let warmup = months_before(&args.test_from, args.warmup_months)?;
            lab::evaluate(&cli.data_dir, args, train, test, warmup)
        }
        Command::Web(WebCommand::Export(args)) => {
            let from = parse_month(&args.from)?;
            let to = args
                .to
                .as_deref()
                .map(parse_month)
                .transpose()?
                .unwrap_or(from);
            web::export(&cli.data_dir, args, months(from, to)?)
        }
        Command::Web(WebCommand::Run(args)) => web::run(args),
        Command::Compare(args) => {
            let from = parse_month(&args.from)?;
            let to = args
                .to
                .as_deref()
                .map(parse_month)
                .transpose()?
                .unwrap_or(from);
            compare::compare(&cli.data_dir, args, months(from, to)?)
        }
        Command::Data(DataCommand::Info { paths }) => {
            for path in paths {
                print_scan(&store::scan(&path, None)?);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn month_ranges_cross_year_boundaries() {
        let periods = months((2024, 11), (2025, 2)).unwrap();
        assert_eq!(periods.len(), 4);
        assert_eq!(
            periods[2],
            Period::Month {
                year: 2025,
                month: 1
            }
        );
        assert!(months((2025, 1), (2024, 12)).is_err());
        assert!(parse_month("2024-13").is_err());
        assert!(parse_month("2024").is_err());
    }
}
