//! The Sharpe ratio, how precisely it is known, and how much of it to
//! discount for the number of strategies tried.

use std::f64::consts::{E, EULER_GAMMA};

use serde::{Deserialize, Serialize};

use crate::normal::{norm_cdf, norm_inv};

/// Spread below this fraction of the largest return counts as none at all.
const RELATIVE_TOLERANCE: f64 = 1e-6;

/// Returns smaller than this are rounding, not returns.
const ABSOLUTE_TOLERANCE: f64 = 1e-12;

/// Mean, spread and shape of a return series.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Moments {
    pub periods: usize,
    pub mean: f64,
    /// Sample standard deviation (divides by n - 1).
    pub std_dev: f64,
    /// 0 for a normal distribution; negative if the bad days are the big ones.
    pub skew: f64,
    /// 3 for a normal distribution (this is not excess kurtosis).
    pub kurtosis: f64,
}

/// The largest absolute value.
fn magnitude(xs: &[f64]) -> f64 {
    xs.iter().fold(0.0, |m, x| m.max(x.abs()))
}

/// Whether a spread is just rounding, next to the size of the values it was
/// computed from. Returns that are equal on paper differ in their last few
/// digits once equity has been rounded to a price tick, so `== 0.0` misses
/// them and a riskless series gets a Sharpe ratio in the millions.
pub(crate) fn is_flat(spread: f64, values: &[f64]) -> bool {
    let size = magnitude(values);
    size < ABSOLUTE_TOLERANCE || spread <= RELATIVE_TOLERANCE * size
}

/// Sample mean, standard deviation, skewness and kurtosis. `None` if there
/// are fewer than two returns, or they don't vary (see [`sharpe`]).
pub fn moments(returns: &[f64]) -> Option<Moments> {
    let (mean, std_dev) = mean_and_std_dev(returns)?;
    let n = returns.len() as f64;
    let central = |power: i32| returns.iter().map(|r| (r - mean).powi(power)).sum::<f64>() / n;
    let m2 = central(2);
    Some(Moments {
        periods: returns.len(),
        mean,
        std_dev,
        skew: central(3) / m2.powf(1.5),
        kurtosis: central(4) / (m2 * m2),
    })
}

fn mean_and_std_dev(returns: &[f64]) -> Option<(f64, f64)> {
    if returns.len() < 2 {
        return None;
    }
    let n = returns.len() as f64;
    let mean = returns.iter().sum::<f64>() / n;
    let std_dev = (returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
    // Written this way round so that NaN counts as flat.
    (std_dev.is_finite() && !is_flat(std_dev, returns)).then_some((mean, std_dev))
}

/// Sharpe ratio per period: mean return over its sample standard deviation,
/// with a risk-free rate of zero.
///
/// `None` if there are fewer than two returns, or if they don't vary: a
/// standard deviation at or below one millionth of the largest return is
/// treated as zero. (Sharpe, 1966, "Mutual fund performance".)
pub fn sharpe(returns: &[f64]) -> Option<f64> {
    mean_and_std_dev(returns).map(|(mean, std_dev)| mean / std_dev)
}

/// Converts a per-period Sharpe ratio, or anything in the same units (a
/// standard error, a threshold, an interval bound), to annual:
/// `value * sqrt(periods_per_year)`.
///
/// Assumes returns are uncorrelated from one period to the next. If they
/// aren't, the factor is different (Lo, 2002, "The statistics of Sharpe
/// ratios", equation 20).
pub fn annualize_sharpe(per_period: f64, periods_per_year: f64) -> f64 {
    per_period * periods_per_year.sqrt()
}

/// `1 - skew * S + (kurtosis - 1) / 4 * S^2`: the variance of an estimated
/// Sharpe ratio, times the number of periods.
fn sharpe_variance_factor(sharpe: f64, m: &Moments) -> Option<f64> {
    let factor = 1.0 - m.skew * sharpe + (m.kurtosis - 1.0) / 4.0 * sharpe * sharpe;
    (factor > 0.0).then_some(factor)
}

/// Standard error of the per-period Sharpe ratio:
///
/// `sqrt((1 - skew * S + (kurtosis - 1) / 4 * S^2) / (n - 1))`
///
/// For normal returns and a small S this is close to `1 / sqrt(n)`, so a year
/// of daily data pins an annual Sharpe ratio down to about ±1 and no better.
///
/// Assumes returns are independent of each other and their distribution
/// doesn't change; they needn't be normal. It is a large-sample formula:
/// don't lean on it under about 30 periods, or for a series dominated by a
/// few returns. `None` under three periods or without variance.
///
/// Lo (2002), "The statistics of Sharpe ratios", for normal returns; Mertens
/// (2002), "Comments on variance of the IID estimator in Lo", for the skew
/// and kurtosis terms.
pub fn sharpe_std_error(returns: &[f64]) -> Option<f64> {
    if returns.len() < 3 {
        return None;
    }
    let m = moments(returns)?;
    let factor = sharpe_variance_factor(m.mean / m.std_dev, &m)?;
    Some((factor / (returns.len() as f64 - 1.0)).sqrt())
}

#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Interval {
    pub low: f64,
    pub high: f64,
}

/// Two-sided confidence interval for the per-period Sharpe ratio, for
/// example at `confidence` 0.95: `S ± z * standard error`. Assumptions are
/// those of [`sharpe_std_error`]. It doesn't allow for having picked this
/// strategy out of many; see [`luck`](crate::luck).
pub fn sharpe_interval(returns: &[f64], confidence: f64) -> Option<Interval> {
    if !(confidence > 0.0 && confidence < 1.0) {
        return None;
    }
    let (s, error) = (sharpe(returns)?, sharpe_std_error(returns)?);
    let z = norm_inv(0.5 + confidence / 2.0);
    Some(Interval {
        low: s - z * error,
        high: s + z * error,
    })
}

/// The probabilistic Sharpe ratio: how confident the data makes us that the
/// true per-period Sharpe ratio is above `benchmark`,
///
/// `Phi((S - benchmark) * sqrt(n - 1) / sqrt(1 - skew * S + (kurtosis - 1) / 4 * S^2))`
///
/// `sharpe` is the observed per-period ratio, normally `sharpe(returns)`.
/// Read it as one minus the p-value of a one-sided test. It is **not** the
/// probability that the strategy has an edge, which would also depend on how
/// common real edges are. Assumptions are those of [`sharpe_std_error`].
///
/// Bailey and López de Prado (2012), "The Sharpe ratio efficient frontier".
pub fn probabilistic_sharpe(sharpe: f64, returns: &[f64], benchmark: f64) -> Option<f64> {
    if returns.len() < 3 {
        return None;
    }
    let factor = sharpe_variance_factor(sharpe, &moments(returns)?)?;
    let n = returns.len() as f64;
    Some(norm_cdf(
        (sharpe - benchmark) * (n - 1.0).sqrt() / factor.sqrt(),
    ))
}

/// How much a per-period Sharpe ratio varies by sampling error alone when
/// the true ratio is zero: `1 / (n - 1)`. This is the variance to give
/// [`expected_max_sharpe`] and [`deflated_sharpe`] when the question is "what
/// would luck do?".
///
/// The spread of the trials' own Sharpe ratios is often used instead. That
/// only works if every trial is skill-less. When some lose steadily to fees,
/// their real differences are counted as luck and the threshold comes out
/// far too high.
pub fn null_sharpe_variance(periods: usize) -> f64 {
    if periods < 2 {
        return 0.0;
    }
    1.0 / (periods as f64 - 1.0)
}

/// The Sharpe ratio the best of `trials` strategies would be expected to
/// reach by luck, if none had any skill and their Sharpe ratios varied with
/// variance `sharpe_variance`:
///
/// `sqrt(V) * ((1 - g) * Phi^-1(1 - 1/N) + g * Phi^-1(1 - 1/(N * e)))`
///
/// where g is the Euler-Mascheroni constant. Assumes the trials are
/// independent. Similar strategies are not, so with correlated trials this
/// is too high; [`luck`](crate::luck) handles that. The formula is an
/// approximation for large N: about 2.5% high at N = 5 and under 1% beyond
/// N = 100.
///
/// Bailey and López de Prado (2014), "The deflated Sharpe ratio".
pub fn expected_max_sharpe(trials: usize, sharpe_variance: f64) -> f64 {
    if trials < 2 || sharpe_variance <= 0.0 {
        return 0.0;
    }
    let n = trials as f64;
    sharpe_variance.sqrt()
        * ((1.0 - EULER_GAMMA) * norm_inv(1.0 - 1.0 / n)
            + EULER_GAMMA * norm_inv(1.0 - 1.0 / (n * E)))
}

/// The deflated Sharpe ratio: [`probabilistic_sharpe`] measured against
/// [`expected_max_sharpe`]. High values mean the best strategy did better
/// than the average best of `trials` lucky ones.
///
/// It is **not** the probability that the edge is real: a skill-less best
/// strategy scores about 0.5. For `sharpe_variance`, see
/// [`null_sharpe_variance`].
///
/// Bailey and López de Prado (2014), "The deflated Sharpe ratio".
pub fn deflated_sharpe(
    sharpe: f64,
    returns: &[f64],
    trials: usize,
    sharpe_variance: f64,
) -> Option<f64> {
    probabilistic_sharpe(
        sharpe,
        returns,
        expected_max_sharpe(trials, sharpe_variance),
    )
}

/// How many periods it takes before the observed Sharpe ratio is
/// significantly above `benchmark` at the given one-sided `confidence`, if
/// the ratio, skew and kurtosis stay as observed:
///
/// `1 + (1 - skew * S + (kurtosis - 1) / 4 * S^2) * (z / (S - benchmark))^2`
///
/// `None` if the observed ratio isn't above `benchmark`: no record is long
/// enough. Assumptions are those of [`sharpe_std_error`].
///
/// Bailey and López de Prado (2012), "The Sharpe ratio efficient frontier".
pub fn min_track_record_length(returns: &[f64], benchmark: f64, confidence: f64) -> Option<f64> {
    if returns.len() < 3 || !(confidence > 0.5 && confidence < 1.0) {
        return None;
    }
    let m = moments(returns)?;
    let s = m.mean / m.std_dev;
    if s <= benchmark {
        return None;
    }
    let factor = sharpe_variance_factor(s, &m)?;
    Some(1.0 + factor * (norm_inv(confidence) / (s - benchmark)).powi(2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Rng, testing::noise};

    fn close(a: f64, b: f64, tolerance: f64) -> bool {
        (a - b).abs() < tolerance
    }

    /// Alternating returns: mean 0.001, spread 0.01, no skew, kurtosis 1.
    fn alternating(n: usize) -> Vec<f64> {
        (0..n)
            .map(|i| if i % 2 == 0 { 0.011 } else { -0.009 })
            .collect()
    }

    #[test]
    fn sharpe_matches_a_hand_calculation() {
        // Mean 2, sample variance ((1 + 0 + 1) / 2) = 1.
        assert_eq!(sharpe(&[1.0, 2.0, 3.0]), Some(2.0));
        assert_eq!(annualize_sharpe(0.5, 4.0), 1.0);
        let m = moments(&alternating(100)).unwrap();
        assert!(close(m.skew, 0.0, 1e-9) && close(m.kurtosis, 1.0, 1e-9));
    }

    #[test]
    fn returns_that_only_differ_by_rounding_have_no_sharpe() {
        // 0.1% a day on an account rounded to 8 decimals.
        let mut equity = 10_000.0_f64;
        let returns: Vec<f64> = (0..60)
            .map(|_| {
                let next = (equity * 1.001 * 1e8).round() / 1e8;
                let r = next / equity - 1.0;
                equity = next;
                r
            })
            .collect();
        assert!(
            returns.windows(2).any(|w| w[0] != w[1]),
            "the returns do differ in their last digits"
        );
        assert_eq!(sharpe(&returns), None);
        assert_eq!(sharpe_std_error(&returns), None);
        assert_eq!(sharpe(&[0.0; 10]), None);
        assert_eq!(sharpe(&[0.01]), None);
        assert_eq!(sharpe(&[0.01, f64::NAN, 0.02]), None);
        // Small but real variation still counts, however it is scaled.
        for scale in [1.0, 1e-5] {
            let returns: Vec<f64> = alternating(50).iter().map(|r| r * scale).collect();
            assert!(sharpe(&returns).is_some());
        }
    }

    #[test]
    fn standard_error_matches_closed_forms() {
        // Kurtosis 1 and no skew: the formula reduces to 1 / sqrt(n - 1).
        let error = sharpe_std_error(&alternating(101)[..100]).unwrap();
        assert!(close(error, 1.0 / 99f64.sqrt(), 1e-9), "{error}");
        // Normal returns: sqrt((1 + S^2 / 2) / (n - 1)) (Lo, 2002).
        let returns = noise(&mut Rng::new(1), 20_000, 0.5, 1.0);
        let s = sharpe(&returns).unwrap();
        let lo = ((1.0 + s * s / 2.0) / 19_999.0).sqrt();
        assert!(close(sharpe_std_error(&returns).unwrap() / lo, 1.0, 0.02));
    }

    #[test]
    fn standard_error_and_interval_match_simulation() {
        // Skewed, fat-tailed returns: mostly small gains, sometimes a crash.
        let mut rng = Rng::new(7);
        let mut draw = |n: usize| -> Vec<f64> {
            let calm = noise(&mut rng, n, 0.002, 0.01);
            calm.iter()
                .map(|r| if rng.uniform() < 0.05 { r - 0.02 } else { *r })
                .collect()
        };
        let long = sharpe(&draw(400_000)).unwrap();
        let (runs, n) = (2_000, 250);
        let (mut estimates, mut errors, mut covered) = (Vec::new(), 0.0, 0);
        for _ in 0..runs {
            let returns = draw(n);
            estimates.push(sharpe(&returns).unwrap());
            errors += sharpe_std_error(&returns).unwrap() / runs as f64;
            let interval = sharpe_interval(&returns, 0.9).unwrap();
            covered += usize::from(interval.low < long && long < interval.high);
        }
        let spread = moments(&estimates).unwrap().std_dev;
        assert!(close(errors / spread, 1.0, 0.1), "{errors} vs {spread}");
        let coverage = covered as f64 / runs as f64;
        assert!(close(coverage, 0.9, 0.03), "{coverage}");
    }

    #[test]
    fn expected_max_matches_simulation() {
        assert_eq!(expected_max_sharpe(1, 0.01), 0.0);
        let mut rng = Rng::new(3);
        for trials in [5, 50, 200] {
            let runs = 4_000;
            let mean = (0..runs)
                .map(|_| {
                    noise(&mut rng, trials, 0.0, 1.0)
                        .into_iter()
                        .fold(f64::MIN, f64::max)
                })
                .sum::<f64>()
                / f64::from(runs);
            let formula = expected_max_sharpe(trials, 1.0);
            assert!(
                close(formula, mean, 0.05),
                "N = {trials}: {formula} vs {mean}"
            );
        }
        assert!(close(expected_max_sharpe(1_000, 1.0), 3.25, 0.05));
    }

    #[test]
    fn deflating_for_many_trials_lowers_confidence() {
        // Two years of daily returns at 0.1 a day, about 1.9 a year.
        let returns = alternating(730);
        let alone = probabilistic_sharpe(0.1, &returns, 0.0).unwrap();
        let deflated = deflated_sharpe(0.1, &returns, 200, null_sharpe_variance(730)).unwrap();
        assert!(alone > 0.99, "{alone}");
        assert!(
            deflated < 0.6,
            "a Sharpe this size is about what 200 tries produce: {deflated}"
        );
    }

    #[test]
    fn a_minimum_length_record_is_just_long_enough() {
        // At the length it returns, the probabilistic Sharpe ratio equals
        // the confidence asked for.
        let returns = alternating(400);
        let length = min_track_record_length(&returns, 0.0, 0.95).unwrap();
        let s = sharpe(&returns).unwrap();
        assert!(close(norm_cdf(s * (length - 1.0).sqrt()), 0.95, 1e-3));
        assert!(close(length, 1.0 + (1.644_85 / s).powi(2), 1.0));
        assert_eq!(min_track_record_length(&returns, s + 0.01, 0.95), None);
    }
}
