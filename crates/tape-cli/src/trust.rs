//! How far to trust one backtest: what the execution assumptions cost, how
//! uncertain the result is, whether it beats simply holding the asset, and
//! whether luck explains it. The verdict comes from fixed rules, so the same
//! numbers always get the same answer.

use serde::Serialize;
use tape_metrics::Periods;
use tape_stats::{
    ActivityRule, Interval, annualize_sharpe, deflated_sharpe, expected_max_sharpe, market_model,
    min_track_record_length, newey_west_lags, null_sharpe_variance, sharpe, sharpe_interval,
};

use crate::run::pct;

/// How sure a claim has to be.
const CONFIDENCE: f64 = 0.95;

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The result itself is no better than holding the asset.
    No,
    /// It looks better, but not by enough to rule out chance.
    NotYet,
    /// It beats holding the asset, luck and its own uncertainty.
    SoFar,
}

/// Everything per year, from returns over fixed periods.
#[derive(Clone, Debug, Serialize)]
pub struct Trust {
    pub verdict: Verdict,
    pub reasons: Vec<String>,
    /// How many strategies or settings were tried, as declared by the user.
    pub trials: usize,
    pub periods: usize,
    pub active_periods: usize,
    pub sharpe: Option<f64>,
    pub sharpe_interval: Option<Interval>,
    /// Return beyond what its exposure to the asset explains.
    pub alpha: Option<f64>,
    pub alpha_interval: Option<Interval>,
    pub beta: Option<f64>,
    /// Sharpe ratio the best of `trials` tries reaches by luck, on average.
    pub luck_sharpe: f64,
    /// Confidence that the true Sharpe ratio beats that.
    pub beats_luck: Option<f64>,
    /// Periods needed before a Sharpe ratio this high is convincing.
    pub periods_needed: Option<f64>,
}

/// Judges a strategy's returns against the returns of holding the asset over
/// the same periods.
pub fn assess(returns: &[f64], holding: &[f64], trials: usize, periods: Periods) -> Trust {
    let n = returns.len();
    let annual = |per_period: f64| annualize_sharpe(per_period, periods.per_year);
    let trials = trials.max(1);
    let variance = null_sharpe_variance(n);
    let luck = expected_max_sharpe(trials, variance);
    let observed = sharpe(returns);
    let model = market_model(returns, holding, newey_west_lags(n));
    let scaled = |i: Interval| Interval {
        low: i.low * periods.per_year,
        high: i.high * periods.per_year,
    };
    let rule = ActivityRule::default();

    let mut trust = Trust {
        verdict: Verdict::NotYet,
        reasons: Vec::new(),
        trials,
        periods: n,
        active_periods: rule.active_periods(returns),
        sharpe: observed.map(annual),
        sharpe_interval: sharpe_interval(returns, CONFIDENCE).map(|i| Interval {
            low: annual(i.low),
            high: annual(i.high),
        }),
        alpha: model.as_ref().map(|m| m.alpha * periods.per_year),
        alpha_interval: model.as_ref().map(|m| scaled(m.alpha_interval(CONFIDENCE))),
        beta: model.as_ref().map(|m| m.beta),
        luck_sharpe: annual(luck),
        beats_luck: observed.and_then(|s| deflated_sharpe(s, returns, trials, variance)),
        periods_needed: min_track_record_length(returns, luck, CONFIDENCE),
    };

    let mut no = Vec::new();
    match trust.sharpe {
        None => no.push("its value never changed, so there is nothing to judge".to_owned()),
        Some(s) if s <= 0.0 => no.push("it lost money, or made none, for the risk it took".into()),
        Some(_) => {}
    }
    if trust.sharpe.is_some_and(|s| s > 0.0) && trust.alpha.is_some_and(|a| a <= 0.0) {
        no.push("its return is no more than its exposure to the asset explains".into());
    }
    if !no.is_empty() {
        trust.verdict = Verdict::No;
        trust.reasons = no;
        return trust;
    }

    let mut doubts = Vec::new();
    if trust.active_periods < rule.min_active_periods {
        doubts.push(format!(
            "it was only active in {} periods; {} is the least worth testing",
            trust.active_periods, rule.min_active_periods
        ));
    }
    if trust.alpha_interval.is_none_or(|i| i.low <= 0.0) {
        doubts.push("its lead over holding the asset could be chance".into());
    }
    if trust.beats_luck.is_none_or(|p| p < CONFIDENCE) {
        doubts.push(if trials == 1 {
            "its Sharpe ratio could be chance".into()
        } else {
            format!("the best of {trials} tries could look this good by luck")
        });
    }
    if doubts.is_empty() {
        trust.verdict = Verdict::SoFar;
        trust.reasons.push(format!(
            "it beats holding the asset and luck, each with {:.0}% confidence",
            CONFIDENCE * 100.0
        ));
    } else {
        trust.reasons = doubts;
    }
    trust
}

impl Trust {
    /// Prints the assessment. `naive` is the total return the same strategy
    /// shows under naive execution, if that was run too.
    pub fn print(&self, realistic: Option<f64>, naive: Option<f64>) {
        let row = |name: &str, value: String| println!("  {name:<20}{value}");
        println!("How far to trust this");
        if let (Some(naive), Some(realistic)) = (naive, realistic) {
            row(
                "execution",
                format!(
                    "{} becomes {} once fees, slippage and volume limits apply",
                    pct(naive),
                    pct(realistic)
                ),
            );
        }
        if let (Some(s), Some(i)) = (self.sharpe, self.sharpe_interval) {
            row(
                "sharpe ratio",
                format!(
                    "{s:.2}, but anywhere from {:.2} to {:.2} fits {} daily returns",
                    i.low, i.high, self.periods
                ),
            );
        }
        if let (Some(a), Some(i), Some(b)) = (self.alpha, self.alpha_interval, self.beta) {
            // Over a short run a yearly rate can be absurd, so say it per day.
            let (scale, unit) = if a.abs() > 1.0 {
                (1.0 / 365.0, "a day")
            } else {
                (1.0, "a year")
            };
            row(
                "beyond holding",
                format!(
                    "{} {unit} ({} to {}), on top of {b:.2}x the asset's own moves",
                    pct(a * scale),
                    pct(i.low * scale),
                    pct(i.high * scale)
                ),
            );
        }
        if self.trials > 1 {
            row(
                "luck",
                format!(
                    "the best of {} tries averages a Sharpe ratio of {:.2} with no edge at all",
                    self.trials, self.luck_sharpe
                ),
            );
        }
        if self.verdict == Verdict::NotYet
            && let Some(needed) = self.periods_needed.filter(|n| *n > self.periods as f64)
        {
            row(
                "data needed",
                format!("about {needed:.0} days at this Sharpe ratio to be convincing"),
            );
        }
        let answer = match self.verdict {
            Verdict::No => "No",
            Verdict::NotYet => "Not yet",
            Verdict::SoFar => "So far, yes",
        };
        row("verdict", format!("{answer}: {}", self.reasons.join("; ")));
        if self.trials == 1 {
            println!(
                "  Tried other settings first? Say how many with --trials: it changes the answer."
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tape_stats::{Rng, norm_inv};

    const DAILY: Periods = Periods::DAILY_24_7;

    fn noise(seed: u64, n: usize, mean: f64, sd: f64) -> Vec<f64> {
        let mut rng = Rng::new(seed);
        (0..n)
            .map(|_| mean + sd * norm_inv(rng.uniform().clamp(1e-12, 1.0 - 1e-12)))
            .collect()
    }

    #[test]
    fn holding_the_asset_is_not_an_edge_over_holding_the_asset() {
        let market = noise(1, 730, 0.004, 0.02);
        let half: Vec<f64> = market.iter().map(|r| r * 0.5).collect();
        let trust = assess(&half, &market, 1, DAILY);
        assert!(trust.sharpe.unwrap() > 1.0, "the market did well");
        assert!((trust.beta.unwrap() - 0.5).abs() < 1e-9);
        assert_ne!(trust.verdict, Verdict::SoFar);
    }

    #[test]
    fn a_losing_strategy_gets_a_no() {
        let market = noise(2, 365, 0.001, 0.02);
        let trust = assess(&noise(3, 365, -0.005, 0.01), &market, 1, DAILY);
        assert_eq!(trust.verdict, Verdict::No);
    }

    #[test]
    fn a_strong_steady_edge_is_believed_until_it_was_one_of_many_tries() {
        let market = noise(4, 730, 0.0, 0.02);
        let edge = noise(5, 730, 0.0011, 0.01);
        let alone = assess(&edge, &market, 1, DAILY);
        assert_eq!(alone.verdict, Verdict::SoFar, "{alone:?}");
        let picked = assess(&edge, &market, 5_000, DAILY);
        assert_eq!(picked.verdict, Verdict::NotYet, "{picked:?}");
        assert!(picked.luck_sharpe > 1.5);
    }

    #[test]
    fn noise_is_rarely_believed() {
        let believed = (0..400)
            .filter(|i| {
                let market = noise(1_000 + i, 365, 0.0005, 0.02);
                let returns = noise(9_000 + i, 365, 0.0, 0.01);
                assess(&returns, &market, 1, DAILY).verdict == Verdict::SoFar
            })
            .count();
        // At most one in twenty, give or take sampling error.
        assert!(believed <= 32, "{believed} of 400");
    }

    #[test]
    fn nothing_to_judge_is_not_a_pass() {
        let market = noise(6, 100, 0.001, 0.02);
        assert_eq!(assess(&[0.0; 100], &market, 1, DAILY).verdict, Verdict::No);
        assert_ne!(assess(&[], &[], 1, DAILY).verdict, Verdict::SoFar);
    }
}
