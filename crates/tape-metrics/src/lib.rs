//! Performance statistics from a backtest's equity curve.
//!
//! This is the one part of tape that uses floating point: these numbers
//! describe a run, they never feed back into it.
//!
//! Returns are measured over fixed periods (daily by default), using the
//! last equity sample at or before each period boundary. Ratios are
//! annualized with a periods-per-year figure; crypto trades every day, so
//! daily data uses 365. The risk-free rate is taken as zero.
//!
//! An account whose equity reaches zero or below is ruined: from then on it
//! is worth nothing, whatever the engine records afterwards. A real broker
//! would have closed it.
//!
//! How much to trust these numbers is a separate question: see
//! [`tape_stats`].

/// The deflated Sharpe ratio, from [`tape_stats`].
pub mod deflated {
    pub use tape_stats::{
        deflated_sharpe, expected_max_sharpe, norm_cdf, norm_inv, null_sharpe_variance,
        probabilistic_sharpe,
    };
}

use serde::{Deserialize, Serialize};
use tape_core::{TimeDelta, Timestamp};
use tape_engine::EquityPoint;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Metrics {
    pub start: Timestamp,
    pub end: Timestamp,
    pub initial_equity: f64,
    pub final_equity: f64,
    /// Final over initial equity, minus one; -1 for a ruined account.
    pub total_return: f64,
    /// When equity first reached zero or below, if it did. `total_return`
    /// and everything after it count the account as worth nothing from here,
    /// while `final_equity` is what the engine recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ruined_at: Option<Timestamp>,
    /// Compound annual growth rate, -1 for a ruined account. `None` for runs
    /// shorter than a day, where annualizing would be meaningless.
    pub annualized_return: Option<f64>,
    pub annualized_volatility: Option<f64>,
    pub sharpe: Option<f64>,
    pub sortino: Option<f64>,
    /// Largest peak-to-trough fall, as a fraction of the peak.
    pub max_drawdown: f64,
    /// Longest time spent below a previous peak.
    pub max_drawdown_duration: TimeDelta,
    /// Number of periodic returns the ratios are based on.
    pub periods: usize,
}

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Periods {
    pub length: TimeDelta,
    pub per_year: f64,
}

impl Periods {
    /// Daily returns on a market that never closes.
    pub const DAILY_24_7: Self = Self {
        length: TimeDelta::from_days(1),
        per_year: 365.0,
    };

    pub const HOURLY_24_7: Self = Self {
        length: TimeDelta::from_hours(1),
        per_year: 365.0 * 24.0,
    };
}

const SECONDS_PER_YEAR: f64 = 365.0 * 24.0 * 3600.0;

/// When equity first reached zero or below. An account that starts there
/// was never funded, which is not the same as being ruined.
fn ruin(equity: &[EquityPoint]) -> Option<Timestamp> {
    let funded = equity.first()?.equity.to_f64() > 0.0;
    equity
        .iter()
        .find(|point| funded && point.equity.to_f64() <= 0.0)
        .map(|point| point.ts)
}

/// Each sample's time and value, with nothing left after `ruined_at`.
fn values(
    equity: &[EquityPoint],
    ruined_at: Option<Timestamp>,
) -> impl Iterator<Item = (Timestamp, f64)> {
    let mut ruined = false;
    equity.iter().map(move |point| {
        ruined |= ruined_at == Some(point.ts) && point.equity.to_f64() <= 0.0;
        let value = if ruined { 0.0 } else { point.equity.to_f64() };
        (point.ts, value)
    })
}

/// Equity at the end of each period, starting with the first sample.
fn resample(curve: &[(Timestamp, f64)], length: TimeDelta) -> Vec<f64> {
    let step = length.as_nanos().max(1);
    let (start, mut last) = curve[0];
    let mut out = vec![last];
    let mut boundary = (start.as_nanos().div_euclid(step) + 1) * step;
    for (ts, value) in &curve[1..] {
        while ts.as_nanos() > boundary {
            out.push(last);
            boundary += step;
        }
        last = *value;
    }
    // The final, possibly partial, period.
    if curve.len() > 1 {
        out.push(last);
    }
    out
}

/// Simple returns over fixed periods: the ones the ratios in [`compute`]
/// are based on.
///
/// Every period is counted, so curves over the same span give series of the
/// same length. If the account is ruined, that period returns -100% and
/// every later one 0%. Empty if the account never had any equity.
pub fn period_returns(equity: &[EquityPoint], length: TimeDelta) -> Vec<f64> {
    let curve: Vec<_> = values(equity, ruin(equity)).collect();
    returns_of(&curve, length)
}

fn returns_of(curve: &[(Timestamp, f64)], length: TimeDelta) -> Vec<f64> {
    if curve.first().is_none_or(|(_, value)| *value <= 0.0) {
        return Vec::new();
    }
    resample(curve, length)
        .windows(2)
        .map(|w| if w[0] > 0.0 { w[1] / w[0] - 1.0 } else { 0.0 })
        .collect()
}

fn mean(xs: &[f64]) -> f64 {
    xs.iter().sum::<f64>() / xs.len() as f64
}

/// Sample standard deviation.
fn std_dev(xs: &[f64]) -> f64 {
    let m = mean(xs);
    (xs.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (xs.len() as f64 - 1.0)).sqrt()
}

fn drawdowns(curve: &[(Timestamp, f64)]) -> (f64, TimeDelta) {
    let (mut peak_ts, mut peak) = curve[0];
    let (mut worst, mut longest) = (0.0_f64, TimeDelta::ZERO);
    for &(ts, value) in curve {
        if value >= peak {
            peak = value;
            peak_ts = ts;
        } else {
            if peak > 0.0 {
                worst = worst.max((peak - value) / peak);
            }
            longest = longest.max(ts - peak_ts);
        }
    }
    (worst, longest)
}

/// Computes statistics for an equity curve. Returns `None` if it's empty.
pub fn compute(equity: &[EquityPoint], periods: Periods) -> Option<Metrics> {
    let ruined_at = ruin(equity);
    let curve: Vec<_> = values(equity, ruined_at).collect();
    let (start, initial) = *curve.first()?;
    let (end, last) = *curve.last()?;
    let total_return = if initial > 0.0 {
        last / initial - 1.0
    } else {
        0.0
    };

    let years = (end - start).as_secs_f64() / SECONDS_PER_YEAR;
    let annualized_return =
        (years >= 1.0 / 365.0 && initial > 0.0).then(|| (last / initial).powf(1.0 / years) - 1.0);

    let returns = returns_of(&curve, periods.length);
    let scale = periods.per_year.sqrt();
    // The Sharpe ratio is `None` when returns differ only by rounding.
    let sharpe = tape_stats::sharpe(&returns).map(|s| s * scale);
    let (annualized_volatility, sortino) = if returns.len() >= 2 {
        let downside =
            (returns.iter().map(|r| r.min(0.0).powi(2)).sum::<f64>() / returns.len() as f64).sqrt();
        (
            Some(std_dev(&returns) * scale),
            (downside > 0.0 && sharpe.is_some()).then(|| mean(&returns) / downside * scale),
        )
    } else {
        (None, None)
    };

    let (max_drawdown, max_drawdown_duration) = drawdowns(&curve);
    Some(Metrics {
        start,
        end,
        initial_equity: initial,
        final_equity: equity.last()?.equity.to_f64(),
        total_return,
        ruined_at,
        annualized_return,
        annualized_volatility,
        sharpe,
        sortino,
        max_drawdown,
        max_drawdown_duration,
        periods: returns.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tape_core::Money;

    fn curve(values: &[f64], step: TimeDelta) -> Vec<EquityPoint> {
        let start = Timestamp::from_ymd(2024, 1, 1);
        values
            .iter()
            .enumerate()
            .map(|(i, v)| EquityPoint {
                ts: start + TimeDelta::from_nanos(step.as_nanos() * i as i64),
                equity: Money::from_raw((v * 1e8).round() as i64),
            })
            .collect()
    }

    /// Equal to within one part per million. The test curves store equity
    /// at 10^-8 precision, which perturbs ratios slightly.
    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() <= 1e-6 * a.abs().max(b.abs()).max(1e-3)
    }

    #[test]
    fn flat_curves_have_no_risk() {
        let m = compute(
            &curve(&[100.0; 10], TimeDelta::from_days(1)),
            Periods::DAILY_24_7,
        )
        .unwrap();
        assert_eq!(m.total_return, 0.0);
        assert_eq!(m.max_drawdown, 0.0);
        assert_eq!(m.sharpe, None, "zero volatility has no Sharpe ratio");
        assert_eq!(m.periods, 9);
    }

    #[test]
    fn drawdown_and_its_duration() {
        let m = compute(
            &curve(
                &[100.0, 120.0, 90.0, 110.0, 125.0, 100.0],
                TimeDelta::from_days(1),
            ),
            Periods::DAILY_24_7,
        )
        .unwrap();
        assert!(close(m.max_drawdown, 0.25), "120 -> 90");
        // Below the 125 peak for the last day, and below 120 for two days.
        assert_eq!(m.max_drawdown_duration, TimeDelta::from_days(2));
        assert!(close(m.total_return, 0.0));
    }

    #[test]
    fn sharpe_matches_a_hand_calculation() {
        // Daily returns alternate +2% and -1%.
        let mut values = vec![100.0];
        for i in 0..20 {
            let r = if i % 2 == 0 { 0.02 } else { -0.01 };
            values.push(values.last().unwrap() * (1.0 + r));
        }
        let m = compute(
            &curve(&values, TimeDelta::from_days(1)),
            Periods::DAILY_24_7,
        )
        .unwrap();
        let returns: Vec<f64> = (0..20)
            .map(|i| if i % 2 == 0 { 0.02 } else { -0.01 })
            .collect();
        let expected = mean(&returns) / std_dev(&returns) * 365f64.sqrt();
        assert_eq!(m.periods, 20);
        assert!(
            close(m.sharpe.unwrap(), expected),
            "{} vs {expected}",
            m.sharpe.unwrap()
        );
        let downside = (10.0 * 0.01f64.powi(2) / 20.0).sqrt();
        assert!(close(
            m.sortino.unwrap(),
            mean(&returns) / downside * 365f64.sqrt()
        ));
    }

    #[test]
    fn resamples_intraday_samples_to_periods() {
        // Hourly samples over two days, rising 1 per hour.
        let values: Vec<f64> = (0..=48).map(|h| 100.0 + h as f64).collect();
        let m = compute(
            &curve(&values, TimeDelta::from_hours(1)),
            Periods::DAILY_24_7,
        )
        .unwrap();
        assert_eq!(m.periods, 2);
        assert!(close(m.total_return, 0.48));
        assert!(m.annualized_return.unwrap() > 0.0);
    }

    #[test]
    fn short_runs_are_not_annualized() {
        let m = compute(
            &curve(&[100.0, 101.0], TimeDelta::from_mins(1)),
            Periods::DAILY_24_7,
        )
        .unwrap();
        assert_eq!(m.annualized_return, None);
        assert!(close(m.total_return, 0.01));
    }

    #[test]
    fn steady_growth_has_no_risk_despite_rounding() {
        // 0.1% a day, rounded to 8 decimals: a standard deviation of zero
        // up to rounding, which used to give a Sharpe ratio in the billions.
        let values: Vec<f64> = (0..60).map(|i| 10_000.0 * 1.001f64.powi(i)).collect();
        let m = compute(
            &curve(&values, TimeDelta::from_days(1)),
            Periods::DAILY_24_7,
        )
        .unwrap();
        assert_eq!((m.sharpe, m.sortino), (None, None));
        assert!(m.annualized_volatility.unwrap() < 1e-6);
    }

    #[test]
    fn ruin_is_a_total_loss_and_later_periods_still_count() {
        let mut values = vec![10_000.0, 11_000.0, 12_000.0, 0.0];
        values.extend([0.0; 60]);
        let equity = curve(&values, TimeDelta::from_days(1));
        let m = compute(&equity, Periods::DAILY_24_7).unwrap();
        assert_eq!(m.total_return, -1.0);
        assert_eq!(m.annualized_return, Some(-1.0));
        assert_eq!(m.max_drawdown, 1.0);
        assert_eq!(m.ruined_at, Some(equity[3].ts));
        assert_eq!(m.periods, 63);
        let returns = period_returns(&equity, TimeDelta::from_days(1));
        assert_eq!(returns[2], -1.0);
        assert!(returns[3..].iter().all(|r| *r == 0.0));
        assert!(m.sharpe.unwrap() < 0.0);
    }

    #[test]
    fn a_ruined_account_does_not_come_back() {
        // Equity can pass through zero and recover on paper, because the
        // engine doesn't model margin calls.
        for low in [-500.0, 0.0] {
            let equity = curve(&[1_000.0, low, 2_000.0, 3_000.0], TimeDelta::from_hours(9));
            let m = compute(&equity, Periods::DAILY_24_7).unwrap();
            assert_eq!((m.total_return, m.max_drawdown), (-1.0, 1.0));
            assert_eq!(m.final_equity, 3_000.0, "the record is left as it is");
            assert_eq!(
                period_returns(&equity, TimeDelta::from_days(1)),
                [-1.0, 0.0]
            );
        }
        let unfunded = curve(&[0.0; 5], TimeDelta::from_days(1));
        let m = compute(&unfunded, Periods::DAILY_24_7).unwrap();
        assert_eq!((m.total_return, m.ruined_at, m.periods), (0.0, None, 0));
    }

    #[test]
    fn empty_curves_have_no_metrics() {
        assert_eq!(compute(&[], Periods::DAILY_24_7), None);
    }
}
