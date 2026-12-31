//! Does any of many strategies beat a benchmark?

use serde::{Deserialize, Serialize};

use crate::sharpe::is_flat;
use crate::{BootstrapConfig, Excluded, StationaryBootstrap, StatsError, check, screen};

/// The result of [`spa`]. Differences are per period.
///
/// Every p-value answers: if no strategy beat the benchmark on average, how
/// often would the best of them look at least this good?
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Spa {
    /// Position of the series with the highest studentised excess return.
    pub best: usize,
    /// Its average return minus the benchmark's.
    pub best_excess: f64,
    /// That difference in standard errors, or zero if it's negative.
    pub statistic: f64,
    /// Hansen's consistent p-value: the one to quote.
    pub p_value: f64,
    /// Lower and upper bounds on it, from treating the strategies that did
    /// worse than the benchmark as truly worse, or as just as good.
    pub p_lower: f64,
    pub p_upper: f64,
    /// White's Reality Check p-value, which compares unstudentised returns
    /// and assumes the worst case, so poor and volatile strategies in the
    /// set make it larger.
    pub reality_check_p_value: f64,
    pub included: Vec<usize>,
    pub excluded: Vec<Excluded>,
    pub periods: usize,
}

/// Hansen's test for superior predictive ability, and White's Reality Check.
///
/// For each series let `d_k = r_k - benchmark`. The statistic is
///
/// `T = max(0, max over k of sqrt(n) * mean(d_k) / w_k)`
///
/// where `w_k^2` is the variance of `sqrt(n) * mean(d_k)` under the
/// stationary bootstrap (computed exactly, not by simulation). Its
/// distribution when no strategy is better comes from resampling all series
/// together, recentred by `g(mean(d_k))`:
///
/// - upper bound: `g(x) = x`
/// - consistent: `g(x) = x` if `sqrt(n) * x / w >= -sqrt(2 ln ln n)`, else 0,
///   so strategies clearly worse than the benchmark stop counting
/// - lower bound: `g(x) = max(x, 0)`
///
/// This compares **average return**, not risk-adjusted return. A strategy
/// that holds half as much of a rising market loses to it by construction.
/// To test for return beyond market exposure, pass each strategy's
/// [`MarketModel::hedged`](crate::MarketModel::hedged) returns and a
/// benchmark of zeros.
///
/// A large p-value means no strategy was shown to be better. It doesn't show
/// that none is: over short records the test has little power.
///
/// Activity is judged on the returns passed in. Hedged returns are non-zero
/// on every day the benchmark moves, so apply the activity rule to the
/// original returns first if you want the same trials here as in
/// [`luck`](crate::luck).
///
/// Hansen (2005), "A test for superior predictive ability"; White (2000), "A
/// reality check for data snooping".
pub fn spa(
    series: &[&[f64]],
    benchmark: &[f64],
    config: &BootstrapConfig,
) -> Result<Spa, StatsError> {
    config.check()?;
    // Below 16 periods ln ln n is too small to mean anything.
    let n = check(series, 16)?;
    if benchmark.len() != n {
        return Err(StatsError::UnequalLengths);
    }
    check(&[benchmark], 16)?;

    let excess: Vec<Vec<f64>> = series
        .iter()
        .map(|returns| returns.iter().zip(benchmark).map(|(r, b)| r - b).collect())
        .collect();
    let restart = 1.0 / config.mean_block;
    let spreads: Vec<f64> = excess
        .iter()
        .map(|d| bootstrap_std_dev(d, restart))
        .collect();
    let (included, excluded) = screen(series, &config.activity, |i| {
        !is_flat(spreads[i], &excess[i])
    });

    struct Candidate<'a> {
        excess: &'a [f64],
        mean: f64,
        /// sqrt(n) over the spread: turns a mean into a t-statistic.
        studentize: f64,
        /// Recentring for the lower, consistent and upper versions.
        centres: [f64; 3],
    }
    let periods = n as f64;
    let threshold = -(2.0 * periods.ln().ln()).sqrt();
    let candidates: Vec<Candidate<'_>> = included
        .iter()
        .map(|&i| {
            let mean = excess[i].iter().sum::<f64>() / periods;
            let studentize = periods.sqrt() / spreads[i];
            let consistent = if mean * studentize >= threshold {
                mean
            } else {
                0.0
            };
            Candidate {
                excess: &excess[i],
                mean,
                studentize,
                centres: [mean.max(0.0), consistent, mean],
            }
        })
        .collect();
    let (best, leader) = included
        .iter()
        .zip(&candidates)
        .max_by(|(_, a), (_, b)| (a.mean * a.studentize).total_cmp(&(b.mean * b.studentize)))
        .ok_or(StatsError::NothingToTest)?;
    let statistic = (leader.mean * leader.studentize).max(0.0);
    let best_mean = candidates.iter().map(|c| c.mean).fold(f64::MIN, f64::max);

    let mut bootstrap = StationaryBootstrap::new(n, config.mean_block, config.seed);
    let mut weights = vec![0.0; n];
    let mut as_extreme = [0usize; 3];
    let mut reality_check = 0;
    for _ in 0..config.resamples {
        bootstrap.draw_weights(&mut weights);
        let mut maxima = [0.0_f64; 3];
        let mut largest_mean = f64::MIN;
        for c in &candidates {
            let sum: f64 = weights.iter().zip(c.excess).map(|(w, d)| w * d).sum();
            let mean = sum / periods;
            for (max, centre) in maxima.iter_mut().zip(c.centres) {
                *max = max.max((mean - centre) * c.studentize);
            }
            largest_mean = largest_mean.max(mean - c.mean);
        }
        for (count, max) in as_extreme.iter_mut().zip(maxima) {
            *count += usize::from(max >= statistic);
        }
        reality_check += usize::from(largest_mean >= best_mean);
    }
    let [p_lower, p_value, p_upper] = as_extreme.map(|count| config.p_value(count));
    let (best, best_excess) = (*best, leader.mean);
    Ok(Spa {
        best,
        best_excess,
        statistic,
        p_value,
        p_lower,
        p_upper,
        reality_check_p_value: config.p_value(reality_check),
        included,
        excluded,
        periods: n,
    })
}

/// Standard deviation of `sqrt(n)` times the mean under the stationary
/// bootstrap (Politis and Romano, 1994, lemma 1):
///
/// `g_0 + 2 * sum over i of ((1 - i/n)(1 - q)^i + (i/n)(1 - q)^(n - i)) * g_i`
///
/// with `g_i` the autocovariances and `q` the chance of starting a new block.
fn bootstrap_std_dev(values: &[f64], restart: f64) -> f64 {
    let n = values.len();
    let periods = n as f64;
    let mean = values.iter().sum::<f64>() / periods;
    let d: Vec<f64> = values.iter().map(|v| v - mean).collect();
    let keep = 1.0 - restart;
    let mut variance = d.iter().map(|x| x * x).sum::<f64>() / periods;
    for lag in 1..n {
        let share = lag as f64 / periods;
        let kernel = (1.0 - share) * keep.powi(lag as i32) + share * keep.powi((n - lag) as i32);
        if kernel < 1e-12 {
            continue;
        }
        let covariance = d.iter().zip(&d[lag..]).map(|(a, b)| a * b).sum::<f64>() / periods;
        variance += 2.0 * kernel * covariance;
    }
    variance.max(0.0).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{assert_uniform, noise, slices};
    use crate::{Rng, moments};

    fn config(resamples: usize, mean_block: f64) -> BootstrapConfig {
        BootstrapConfig {
            resamples,
            mean_block,
            ..BootstrapConfig::default()
        }
    }

    #[test]
    fn the_exact_bootstrap_variance_matches_simulation() {
        // Strongly autocorrelated, so the block length matters.
        let mut last = 0.0;
        let series: Vec<f64> = noise(&mut Rng::new(20), 200, 0.0, 1.0)
            .iter()
            .map(|e| {
                last = 0.6 * last + e;
                last
            })
            .collect();
        let mut bootstrap = StationaryBootstrap::new(200, 8.0, 3);
        let means: Vec<f64> = (0..8_000)
            .map(|_| {
                let sum: f64 = bootstrap.draw().iter().map(|&i| series[i]).sum();
                sum / 200f64.sqrt()
            })
            .collect();
        let simulated = moments(&means).unwrap().std_dev;
        let exact = bootstrap_std_dev(&series, 1.0 / 8.0);
        assert!(
            (simulated / exact - 1.0).abs() < 0.03,
            "{simulated} {exact}"
        );
    }

    #[test]
    fn p_values_are_uniform_when_every_strategy_equals_the_benchmark() {
        let mut rng = Rng::new(21);
        let results: Vec<Spa> = (0..300)
            .map(|_| {
                let benchmark = noise(&mut rng, 120, 0.001, 0.01);
                let series: Vec<Vec<f64>> =
                    (0..5).map(|_| noise(&mut rng, 120, 0.001, 0.01)).collect();
                spa(&slices(&series), &benchmark, &config(199, 2.0)).unwrap()
            })
            .collect();
        assert_uniform(&results.iter().map(|r| r.p_upper).collect::<Vec<_>>());
        assert_uniform(
            &results
                .iter()
                .map(|r| r.reality_check_p_value)
                .collect::<Vec<_>>(),
        );
        for r in &results {
            assert!(r.p_lower <= r.p_value && r.p_value <= r.p_upper);
        }
    }

    #[test]
    fn a_strategy_better_than_the_benchmark_is_found() {
        let mut rng = Rng::new(22);
        let benchmark = noise(&mut rng, 500, 0.001, 0.01);
        // Better by 0.2 standard deviations a day, among many that are
        // clearly worse.
        let mut series: Vec<Vec<f64>> =
            (0..30).map(|_| noise(&mut rng, 500, -0.01, 0.03)).collect();
        series.push(benchmark.iter().map(|b| b + 0.002).collect());
        for (r, e) in series[30].iter_mut().zip(noise(&mut rng, 500, 0.0, 0.01)) {
            *r += e;
        }
        let result = spa(&slices(&series), &benchmark, &config(1_000, 5.0)).unwrap();
        assert_eq!(result.best, 30);
        assert!(result.p_value < 0.01, "{result:?}");
        assert!(result.best_excess > 0.001);
        assert!(
            result.reality_check_p_value > result.p_value,
            "poor, volatile strategies blunt the Reality Check: {result:?}"
        );
    }

    #[test]
    fn strategies_worse_than_the_benchmark_are_never_significant() {
        let mut rng = Rng::new(23);
        let benchmark = noise(&mut rng, 300, 0.005, 0.01);
        let series: Vec<Vec<f64>> = (0..10)
            .map(|_| noise(&mut rng, 300, -0.005, 0.01))
            .collect();
        let result = spa(&slices(&series), &benchmark, &config(300, 5.0)).unwrap();
        assert_eq!(result.statistic, 0.0);
        assert_eq!(result.p_value, 1.0);
        assert!(result.best_excess < 0.0);
    }

    #[test]
    fn a_copy_of_the_benchmark_is_excluded() {
        let mut rng = Rng::new(24);
        let benchmark = noise(&mut rng, 100, 0.0, 0.01);
        let other = noise(&mut rng, 100, 0.0, 0.01);
        let result = spa(&[&benchmark, &other], &benchmark, &config(100, 5.0)).unwrap();
        assert_eq!(result.included, [1]);
        assert_eq!(
            spa(&[&other], &benchmark[..50], &config(100, 5.0)),
            Err(StatsError::UnequalLengths)
        );
    }
}
