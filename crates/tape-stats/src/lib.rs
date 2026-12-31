//! How much to trust a backtest.
//!
//! Every function takes plain slices of returns (`&[f64]`, one simple return
//! per period, oldest first) and depends on nothing else in tape.
//!
//! **Units.** Everything is *per period* unless its name says otherwise. For
//! daily returns, a Sharpe ratio of 0.1 here is about 1.9 a year. Convert
//! with [`annualize_sharpe`], which also works for standard errors,
//! thresholds and interval bounds. The risk-free rate is taken as zero.
//!
//! | Question | Use |
//! |---|---|
//! | How precisely is this Sharpe ratio known? | [`sharpe_std_error`], [`sharpe_interval`] |
//! | How long a record would settle it? | [`min_track_record_length`] |
//! | I tried many strategies. Could the best be luck? | [`luck`] |
//! | The same question from summary figures alone | [`expected_max_sharpe`], [`deflated_sharpe`] |
//! | Does any of them beat the benchmark? | [`spa`] |
//! | Is there return beyond market exposure? | [`market_model`] |
//! | Does picking the best in-sample work at all? | [`pbo`] |
//!
//! Randomness comes from a seeded generator in this crate ([`Rng`]), so the
//! same inputs and seed always give the same answer.
//!
//! `docs/statistics.md` in the tape repository explains the mathematics and
//! the limits of each measure.

mod bootstrap;
mod luck;
mod market;
mod normal;
mod pbo;
mod rng;
mod sharpe;
mod spa;

pub use bootstrap::{BootstrapConfig, StationaryBootstrap};
pub use luck::{Luck, luck};
pub use market::{MarketModel, market_model, newey_west_lags};
pub use normal::{norm_cdf, norm_inv};
pub use pbo::{Pbo, pbo};
pub use rng::Rng;
pub use sharpe::{
    Interval, Moments, annualize_sharpe, deflated_sharpe, expected_max_sharpe,
    min_track_record_length, moments, null_sharpe_variance, probabilistic_sharpe, sharpe,
    sharpe_interval, sharpe_std_error,
};
pub use spa::{Spa, spa};

use serde::{Deserialize, Serialize};

/// Why a set of return series can't be analysed.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum StatsError {
    /// Series (or the benchmark) differ in length. Every series must cover
    /// the same periods, or resampling them together means nothing.
    UnequalLengths,
    /// Too few periods for the calculation.
    TooFewPeriods { needed: usize, got: usize },
    /// A return is NaN or infinite.
    NotFinite,
    /// A setting is out of range; the text says which.
    BadSetting(&'static str),
    /// No series was active enough to include.
    NothingToTest,
}

impl std::fmt::Display for StatsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnequalLengths => write!(f, "the return series differ in length"),
            Self::TooFewPeriods { needed, got } => {
                write!(f, "needs at least {needed} periods, got {got}")
            }
            Self::NotFinite => write!(f, "a return is NaN or infinite"),
            Self::BadSetting(what) => write!(f, "bad setting: {what}"),
            Self::NothingToTest => write!(f, "no series was active enough to test"),
        }
    }
}

impl std::error::Error for StatsError {}

/// Which series are active enough to test.
///
/// A strategy that holds cash almost always has a return of exactly zero on
/// most days. Resample it and some resamples contain almost none of its few
/// active days, so its variance collapses and its Sharpe ratio explodes. The
/// "best of the lucky strategies" would then measure that artefact. Choose
/// the rule before looking at results: it changes the answer.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActivityRule {
    /// Leave out series with fewer active periods than this.
    pub min_active_periods: usize,
    /// A period is active if its absolute return exceeds this. The default,
    /// 1e-9, is a hundred-thousandth of a basis point: enough to ignore
    /// rounding, and nothing else.
    pub active_threshold: f64,
}

impl Default for ActivityRule {
    fn default() -> Self {
        Self {
            min_active_periods: 60,
            active_threshold: 1e-9,
        }
    }
}

impl ActivityRule {
    pub fn active_periods(&self, returns: &[f64]) -> usize {
        returns
            .iter()
            .filter(|r| r.abs() > self.active_threshold)
            .count()
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExclusionReason {
    /// Fewer active periods than [`ActivityRule::min_active_periods`].
    Inactive,
    /// Active, but its return never varies, so it has no Sharpe ratio (or,
    /// for [`spa`], it never differs from the benchmark by a varying amount).
    NoVariance,
}

/// A series left out of a test. Always report these: leaving trials out
/// silently is how a luck threshold gets flattered.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Excluded {
    /// Position in the slice that was passed in.
    pub index: usize,
    pub active_periods: usize,
    pub reason: ExclusionReason,
}

/// Checks that all series are finite and equally long, and returns that
/// length.
fn check(series: &[&[f64]], needed: usize) -> Result<usize, StatsError> {
    let n = series.first().ok_or(StatsError::NothingToTest)?.len();
    if series.iter().any(|s| s.len() != n) {
        return Err(StatsError::UnequalLengths);
    }
    if n < needed {
        return Err(StatsError::TooFewPeriods { needed, got: n });
    }
    if series.iter().any(|s| s.iter().any(|r| !r.is_finite())) {
        return Err(StatsError::NotFinite);
    }
    Ok(n)
}

/// Splits series into those active enough to test and those that aren't.
/// `varies` decides whether an active series has enough variance.
fn screen(
    series: &[&[f64]],
    rule: &ActivityRule,
    varies: impl Fn(usize) -> bool,
) -> (Vec<usize>, Vec<Excluded>) {
    let (mut included, mut excluded) = (Vec::new(), Vec::new());
    for (index, returns) in series.iter().enumerate() {
        let active_periods = rule.active_periods(returns);
        let reason = if active_periods < rule.min_active_periods {
            ExclusionReason::Inactive
        } else if !varies(index) {
            ExclusionReason::NoVariance
        } else {
            included.push(index);
            continue;
        };
        excluded.push(Excluded {
            index,
            active_periods,
            reason,
        });
    }
    (included, excluded)
}

#[cfg(test)]
mod testing {
    use crate::{Rng, norm_inv};

    /// Independent normal returns.
    pub fn noise(rng: &mut Rng, n: usize, mean: f64, sd: f64) -> Vec<f64> {
        (0..n)
            .map(|_| mean + sd * norm_inv(rng.uniform().max(1e-300)))
            .collect()
    }

    pub fn slices(series: &[Vec<f64>]) -> Vec<&[f64]> {
        series.iter().map(Vec::as_slice).collect()
    }

    /// Checks that p-values from a true null are roughly uniform: the mean
    /// is near one half and small values are as rare as they claim to be.
    pub fn assert_uniform(p_values: &[f64]) {
        let n = p_values.len() as f64;
        let mean = p_values.iter().sum::<f64>() / n;
        let share = |level: f64| p_values.iter().filter(|p| **p <= level).count() as f64 / n;
        // Three standard errors either way.
        assert!((mean - 0.5).abs() < 3.0 * (1.0 / 12.0 / n).sqrt(), "{mean}");
        for level in [0.1, 0.25, 0.5, 0.75] {
            let error = (level * (1.0 - level) / n).sqrt();
            assert!(
                (share(level) - level).abs() < 3.0 * error + 0.01,
                "P(p <= {level}) = {}",
                share(level)
            );
        }
    }
}
