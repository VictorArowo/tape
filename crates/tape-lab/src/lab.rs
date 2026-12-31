//! The research desk: propose, implement, backtest, critique, repeat. Then
//! one honest test.
//!
//! Each attempt runs through the same funnel:
//!
//! 1. The **researcher** proposes an idea, seeing what was tried before
//!    and how it went.
//! 2. The **coder** writes it as a sandboxed strategy. Source that breaks
//!    the rules, or doesn't compile, goes back with the errors, a limited
//!    number of times.
//! 3. The strategy is **backtested** on the training period only, under
//!    realistic execution, and scored on the whole period and on each half.
//! 4. The **critic** sees the idea, the code and those numbers, and passes
//!    or rejects it.
//!
//! The test period is never shown to any agent and never used to choose
//! anything. Only after every attempt is finished is each strategy run on
//! it once, and the survivors compared with buying and holding.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;

use tape_core::{Instrument, InstrumentId, MarketEvent, Money, TimeDelta, Timestamp};
use tape_engine::{
    Backtest, BacktestConfig, BacktestResult, EquityPoint, ExecutionModel, Strategy,
};
use tape_metrics::{Periods, period_returns};
use tape_stats::{BootstrapConfig, Spa, annualize_sharpe};
use tape_wasm::{Limits, Sandbox};

use crate::build::{BuildError, GuestBuilder};
use crate::model::{Budget, Model, ModelError, Prompt};
use crate::prompts::{self, MarketBrief};

const DAYS_PER_YEAR: f64 = 365.0;

/// A contiguous stretch of bars, with a human-readable label.
pub struct Period {
    pub from: String,
    pub to: String,
    pub events: Vec<MarketEvent>,
}

pub struct Market {
    pub instrument: Instrument,
    pub train: Period,
    pub test: Period,
    /// Bars from just before the test period. Strategies see them first so
    /// their indicators are ready when the test starts, but nothing that
    /// happens during the warm-up counts towards the test results.
    pub warmup: Vec<MarketEvent>,
}

pub struct LabConfig {
    pub attempts: usize,
    /// Attempts in flight at once, or strategies re-scored at once.
    pub workers: usize,
    /// Extra tries the coder gets after a rejected or failed build.
    pub max_repairs: usize,
    pub initial_cash: Money,
    pub execution: ExecutionModel,
    pub limits: Limits,
    /// How the luck and benchmark tests resample returns, and how active a
    /// strategy must be to count in them.
    pub stats: BootstrapConfig,
    pub out_dir: PathBuf,
}

#[derive(Debug, Error)]
pub enum LabError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("benchmark failed: {0}")]
    Benchmark(String),
    #[error("model error: {0}")]
    Model(#[from] ModelError),
    #[error("{0}")]
    Run(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Idea {
    pub name: String,
    pub hypothesis: String,
    pub rules: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Stats {
    pub from: String,
    pub to: String,
    pub total_return: f64,
    pub sharpe: Option<f64>,
    /// Standard error of the annual Sharpe ratio: how far off it could be
    /// just because the period is short.
    #[serde(default)]
    pub sharpe_std_error: Option<f64>,
    pub max_drawdown: f64,
    pub trades: usize,
    pub fees: f64,
}

/// What a strategy earned beyond its exposure to the market, from a
/// regression of its daily returns on buy-and-hold's.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Alpha {
    /// Return per year left after subtracting `beta` times the market's.
    pub per_year: f64,
    pub std_error: f64,
    /// Average market exposure: 0 for cash, 1 for buy-and-hold.
    pub beta: f64,
}

impl Alpha {
    fn measure(returns: &[f64], market: &[f64]) -> Option<Self> {
        let lags = tape_stats::newey_west_lags(returns.len());
        let model = tape_stats::market_model(returns, market, lags)?;
        Some(Self {
            per_year: model.alpha * DAYS_PER_YEAR,
            std_error: model.alpha_std_error * DAYS_PER_YEAR,
            beta: model.beta,
        })
    }

    fn line(alpha: Option<&Self>) -> String {
        let Some(a) = alpha else {
            return "alpha n/a".into();
        };
        // A copy of buy-and-hold leaves nothing over to have an error in.
        if a.std_error < 1e-9 {
            return format!(
                "no alpha: it moves exactly with the market, beta {:.2}",
                a.beta
            );
        }
        format!(
            "alpha {} a year (standard error {:.1}%, so {:+.1} standard errors from zero), beta {:.2}",
            pct(a.per_year),
            a.std_error * 100.0,
            a.per_year / a.std_error,
            a.beta
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Critique {
    pub verdict: String,
    pub reason: String,
    pub concerns: Vec<String>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The researcher or coder couldn't produce anything usable.
    NoCode,
    /// Every build attempt was rejected or failed to compile.
    BuildFailed,
    /// Compiled, but crashed or broke a sandbox limit during the backtest.
    RuntimeFailed,
    Rejected,
    Passed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Attempt {
    pub id: String,
    pub idea: Option<Idea>,
    pub status: Status,
    pub builds: usize,
    pub error: Option<String>,
    pub in_sample: Option<Stats>,
    pub halves: Option<[Stats; 2]>,
    /// Fingerprint of the training backtest.
    #[serde(default)]
    pub run_hash: Option<String>,
    /// Training days on which the strategy's return wasn't zero.
    #[serde(default)]
    pub active_days: Option<usize>,
    #[serde(default)]
    pub alpha: Option<Alpha>,
    pub critique: Option<Critique>,
    /// Filled in only at the very end, after all attempts are done.
    pub out_of_sample: Option<Stats>,
    pub cost_usd: f64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Funnel {
    pub proposed: usize,
    pub compiled: usize,
    pub ran: usize,
    pub passed_critic: usize,
    pub beat_buy_hold: usize,
}

/// Could the best strategy just be lucky? Compares its training Sharpe ratio
/// with the best that the same strategies produce, by bootstrap, once each
/// one's own average return is removed. See [`tape_stats::luck`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LuckSummary {
    pub best: String,
    pub best_in_sample_sharpe: f64,
    /// Annual Sharpe ratio the best strategy reaches by luck, on average.
    pub lucky_best_sharpe: f64,
    /// Luck alone beats this only 5% of the time.
    pub lucky_best_sharpe_p95: f64,
    /// How often luck alone does at least as well as the best strategy.
    pub p_value: f64,
    /// Strategies tested.
    pub trials: usize,
    /// Strategies that ran but were too rarely active to test.
    pub excluded: Vec<ExcludedTrial>,
    pub days: usize,
    pub settings: BootstrapConfig,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExcludedTrial {
    pub id: String,
    pub active_days: usize,
    pub in_sample_sharpe: Option<f64>,
}

/// Hansen's test of whether any strategy beats a benchmark on average
/// return. See [`tape_stats::spa`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpaSummary {
    /// The strategy with the strongest evidence of beating it.
    pub best: String,
    /// Its average return per year minus the benchmark's.
    pub best_excess_per_year: f64,
    /// If nothing beats the benchmark, how often the best would look at
    /// least this good.
    pub p_value: f64,
    pub p_lower: f64,
    pub p_upper: f64,
    pub reality_check_p_value: f64,
    /// Strategies tested: those in [`LuckSummary`], less any that move
    /// exactly with the benchmark.
    pub trials: usize,
}

/// The strategies against buy-and-hold over the training period.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VersusBuyHold {
    /// Returns as they are. Holding less of a rising market loses this.
    pub total: SpaSummary,
    /// Returns with each strategy's average market exposure hedged away, so
    /// what's tested is alpha.
    pub beyond_exposure: SpaSummary,
}

/// The deflated Sharpe ratio of the best strategy: a second opinion on
/// [`LuckSummary`] from a formula that treats every trial as independent.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeflatedSummary {
    pub best: String,
    pub best_in_sample_sharpe: f64,
    pub trials: usize,
    /// Annual Sharpe ratio the best of this many independent skill-less
    /// strategies would be expected to reach, given sampling error alone.
    pub luck_threshold_sharpe: f64,
    /// Confidence that the best strategy's true Sharpe ratio is above that
    /// threshold. Not the probability that it has an edge: a skill-less best
    /// scores about 0.5.
    pub probability: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Report {
    pub model: String,
    pub attempts: Vec<Attempt>,
    pub funnel: Funnel,
    pub buy_hold_in_sample: Stats,
    /// Bought before the test period begins, like the strategies, which see
    /// the same warm-up.
    pub buy_hold_out_of_sample: Stats,
    /// Days in the test period.
    #[serde(default)]
    pub test_days: usize,
    #[serde(default)]
    pub luck: Option<LuckSummary>,
    #[serde(default)]
    pub versus_buy_hold: Option<VersusBuyHold>,
    pub deflated: Option<DeflatedSummary>,
    pub spent_usd: f64,
    pub budget_usd: f64,
    pub stopped: String,
}

fn daily_returns(equity: &[EquityPoint]) -> Vec<f64> {
    period_returns(equity, TimeDelta::from_days(1))
}

fn summarize(result: &BacktestResult, equity: &[EquityPoint], from: String, to: String) -> Stats {
    let metrics = tape_metrics::compute(equity, Periods::DAILY_24_7);
    let std_error = tape_stats::sharpe_std_error(&daily_returns(equity));
    Stats {
        from,
        to,
        total_return: metrics.as_ref().map_or(0.0, |m| m.total_return),
        sharpe: metrics.as_ref().and_then(|m| m.sharpe),
        sharpe_std_error: std_error.map(|e| annualize_sharpe(e, DAYS_PER_YEAR)),
        max_drawdown: metrics.as_ref().map_or(0.0, |m| m.max_drawdown),
        trades: result.fills.len(),
        fees: result.fees_paid.to_f64(),
    }
}

/// The equity from `start` on, beginning with its value at that moment.
fn window(result: &BacktestResult, start: Timestamp) -> &[EquityPoint] {
    let first = result.equity.partition_point(|point| point.ts < start);
    &result.equity[first.saturating_sub(1)..]
}

/// Stats for the part of a run from `start` on, measured from the equity
/// at that moment.
fn summarize_from(result: &BacktestResult, start: Timestamp, from: String, to: String) -> Stats {
    let fills = result.fills.iter().filter(|f| f.ts >= start);
    let mut stats = summarize(result, window(result, start), from, to);
    stats.trades = fills.clone().count();
    // An empty sum of floats is -0.0; adding zero makes it 0.
    stats.fees = fills.map(|f| f.fee.to_f64()).sum::<f64>() + 0.0;
    stats
}

fn date(ts: Timestamp) -> String {
    let (y, m, d) = ts.date();
    format!("{y:04}-{m:02}-{d:02}")
}

fn pct(v: f64) -> String {
    format!("{:+.1}%", v * 100.0)
}

fn sharpe(v: Option<f64>) -> String {
    v.map_or("n/a".into(), |s| format!("{s:.2}"))
}

impl Stats {
    fn line(&self) -> String {
        format!(
            "{} to {}: return {}, Sharpe {}, max drawdown {}, {} fills, {:.0} USDT in fees",
            self.from,
            self.to,
            pct(self.total_return),
            sharpe(self.sharpe),
            pct(-self.max_drawdown),
            self.trades,
            self.fees
        )
    }
}

/// What the luck and benchmark tests need from one training backtest.
struct Trial {
    run_hash: String,
    returns: Vec<f64>,
}

impl Trial {
    fn new(result: &BacktestResult) -> Self {
        Self {
            run_hash: result.run_hash.clone(),
            returns: daily_returns(&result.equity),
        }
    }
}

struct Benchmark {
    stats: Stats,
    trial: Trial,
}

/// Runs `work` on every item with at most `workers` threads, keeping the
/// order of the results.
fn in_parallel<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    work: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let done = Mutex::new(Vec::with_capacity(items.len()));
    std::thread::scope(|scope| {
        for _ in 0..workers.clamp(1, items.len().max(1)) {
            scope.spawn(|| {
                while let Some((i, item)) = {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    items.get(i).map(|item| (i, item))
                } {
                    let result = work(item);
                    done.lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .push((i, result));
                }
            });
        }
    });
    let mut done = done
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, result)| result).collect()
}

struct Desk<'a> {
    config: &'a LabConfig,
    market: &'a Market,
    sandbox: Sandbox,
    /// Middle of the training period, for the two-halves check.
    split: Timestamp,
}

impl<'a> Desk<'a> {
    fn new(config: &'a LabConfig, market: &'a Market) -> Self {
        let first = market
            .train
            .events
            .first()
            .map_or(Timestamp::EPOCH, MarketEvent::ts);
        let last = market
            .train
            .events
            .last()
            .map_or(Timestamp::EPOCH, MarketEvent::ts);
        let middle = first + TimeDelta::from_nanos((last - first).as_nanos() / 2);
        let (year, month, _) = middle.date();
        Self {
            config,
            market,
            sandbox: Sandbox::new(config.limits.clone()),
            split: Timestamp::from_ymd(year, month, 1),
        }
    }

    fn buy_hold(&self, events: &[MarketEvent]) -> Result<BacktestResult, LabError> {
        let mut strategy = tape_strategies_buy_and_hold(self.market.instrument.id);
        self.backtest(strategy.as_mut(), events)
            .map_err(LabError::Benchmark)
    }

    /// Buy-and-hold over the training period.
    fn benchmark(&self) -> Result<Benchmark, LabError> {
        let train = &self.market.train;
        let result = self.buy_hold(&train.events)?;
        Ok(Benchmark {
            stats: summarize(
                &result,
                &result.equity,
                train.from.clone(),
                train.to.clone(),
            ),
            trial: Trial::new(&result),
        })
    }

    /// Notes a training run's hash, activity and alpha on its attempt.
    /// Returns the alpha of each half.
    fn record_trial(
        &self,
        attempt: &mut Attempt,
        trial: &Trial,
        benchmark: &Trial,
    ) -> [Option<Alpha>; 2] {
        let activity = &self.config.stats.activity;
        let (whole, halves) = self.alphas(&trial.returns, &benchmark.returns);
        attempt.run_hash = Some(trial.run_hash.clone());
        attempt.active_days = Some(activity.active_periods(&trial.returns));
        attempt.alpha = whole;
        halves
    }

    /// Alpha over the training period and over each half.
    fn alphas(&self, returns: &[f64], market: &[f64]) -> (Option<Alpha>, [Option<Alpha>; 2]) {
        let first_day = self
            .market
            .train
            .events
            .first()
            .map_or(self.split, MarketEvent::ts);
        let day = TimeDelta::from_days(1).as_nanos();
        let days = self.split.as_nanos().div_euclid(day) - first_day.as_nanos().div_euclid(day);
        let middle = usize::try_from(days).unwrap_or(0);
        let part = |range: std::ops::Range<usize>| {
            Alpha::measure(returns.get(range.clone())?, market.get(range)?)
        };
        (
            Alpha::measure(returns, market),
            [part(0..middle), part(middle..returns.len())],
        )
    }

    fn backtest(
        &self,
        strategy: &mut dyn Strategy,
        events: &[MarketEvent],
    ) -> Result<BacktestResult, String> {
        let config = BacktestConfig {
            initial_cash: self.config.initial_cash,
            execution: self.config.execution.clone(),
            ..BacktestConfig::default()
        };
        Backtest::new(config, [self.market.instrument.clone()])
            .run(strategy, events.iter().cloned().map(Ok::<_, Infallible>))
            .map_err(|err| err.to_string())
    }

    fn run_wasm(&self, wasm: &[u8], events: &[MarketEvent]) -> Result<BacktestResult, String> {
        let mut strategy = self.sandbox.load(wasm).map_err(|err| err.to_string())?;
        self.backtest(&mut strategy, events)
    }

    fn in_sample(&self, result: &BacktestResult) -> (Stats, [Stats; 2]) {
        let train = &self.market.train;
        let full = summarize(result, &result.equity, train.from.clone(), train.to.clone());
        let (first, second): (Vec<_>, Vec<_>) = result
            .equity
            .iter()
            .partition(|point| point.ts < self.split);
        let last_first = date(self.split - TimeDelta::from_nanos(1));
        // Fills are split the same way so each half reports its own trading.
        let fills_before = result.fills.iter().filter(|f| f.ts < self.split).count();
        let fees_before: f64 = result
            .fills
            .iter()
            .filter(|f| f.ts < self.split)
            .map(|f| f.fee.to_f64())
            .sum();
        let mut a = summarize(result, &first, train.from.clone(), last_first);
        let mut b = summarize(result, &second, date(self.split), train.to.clone());
        a.trades = fills_before;
        a.fees = fees_before;
        b.trades = result.fills.len() - fills_before;
        b.fees = full.fees - fees_before;
        (full, [a, b])
    }
}

fn history_line(attempt: &Attempt) -> Option<String> {
    let idea = attempt.idea.as_ref()?;
    let outcome = match attempt.status {
        Status::NoCode | Status::BuildFailed => "couldn't be built".to_owned(),
        Status::RuntimeFailed => format!(
            "crashed: {}",
            attempt.error.as_deref().unwrap_or("unknown error")
        ),
        Status::Rejected | Status::Passed => {
            let stats = attempt.in_sample.as_ref()?;
            let verdict = attempt.critique.as_ref().map_or(String::new(), |c| {
                format!("; critic: {} ({})", c.verdict, c.reason)
            });
            format!(
                "return {}, Sharpe {}, {}, {} fills{verdict}",
                pct(stats.total_return),
                sharpe(stats.sharpe),
                Alpha::line(attempt.alpha.as_ref()),
                stats.trades
            )
        }
    };
    Some(format!("- {}: {} -> {outcome}", idea.name, idea.hypothesis))
}

/// Why an attempt stopped short of an answer from the model.
enum Halt {
    /// The spending cap was reached: finish the run with what there is.
    Budget(String),
    /// Nothing will work (for example, a bad API key): abort the run.
    Fatal(LabError),
}

/// Everything an attempt needs, shared read-only by the workers.
struct Job<'a> {
    config: &'a LabConfig,
    market: &'a Market,
    model: &'a dyn Model,
    budget: &'a Budget,
    builder: &'a GuestBuilder,
    desk: &'a Desk<'a>,
    brief: MarketBrief,
    coder_system: String,
    benchmark: &'a Benchmark,
}

/// What a finished attempt adds to the run, besides its record.
struct Ran {
    wasm: Vec<u8>,
    trial: Trial,
}

impl Job<'_> {
    /// One model call. `Ok(None)` means this call failed but the run can go on.
    fn ask(&self, attempt: &mut Attempt, prompt: &Prompt) -> Result<Option<Value>, Halt> {
        match self.budget.complete(self.model, prompt) {
            Ok(completion) => {
                attempt.cost_usd += completion.cost_usd;
                Ok(Some(completion.json))
            }
            Err(ModelError::BudgetExhausted { cap, spent }) => Err(Halt::Budget(format!(
                "stopped at the ${cap:.2} budget after spending ${spent:.2}"
            ))),
            Err(
                err @ (ModelError::MissingKey
                | ModelError::Http {
                    status: 401 | 403, ..
                }),
            ) => Err(Halt::Fatal(err.into())),
            Err(err) => {
                attempt.error = Some(err.to_string());
                Ok(None)
            }
        }
    }

    /// Idea, code, build, in-sample backtest and critique for one attempt.
    fn attempt(
        &self,
        id: &str,
        history: &str,
        say: &(dyn Fn(&str) + Sync),
    ) -> Result<(Attempt, Option<Ran>), Halt> {
        let io = |err: std::io::Error| Halt::Fatal(err.into());
        let out = &self.config.out_dir;
        let mut attempt = Attempt {
            id: id.to_owned(),
            idea: None,
            status: Status::NoCode,
            builds: 0,
            error: None,
            in_sample: None,
            halves: None,
            run_hash: None,
            active_days: None,
            alpha: None,
            critique: None,
            out_of_sample: None,
            cost_usd: 0.0,
        };

        let researched = self.ask(&mut attempt, &prompts::researcher(&self.brief, history))?;
        let Some(idea) = researched.and_then(|json| serde_json::from_value::<Idea>(json).ok())
        else {
            say(&format!("{id} no usable idea"));
            return Ok((attempt, None));
        };
        attempt.idea = Some(idea.clone());
        say(&format!("{id} idea: {}", idea.name));
        let idea_json = serde_json::to_value(&idea).unwrap_or_default();

        // Write, check and compile, with a few chances to fix mistakes.
        let code_path = out.join("code").join(format!("{id}.rs"));
        let mut built = None;
        let mut prompt = prompts::coder(&self.coder_system, &idea_json);
        for _ in 0..=self.config.max_repairs {
            let Some(answer) = self.ask(&mut attempt, &prompt)? else {
                break;
            };
            let Some(code) = answer["code"].as_str().map(str::to_owned) else {
                attempt.error = Some("coder returned no code".into());
                break;
            };
            attempt.builds += 1;
            fs::write(&code_path, &code).map_err(io)?;
            match self.builder.build(&code) {
                Ok(module) => {
                    built = Some((module, code));
                    attempt.error = None;
                    break;
                }
                Err(err @ (BuildError::Rejected(_) | BuildError::Compile(_))) => {
                    say(&format!(
                        "{id} build {}: {}",
                        attempt.builds,
                        first_line(&err.to_string())
                    ));
                    attempt.error = Some(err.to_string());
                    prompt =
                        prompts::repair(&self.coder_system, &idea_json, &code, &err.to_string());
                }
                // The toolchain itself failed, not the model's code: every
                // other attempt would fail the same way.
                Err(err @ BuildError::Io(_)) => {
                    return Err(Halt::Fatal(LabError::Run(err.to_string())));
                }
                Err(err) => {
                    attempt.error = Some(err.to_string());
                    break;
                }
            }
        }
        let Some((wasm, code)) = built else {
            attempt.status = if attempt.builds == 0 {
                Status::NoCode
            } else {
                Status::BuildFailed
            };
            say(&format!(
                "{id} gave up after {} builds: {}",
                attempt.builds,
                first_line(attempt.error.as_deref().unwrap_or("no code"))
            ));
            return Ok((attempt, None));
        };
        fs::write(out.join("wasm").join(format!("{id}.wasm")), &wasm).map_err(io)?;

        // Backtest on the training period only.
        let result = match self.desk.run_wasm(&wasm, &self.market.train.events) {
            Ok(result) => result,
            Err(err) => {
                say(&format!("{id} failed at runtime: {}", first_line(&err)));
                attempt.status = Status::RuntimeFailed;
                attempt.error = Some(err);
                return Ok((attempt, None));
            }
        };
        let (stats, halves) = self.desk.in_sample(&result);
        say(&format!("{id} in-sample {}", stats.line()));
        attempt.in_sample = Some(stats.clone());
        attempt.halves = Some(halves.clone());
        let trial = Trial::new(&result);
        let half_alphas = self
            .desk
            .record_trial(&mut attempt, &trial, &self.benchmark.trial);
        let ran = Ran { wasm, trial };

        let evidence = format!(
            "Idea:\n{}\n\nCode:\n```rust\n{code}\n```\n\nBacktest results (training data only):\n\
             Whole period: {}\nFirst half: {}\nSecond half: {}\n\n\
             Return beyond market exposure:\n\
             Whole period: {}\nFirst half: {}\nSecond half: {}\n\
             Days with a non-zero return: {} of {}\n\n\
             Buying and holding over the whole period: {}",
            serde_json::to_string_pretty(&idea_json).unwrap_or_default(),
            stats.line(),
            halves[0].line(),
            halves[1].line(),
            Alpha::line(attempt.alpha.as_ref()),
            Alpha::line(half_alphas[0].as_ref()),
            Alpha::line(half_alphas[1].as_ref()),
            attempt.active_days.unwrap_or(0),
            ran.trial.returns.len(),
            self.benchmark.stats.line(),
        );
        let activity = &self.config.stats.activity;
        let critique: Option<Critique> = self
            .ask(
                &mut attempt,
                &prompts::critic(&evidence, activity.min_active_periods),
            )?
            .and_then(|json| serde_json::from_value(json).ok());
        attempt.status = match &critique {
            Some(c) if c.verdict == "pass" => Status::Passed,
            _ => Status::Rejected,
        };
        say(&format!(
            "{id} critic: {}",
            critique.as_ref().map_or("no verdict".into(), |c| format!(
                "{} ({})",
                c.verdict, c.reason
            ))
        ));
        attempt.critique = critique;
        Ok((attempt, Some(ran)))
    }
}

/// State the workers share while a run is in progress.
struct Shared {
    attempts: Vec<Attempt>,
    modules: BTreeMap<String, Vec<u8>>,
    trials: BTreeMap<String, Trial>,
    log: File,
    next: usize,
    stopped: Option<String>,
    fatal: Option<LabError>,
}

impl Shared {
    /// The last 40 finished attempts, for the researcher.
    fn history(&self) -> String {
        let skip = self.attempts.len().saturating_sub(40);
        self.attempts[skip..]
            .iter()
            .filter_map(history_line)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Runs the whole experiment. `progress` receives one line per step.
///
/// `config.workers` attempts run at once. Each researcher call sees every
/// attempt that has finished so far; builds take turns, and the budget
/// reserves each call's worst-case cost up front so parallel calls can't
/// overshoot the cap together.
pub fn run(
    config: &LabConfig,
    market: &Market,
    model: &dyn Model,
    budget: &Budget,
    builder: &GuestBuilder,
    progress: &(dyn Fn(&str) + Sync),
) -> Result<Report, LabError> {
    progress("checking the build toolchain");
    builder
        .preflight()
        .map_err(|err| LabError::Run(format!("the build toolchain doesn't work: {err}")))?;
    fs::create_dir_all(config.out_dir.join("code"))?;
    fs::create_dir_all(config.out_dir.join("wasm"))?;
    let log = File::create(config.out_dir.join("attempts.jsonl"))?;

    let desk = Desk::new(config, market);
    let benchmark = desk.benchmark()?;
    let job = Job {
        config,
        market,
        model,
        budget,
        builder,
        desk: &desk,
        brief: MarketBrief {
            symbol: market.instrument.symbol.clone(),
            train_from: market.train.from.clone(),
            train_to: market.train.to.clone(),
            buy_hold_return: benchmark.stats.total_return,
            buy_hold_sharpe: benchmark.stats.sharpe,
            initial_cash: config.initial_cash.to_f64(),
        },
        coder_system: prompts::coder_system(),
        benchmark: &benchmark,
    };

    let shared = Mutex::new(Shared {
        attempts: Vec::new(),
        modules: BTreeMap::new(),
        trials: BTreeMap::new(),
        log,
        next: 1,
        stopped: None,
        fatal: None,
    });
    let lock = || {
        shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };

    std::thread::scope(|scope| {
        for _ in 0..config.workers.max(1) {
            scope.spawn(|| {
                loop {
                    let (id, history) = {
                        let mut state = lock();
                        if state.stopped.is_some()
                            || state.fatal.is_some()
                            || state.next > config.attempts
                        {
                            break;
                        }
                        let id = format!("s{:03}", state.next);
                        state.next += 1;
                        (id, state.history())
                    };
                    match job.attempt(&id, &history, progress) {
                        Ok((attempt, ran)) => {
                            let mut state = lock();
                            if let Some(ran) = ran {
                                state.modules.insert(id.clone(), ran.wasm);
                                state.trials.insert(id, ran.trial);
                            }
                            if let Err(err) = record(&mut state.log, &attempt) {
                                state.fatal.get_or_insert(err.into());
                            }
                            state.attempts.push(attempt);
                        }
                        Err(Halt::Budget(reason)) => {
                            lock().stopped.get_or_insert(reason);
                        }
                        Err(Halt::Fatal(err)) => {
                            lock().fatal.get_or_insert(err);
                        }
                    }
                }
            });
        }
    });

    let state = shared
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(err) = state.fatal {
        return Err(err);
    }
    let mut attempts = state.attempts;
    attempts.sort_by(|a, b| a.id.cmp(&b.id));
    let stopped = state
        .stopped
        .unwrap_or_else(|| format!("finished all {} attempts", config.attempts));
    finalize(
        &desk,
        attempts,
        &state.modules,
        &state.trials,
        benchmark,
        Spend {
            model: model.name().to_owned(),
            spent_usd: budget.spent(),
            budget_usd: budget.cap(),
            stopped,
        },
        progress,
    )
}

/// What a run cost and why it ended, carried into the report.
struct Spend {
    model: String,
    spent_usd: f64,
    budget_usd: f64,
    stopped: String,
}

/// The one look at the test period, after every decision has been made,
/// then the funnel, the luck and benchmark tests and the report files.
fn finalize(
    desk: &Desk<'_>,
    mut attempts: Vec<Attempt>,
    modules: &BTreeMap<String, Vec<u8>>,
    trials: &BTreeMap<String, Trial>,
    benchmark: Benchmark,
    spend: Spend,
    progress: &(dyn Fn(&str) + Sync),
) -> Result<Report, LabError> {
    let (config, market) = (desk.config, desk.market);
    progress("running every strategy once on the held-out test period");
    let test_start = market
        .test
        .events
        .first()
        .map_or(Timestamp::MAX, MarketEvent::ts);
    let warmed: Vec<MarketEvent> = market
        .warmup
        .iter()
        .filter(|event| event.ts() < test_start)
        .chain(&market.test.events)
        .cloned()
        .collect();
    let score = |result: &BacktestResult| {
        summarize_from(
            result,
            test_start,
            market.test.from.clone(),
            market.test.to.clone(),
        )
    };
    let test_trial = |result: &BacktestResult| Trial {
        run_hash: result.run_hash.clone(),
        returns: daily_returns(window(result, test_start)),
    };

    // Buy-and-hold gets the same warm-up, so it enters the test already
    // holding, like any strategy that was in a position.
    let held = desk.buy_hold(&warmed)?;
    let buy_hold_out_of_sample = score(&held);
    let held = test_trial(&held);

    let tested = in_parallel(&attempts, config.workers, |attempt| {
        let result = desk.run_wasm(modules.get(&attempt.id)?, &warmed).ok()?;
        // A strategy that lost most of its capital during the warm-up is
        // broken; scoring what its leftover dust does in the test period
        // would only measure noise.
        let at_start = result
            .equity
            .iter()
            .take_while(|point| point.ts < test_start)
            .last()
            .map_or(config.initial_cash, |point| point.equity);
        if at_start < config.initial_cash.mul_ratio(1, 10) {
            return Some(Err(
                "lost over 90% during the warm-up, before the test period began".to_owned(),
            ));
        }
        Some(Ok((score(&result), test_trial(&result))))
    });
    let mut test_trials = BTreeMap::new();
    for (attempt, outcome) in attempts.iter_mut().zip(tested) {
        attempt.out_of_sample = None;
        match outcome {
            Some(Ok((stats, trial))) => {
                attempt.out_of_sample = Some(stats);
                test_trials.insert(attempt.id.clone(), trial);
            }
            Some(Err(reason)) => attempt.error = Some(reason),
            None => {}
        }
    }

    let ran: Vec<&Attempt> = attempts.iter().filter(|a| a.in_sample.is_some()).collect();
    let bh_oos = buy_hold_out_of_sample.sharpe.unwrap_or(0.0);
    let funnel = Funnel {
        proposed: attempts.iter().filter(|a| a.idea.is_some()).count(),
        compiled: attempts
            .iter()
            .filter(|a| {
                matches!(
                    a.status,
                    Status::RuntimeFailed | Status::Rejected | Status::Passed
                )
            })
            .count(),
        ran: ran.len(),
        passed_critic: attempts
            .iter()
            .filter(|a| a.status == Status::Passed)
            .count(),
        beat_buy_hold: attempts
            .iter()
            .filter(|a| a.status == Status::Passed)
            .filter(|a| {
                a.out_of_sample
                    .as_ref()
                    .and_then(|s| s.sharpe)
                    .is_some_and(|s| s > bh_oos)
            })
            .count(),
    };
    progress("testing the best strategy against luck and buy-and-hold");
    let evidence = weigh(&config.stats, trials, &benchmark.trial.returns);
    let records = std::iter::once(("buy-and-hold", &benchmark.trial, Some(&held))).chain(
        trials
            .iter()
            .map(|(id, trial)| (id.as_str(), trial, test_trials.get(id))),
    );
    write_returns(&config.out_dir.join("returns.jsonl"), records)?;

    let report = Report {
        model: spend.model,
        attempts,
        funnel,
        buy_hold_in_sample: benchmark.stats,
        buy_hold_out_of_sample,
        test_days: held.returns.len(),
        luck: evidence.luck,
        versus_buy_hold: evidence.versus_buy_hold,
        deflated: evidence.deflated,
        spent_usd: spend.spent_usd,
        budget_usd: spend.budget_usd,
        stopped: spend.stopped,
    };
    fs::write(
        config.out_dir.join("report.json"),
        serde_json::to_vec_pretty(&report).unwrap_or_default(),
    )?;
    fs::write(
        config.out_dir.join("experiment.json"),
        serde_json::to_vec_pretty(&report.experiment_json(market)).unwrap_or_default(),
    )?;
    Ok(report)
}

/// Re-scores a finished run from its saved strategies, without calling any
/// model: reruns every backtest and the held-out test (for example on a
/// different test period, or after a fix to the evaluation). The training
/// period must match the original run, since the critic judged it.
pub fn evaluate(
    config: &LabConfig,
    market: &Market,
    run_dir: &Path,
    progress: &(dyn Fn(&str) + Sync),
) -> Result<Report, LabError> {
    let old: Report = serde_json::from_slice(&fs::read(run_dir.join("report.json"))?)
        .map_err(|err| LabError::Run(format!("unreadable report.json: {err}")))?;
    if (
        old.buy_hold_in_sample.from.as_str(),
        old.buy_hold_in_sample.to.as_str(),
    ) != (market.train.from.as_str(), market.train.to.as_str())
    {
        return Err(LabError::Run(format!(
            "the run was trained on {} to {}; evaluate it with the same training period",
            old.buy_hold_in_sample.from, old.buy_hold_in_sample.to
        )));
    }
    fs::create_dir_all(&config.out_dir)?;
    let desk = Desk::new(config, market);
    let benchmark = desk.benchmark()?;

    let mut modules = BTreeMap::new();
    let mut trials = BTreeMap::new();
    let mut attempts = old.attempts;
    let rescored = in_parallel(&attempts, config.workers, |attempt| {
        attempt.in_sample.as_ref()?;
        let path = run_dir.join("wasm").join(format!("{}.wasm", attempt.id));
        Some(fs::read(path).map(|wasm| {
            let result = desk.run_wasm(&wasm, &market.train.events);
            result.map(|result| (wasm, desk.in_sample(&result), Trial::new(&result)))
        }))
    });
    for (attempt, outcome) in attempts.iter_mut().zip(rescored) {
        let Some(outcome) = outcome else { continue };
        match outcome? {
            Ok((wasm, (stats, halves), trial)) => {
                attempt.in_sample = Some(stats);
                attempt.halves = Some(halves);
                desk.record_trial(attempt, &trial, &benchmark.trial);
                trials.insert(attempt.id.clone(), trial);
                modules.insert(attempt.id.clone(), wasm);
            }
            Err(err) => {
                // Its old scores no longer describe anything.
                progress(&format!("{} no longer runs: {err}", attempt.id));
                attempt.status = Status::RuntimeFailed;
                attempt.error = Some(err);
                attempt.in_sample = None;
                attempt.halves = None;
            }
        }
    }
    progress(&format!(
        "re-scored {} strategies on the training period",
        modules.len()
    ));
    finalize(
        &desk,
        attempts,
        &modules,
        &trials,
        benchmark,
        Spend {
            model: old.model,
            spent_usd: old.spent_usd,
            budget_usd: old.budget_usd,
            stopped: old.stopped,
        },
        progress,
    )
}

fn tape_strategies_buy_and_hold(instrument: InstrumentId) -> Box<dyn Strategy> {
    Box::new(BuyAndHoldOnce {
        instrument,
        bought: false,
    })
}

/// A local copy of the reference buy-and-hold, so the lab doesn't depend
/// on the strategies crate.
struct BuyAndHoldOnce {
    instrument: InstrumentId,
    bought: bool,
}

impl Strategy for BuyAndHoldOnce {
    fn name(&self) -> String {
        "buy-and-hold".into()
    }

    fn on_market(&mut self, ctx: &mut tape_engine::Context<'_>, event: &MarketEvent) {
        if self.bought || event.instrument() != self.instrument {
            return;
        }
        let Some(price) = ctx.last_price(self.instrument) else {
            return;
        };
        let qty = ctx.affordable_qty(self.instrument, price, ctx.cash(), 5_000);
        if qty.is_positive() {
            ctx.submit(tape_core::OrderRequest::market(
                self.instrument,
                tape_core::Side::Buy,
                qty,
            ));
            self.bought = true;
        }
    }
}

fn first_line(text: &str) -> String {
    let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    line.chars().take(160).collect()
}

fn record(log: &mut File, attempt: &Attempt) -> std::io::Result<()> {
    serde_json::to_writer(&mut *log, attempt)?;
    log.write_all(b"\n")?;
    log.flush()
}

/// One line of `returns.jsonl`: a strategy's daily returns, oldest first, so
/// every statistic in the report can be recomputed without rerunning it.
#[derive(Serialize)]
struct ReturnsRecord<'a> {
    id: &'a str,
    run_hash: &'a str,
    train: Vec<f64>,
    /// `None` if it wasn't scored on the test period.
    test_run_hash: Option<&'a str>,
    test: Option<Vec<f64>>,
}

/// Writes daily returns rounded to 9 decimals, a hundred-thousandth of a
/// basis point, which keeps the file small.
fn write_returns<'a>(
    path: &Path,
    records: impl Iterator<Item = (&'a str, &'a Trial, Option<&'a Trial>)>,
) -> std::io::Result<()> {
    let round = |returns: &[f64]| -> Vec<f64> {
        // Adding zero turns -0.0 into 0.0.
        returns
            .iter()
            .map(|r| (r * 1e9).round() / 1e9 + 0.0)
            .collect()
    };
    let mut out = std::io::BufWriter::new(File::create(path)?);
    for (id, train, test) in records {
        let record = ReturnsRecord {
            id,
            run_hash: &train.run_hash,
            train: round(&train.returns),
            test_run_hash: test.map(|t| t.run_hash.as_str()),
            test: test.map(|t| round(&t.returns)),
        };
        serde_json::to_writer(&mut out, &record)?;
        out.write_all(b"\n")?;
    }
    out.flush()
}

/// The statistical case for the best strategies, over the training period.
#[derive(Default)]
struct Evidence {
    luck: Option<LuckSummary>,
    versus_buy_hold: Option<VersusBuyHold>,
    deflated: Option<DeflatedSummary>,
}

/// Tests every strategy that ran, whatever the critic said: leaving any out
/// would understate what luck can do.
fn weigh(settings: &BootstrapConfig, trials: &BTreeMap<String, Trial>, market: &[f64]) -> Evidence {
    let ids: Vec<&str> = trials.keys().map(String::as_str).collect();
    let series: Vec<&[f64]> = trials.values().map(|t| t.returns.as_slice()).collect();
    let Ok(luck) = tape_stats::luck(&series, settings) else {
        return Evidence::default();
    };
    let annual = |sharpe: f64| annualize_sharpe(sharpe, DAYS_PER_YEAR);
    let (best, best_sharpe) = (ids[luck.best].to_owned(), annual(luck.best_sharpe));

    let count = luck.included.len();
    let null_variance = tape_stats::null_sharpe_variance(luck.periods);
    let deflated = DeflatedSummary {
        best: best.clone(),
        best_in_sample_sharpe: best_sharpe,
        trials: count,
        luck_threshold_sharpe: annual(tape_stats::expected_max_sharpe(count, null_variance)),
        probability: tape_stats::deflated_sharpe(
            luck.best_sharpe,
            series[luck.best],
            count,
            null_variance,
        ),
    };

    // The same strategies as the luck test, so the two answers can be read
    // together.
    let tested: Vec<&[f64]> = luck.included.iter().map(|&i| series[i]).collect();
    let summary = |result: Spa| SpaSummary {
        best: ids[luck.included[result.best]].to_owned(),
        best_excess_per_year: result.best_excess * DAYS_PER_YEAR,
        p_value: result.p_value,
        p_lower: result.p_lower,
        p_upper: result.p_upper,
        reality_check_p_value: result.reality_check_p_value,
        trials: result.included.len(),
    };
    let hedged: Option<Vec<Vec<f64>>> = tested
        .iter()
        .map(|returns| {
            tape_stats::market_model(returns, market, 0).map(|m| m.hedged(returns, market))
        })
        .collect();
    let versus_buy_hold = hedged.and_then(|hedged| {
        let hedged: Vec<&[f64]> = hedged.iter().map(Vec::as_slice).collect();
        let nothing = vec![0.0; market.len()];
        Some(VersusBuyHold {
            total: summary(tape_stats::spa(&tested, market, settings).ok()?),
            beyond_exposure: summary(tape_stats::spa(&hedged, &nothing, settings).ok()?),
        })
    });

    Evidence {
        luck: Some(LuckSummary {
            best,
            best_in_sample_sharpe: best_sharpe,
            lucky_best_sharpe: annual(luck.mean),
            lucky_best_sharpe_p95: annual(luck.p95),
            p_value: luck.p_value,
            trials: count,
            excluded: luck
                .excluded
                .iter()
                .map(|e| ExcludedTrial {
                    id: ids[e.index].to_owned(),
                    active_days: e.active_periods,
                    in_sample_sharpe: tape_stats::sharpe(series[e.index]).map(annual),
                })
                .collect(),
            days: luck.periods,
            settings: *settings,
        }),
        versus_buy_hold,
        deflated: Some(deflated),
    }
}

/// The model occasionally fills the hypothesis field with the idea's name,
/// or with the word "name". A real hypothesis is a sentence; anything under
/// five words is left out of the published summary (the full report keeps
/// what the model actually wrote).
fn usable_hypothesis(text: &str) -> Option<String> {
    (text.split_whitespace().count() >= 5).then(|| text.to_owned())
}

impl Report {
    /// The experiment in the format the project site reads.
    pub fn experiment_json(&self, market: &Market) -> Value {
        let round = |v: f64| (v * 100.0).round() / 100.0;
        let round3 = |v: f64| (v * 1000.0).round() / 1000.0;
        let versus = |s: &SpaSummary| {
            json!({
                "best": s.best,
                "bestExcessPerYear": round3(s.best_excess_per_year),
                "pValue": round3(s.p_value),
                "trials": s.trials,
            })
        };
        let passed: Vec<&Attempt> = self
            .attempts
            .iter()
            .filter(|a| a.status == Status::Passed)
            .collect();
        let point = |a: &Attempt| {
            json!({
                "id": a.id,
                "name": a.idea.as_ref().map(|i| i.name.clone()),
                "inSampleSharpe": a.in_sample.as_ref().and_then(|s| s.sharpe).map(round),
                "outOfSampleSharpe": a.out_of_sample.as_ref().and_then(|s| s.sharpe).map(round),
                "status": a.status,
            })
        };
        let mut by_in_sample: Vec<&Attempt> = if passed.is_empty() {
            self.attempts
                .iter()
                .filter(|a| a.in_sample.is_some())
                .collect()
        } else {
            passed.clone()
        };
        by_in_sample.sort_by(|a, b| {
            let s = |x: &Attempt| {
                x.in_sample
                    .as_ref()
                    .and_then(|s| s.sharpe)
                    .unwrap_or(f64::MIN)
            };
            s(b).total_cmp(&s(a))
        });
        let examples: Vec<Value> = by_in_sample
            .iter()
            .take(3)
            .map(|a| {
                json!({
                    "name": a.idea.as_ref().map(|i| i.name.clone()),
                    "hypothesis": a.idea.as_ref().and_then(|i| usable_hypothesis(&i.hypothesis)),
                    "inSampleSharpe": a.in_sample.as_ref().and_then(|s| s.sharpe).map(round),
                    "outOfSampleSharpe": a.out_of_sample.as_ref().and_then(|s| s.sharpe).map(round),
                    "critic": a.critique.as_ref().map(|c| c.reason.clone()),
                })
            })
            .collect();
        json!({
            "placeholder": false,
            "model": self.model,
            "train": {"from": market.train.from, "to": market.train.to},
            "test": {"from": market.test.from, "to": market.test.to},
            "testDays": self.test_days,
            "attempts": self.attempts.len(),
            "funnel": {
                "proposed": self.funnel.proposed,
                "compiled": self.funnel.compiled,
                "ran": self.funnel.ran,
                "passedCritic": self.funnel.passed_critic,
                "beatBuyHold": self.funnel.beat_buy_hold,
            },
            "buyHoldInSampleSharpe": self.buy_hold_in_sample.sharpe.map(round),
            "buyHoldInSampleReturn": round3(self.buy_hold_in_sample.total_return),
            "buyHoldOutOfSampleSharpe": self.buy_hold_out_of_sample.sharpe.map(round),
            "buyHoldOutOfSampleSharpeError": self.buy_hold_out_of_sample.sharpe_std_error.map(round),
            "strategies": passed.iter().map(|a| point(a)).collect::<Vec<_>>(),
            "allStrategies": self.attempts.iter().filter(|a| a.in_sample.is_some()).map(point).collect::<Vec<_>>(),
            "examples": examples,
            "luck": self.luck.as_ref().map(|l| json!({
                "best": l.best,
                "bestInSampleSharpe": round(l.best_in_sample_sharpe),
                "luckyBestSharpe": round(l.lucky_best_sharpe),
                "luckyBestSharpeP95": round(l.lucky_best_sharpe_p95),
                "pValue": round3(l.p_value),
                "trials": l.trials,
                "excluded": l.excluded.len(),
                "neverActive": l.excluded.iter().filter(|e| e.active_days == 0).count(),
                "minActiveDays": l.settings.activity.min_active_periods,
            })),
            "versusBuyHold": self.versus_buy_hold.as_ref().map(|v| json!({
                "total": versus(&v.total),
                "beyondExposure": versus(&v.beyond_exposure),
            })),
            "deflatedSharpe": self.deflated.as_ref().map(|d| json!({
                "best": d.best,
                "bestInSampleSharpe": round(d.best_in_sample_sharpe),
                "trials": d.trials,
                "luckThresholdSharpe": round(d.luck_threshold_sharpe),
                "probability": d.probability.map(round3),
            })),
            "spentUsd": (self.spent_usd * 100.0).round() / 100.0,
            "stopped": self.stopped,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_hypotheses_are_left_out() {
        assert_eq!(usable_hypothesis("name 6 words max"), None);
        assert_eq!(usable_hypothesis("name"), None);
        assert!(usable_hypothesis("Trends in daily closes persist for weeks.").is_some());
    }

    fn noise(seed: u64, mean: f64) -> Vec<f64> {
        let mut rng = tape_stats::Rng::new(seed);
        (0..400)
            .map(|_| mean + 0.01 * tape_stats::norm_inv(rng.uniform().max(1e-300)))
            .collect()
    }

    fn trial(returns: Vec<f64>) -> Trial {
        Trial {
            run_hash: String::new(),
            returns,
        }
    }

    fn settings() -> BootstrapConfig {
        BootstrapConfig {
            resamples: 500,
            ..BootstrapConfig::default()
        }
    }

    #[test]
    fn fee_losses_do_not_raise_the_luck_threshold() {
        // Half the strategies bleed steadily. That used to double the
        // threshold, because it was based on how much Sharpe ratios differ.
        let market = noise(100, 0.001);
        let trials = |loss: f64| -> BTreeMap<String, Trial> {
            (0..20)
                .map(|i| {
                    let mean = if i % 2 == 0 { 0.0 } else { -loss };
                    (format!("s{i:03}"), trial(noise(i, mean)))
                })
                .collect()
        };
        let fair = weigh(&settings(), &trials(0.0), &market);
        let bleeding = weigh(&settings(), &trials(0.01), &market);
        let threshold = |e: &Evidence| {
            (
                e.luck.as_ref().unwrap().lucky_best_sharpe,
                e.deflated.as_ref().unwrap().luck_threshold_sharpe,
            )
        };
        let ((a, b), (c, d)) = (threshold(&fair), threshold(&bleeding));
        assert!((a - c).abs() < 1e-9 && (b - d).abs() < 1e-9);
        assert!((a - b).abs() < 0.25, "bootstrap {a} and formula {b} agree");
    }

    #[test]
    fn holding_part_of_the_market_is_not_an_edge_but_alpha_is() {
        let market = noise(100, 0.002);
        let half: Vec<f64> = market.iter().map(|m| m * 0.5).collect();
        let with =
            |own: Vec<f64>| -> Vec<f64> { half.iter().zip(own).map(|(h, o)| h + o).collect() };
        let exposed = BTreeMap::from([
            ("exposed".to_owned(), trial(with(noise(1, 0.0)))),
            ("idle".to_owned(), trial(vec![0.0; 400])),
        ]);
        let evidence = weigh(&settings(), &exposed, &market);
        let versus = evidence.versus_buy_hold.unwrap();
        assert!(versus.beyond_exposure.p_value > 0.05);
        let excluded = &evidence.luck.unwrap().excluded;
        assert_eq!(
            (excluded[0].id.as_str(), excluded[0].active_days),
            ("idle", 0)
        );

        let skilled = BTreeMap::from([("skilled".to_owned(), trial(with(noise(1, 0.002))))]);
        let versus = weigh(&settings(), &skilled, &market)
            .versus_buy_hold
            .unwrap();
        assert!(versus.beyond_exposure.p_value < 0.01, "{versus:?}");
        assert!((versus.beyond_exposure.best_excess_per_year / 365.0 - 0.002).abs() < 0.001);
    }

    #[test]
    fn parallel_results_keep_their_order() {
        let items: Vec<usize> = (0..50).collect();
        for workers in [0, 1, 7, 100] {
            assert_eq!(
                in_parallel(&items, workers, |i| i * 2),
                items.iter().map(|i| i * 2).collect::<Vec<_>>()
            );
        }
        assert!(in_parallel(&[] as &[usize], 4, |i| *i).is_empty());
    }

    #[test]
    fn reports_from_before_the_luck_fix_can_still_be_read() {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../results/lab/pilot-1/report.json");
        let old: Report = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert!(old.luck.is_none() && old.attempts[0].run_hash.is_none());
    }
}
