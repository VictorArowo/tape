//! What the best of many strategies looks like when none of them has an
//! edge.

use serde::{Deserialize, Serialize};

use crate::sharpe::is_flat;
use crate::{
    BootstrapConfig, Excluded, Interval, StationaryBootstrap, StatsError, check, screen, sharpe,
};

/// The result of [`luck`]. Sharpe ratios are per period.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Luck {
    /// Position of the included series with the highest Sharpe ratio.
    pub best: usize,
    pub best_sharpe: f64,
    /// Average Sharpe ratio of the best series when none has an edge.
    pub mean: f64,
    /// The best series beats this only 5% of the time by luck.
    pub p95: f64,
    /// How often luck alone does at least as well as the observed best.
    pub p_value: f64,
    /// Middle 90% of what luck produces.
    pub range: Interval,
    /// Positions of the series tested.
    pub included: Vec<usize>,
    pub excluded: Vec<Excluded>,
    pub periods: usize,
}

/// The distribution of the best Sharpe ratio among several strategies, if
/// none of them had an edge.
///
/// Each series has its own mean subtracted, which removes any edge (and any
/// steady loss) but keeps its volatility, tails and correlation with the
/// others. Each stationary-bootstrap resample then applies the *same*
/// resampled periods to every series and records the best Sharpe ratio:
///
/// `max over k of mean*(d_k) / sd*(d_k)`, where `d_k = r_k - mean(r_k)`
///
/// Because correlation is kept, near-copies of one strategy count as about
/// one try rather than many, which [`expected_max_sharpe`] can't do.
///
/// "No edge" here means a true mean return of zero, so in a rising market
/// simply being invested counts as beating it. To ask whether a strategy
/// beats the market, use [`spa`](crate::spa).
///
/// Pass every strategy tried, not only those that looked promising: leaving
/// some out makes luck look weaker than it was. Series that fail
/// `config.activity` are listed in [`Luck::excluded`]. If the best-looking
/// strategy is excluded, this says nothing about it.
///
/// The idea follows White (2000), "A reality check for data snooping", with
/// Politis and Romano's (1994) stationary bootstrap, applied to the Sharpe
/// ratio.
///
/// [`expected_max_sharpe`]: crate::expected_max_sharpe
pub fn luck(series: &[&[f64]], config: &BootstrapConfig) -> Result<Luck, StatsError> {
    config.check()?;
    let n = check(series, 3)?;
    let sharpes: Vec<Option<f64>> = series.iter().map(|returns| sharpe(returns)).collect();
    let (included, excluded) = screen(series, &config.activity, |i| sharpes[i].is_some());
    let (best, best_sharpe) = included
        .iter()
        .filter_map(|&i| Some((i, sharpes[i]?)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .ok_or(StatsError::NothingToTest)?;

    let periods = n as f64;
    // Scaling each demeaned series to unit variance changes no Sharpe ratio,
    // and makes the floor on the resampled variance the same for all.
    let null: Vec<Vec<f64>> = included.iter().map(|&i| standardize(series[i])).collect();
    let floor = config.min_std_dev_ratio.powi(2);
    let mut bootstrap = StationaryBootstrap::new(n, config.mean_block, config.seed);
    let mut weights = vec![0.0; n];
    let mut maxima: Vec<f64> = (0..config.resamples)
        .map(|_| {
            bootstrap.draw_weights(&mut weights);
            null.iter()
                .map(|z| {
                    let (mut sum, mut squares) = (0.0, 0.0);
                    for (w, z) in weights.iter().zip(z) {
                        let weighted = w * z;
                        sum += weighted;
                        squares += weighted * z;
                    }
                    let mean = sum / periods;
                    let variance = (squares - periods * mean * mean) / (periods - 1.0);
                    mean / variance.max(floor).sqrt()
                })
                .fold(f64::NEG_INFINITY, f64::max)
        })
        .collect();
    maxima.sort_by(f64::total_cmp);

    Ok(Luck {
        best,
        best_sharpe,
        mean: maxima.iter().sum::<f64>() / config.resamples as f64,
        p95: quantile(&maxima, 0.95),
        p_value: config.p_value(maxima.iter().filter(|m| **m >= best_sharpe).count()),
        range: Interval {
            low: quantile(&maxima, 0.05),
            high: quantile(&maxima, 0.95),
        },
        included,
        excluded,
        periods: n,
    })
}

/// Subtracts the mean and divides by the sample standard deviation. Only
/// called on series that have one.
fn standardize(returns: &[f64]) -> Vec<f64> {
    let n = returns.len() as f64;
    let mean = returns.iter().sum::<f64>() / n;
    let sd = (returns.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1.0)).sqrt();
    debug_assert!(!is_flat(sd, returns));
    returns.iter().map(|r| (r - mean) / sd).collect()
}

/// Quantile of sorted values, interpolating between neighbours.
fn quantile(sorted: &[f64], q: f64) -> f64 {
    let at = q * (sorted.len() - 1) as f64;
    let (low, high) = (at.floor() as usize, at.ceil() as usize);
    sorted[low] + (sorted[high] - sorted[low]) * (at - low as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{assert_uniform, noise, slices};
    use crate::{ActivityRule, ExclusionReason, Rng, expected_max_sharpe, null_sharpe_variance};

    fn config(resamples: usize) -> BootstrapConfig {
        BootstrapConfig {
            resamples,
            ..BootstrapConfig::default()
        }
    }

    #[test]
    fn independent_strategies_match_the_closed_form() {
        let mut rng = Rng::new(11);
        let series: Vec<Vec<f64>> = (0..40).map(|_| noise(&mut rng, 500, 0.0, 0.01)).collect();
        // Blocks add nothing for independent returns; block length 1 keeps
        // the comparison exact.
        let settings = BootstrapConfig {
            mean_block: 1.0,
            ..config(1_000)
        };
        let result = luck(&slices(&series), &settings).unwrap();
        let formula = expected_max_sharpe(40, null_sharpe_variance(500));
        assert!(
            (result.mean / formula - 1.0).abs() < 0.05,
            "{} vs {formula}",
            result.mean
        );
        assert_eq!(result.included.len(), 40);
        assert!(result.mean < result.p95);
    }

    #[test]
    fn copies_of_one_strategy_count_once() {
        let mut rng = Rng::new(12);
        let one = noise(&mut rng, 400, 0.0, 0.01);
        let copies: Vec<Vec<f64>> = (1..=30)
            .map(|k| one.iter().map(|r| r * f64::from(k)).collect())
            .collect();
        let result = luck(&slices(&copies), &config(1_000)).unwrap();
        // The best of one try averages zero.
        assert!(result.mean.abs() < 0.01, "{}", result.mean);
    }

    #[test]
    fn steady_losers_do_not_raise_the_bar() {
        let mut rng = Rng::new(13);
        let mut series: Vec<Vec<f64>> = (0..20).map(|_| noise(&mut rng, 400, 0.0, 0.01)).collect();
        let fair = luck(&slices(&series), &config(500)).unwrap();
        for s in &mut series[..10] {
            s.iter_mut().for_each(|r| *r -= 0.01);
        }
        let with_losers = luck(&slices(&series), &config(500)).unwrap();
        assert!((fair.mean - with_losers.mean).abs() < 1e-9);
    }

    #[test]
    fn p_values_are_uniform_when_nothing_has_an_edge() {
        let mut rng = Rng::new(14);
        let p_values: Vec<f64> = (0..300)
            .map(|_| {
                let market = noise(&mut rng, 120, 0.0, 0.01);
                // Correlated through a shared market.
                let series: Vec<Vec<f64>> = (0..5)
                    .map(|_| {
                        noise(&mut rng, 120, 0.0, 0.01)
                            .iter()
                            .zip(&market)
                            .map(|(a, b)| a + b)
                            .collect()
                    })
                    .collect();
                let settings = BootstrapConfig {
                    mean_block: 2.0,
                    ..config(199)
                };
                luck(&slices(&series), &settings).unwrap().p_value
            })
            .collect();
        assert_uniform(&p_values);
    }

    #[test]
    fn a_planted_edge_is_found() {
        let mut rng = Rng::new(15);
        let mut series: Vec<Vec<f64>> = (0..20).map(|_| noise(&mut rng, 730, 0.0, 0.01)).collect();
        series[7].iter_mut().for_each(|r| *r += 0.002);
        let result = luck(&slices(&series), &config(1_000)).unwrap();
        assert_eq!(result.best, 7);
        assert!(result.p_value < 0.01, "{}", result.p_value);
        assert!(result.best_sharpe > result.p95);
    }

    #[test]
    fn rarely_active_strategies_are_excluded_and_reported() {
        let mut rng = Rng::new(16);
        let mut series: Vec<Vec<f64>> = (0..5).map(|_| noise(&mut rng, 400, 0.0, 0.01)).collect();
        // Three good days out of 400, one that never trades, and one that
        // earns exactly the same every day.
        let mut rare = vec![0.0; 400];
        rare[10..13].fill(0.05);
        series.extend([rare, vec![0.0; 400], vec![0.001; 400]]);
        let result = luck(&slices(&series), &config(500)).unwrap();
        assert_eq!(result.included, [0, 1, 2, 3, 4]);
        let reasons: Vec<_> = result
            .excluded
            .iter()
            .map(|e| (e.index, e.active_periods, e.reason))
            .collect();
        assert_eq!(
            reasons,
            [
                (5, 3, ExclusionReason::Inactive),
                (6, 0, ExclusionReason::Inactive),
                (7, 400, ExclusionReason::NoVariance),
            ]
        );
    }

    #[test]
    fn the_variance_floor_stops_sharpe_ratios_exploding() {
        // A single large loss among tiny gains: resamples that miss the loss
        // are nearly riskless.
        let mut series = noise(&mut Rng::new(17), 300, 0.0001, 0.000_01);
        series[150] = -0.2;
        let result = luck(
            &[&series],
            &BootstrapConfig {
                activity: ActivityRule {
                    min_active_periods: 1,
                    ..ActivityRule::default()
                },
                ..config(500)
            },
        )
        .unwrap();
        // Unfloored, these reach the hundreds.
        assert!(result.p95 < 0.2, "{}", result.p95);
    }

    #[test]
    fn bad_input_is_an_error() {
        let (a, b) = (vec![0.01; 10], vec![0.01; 9]);
        let run = |series: &[&[f64]]| luck(series, &config(10)).unwrap_err();
        assert_eq!(run(&[&a, &b]), StatsError::UnequalLengths);
        assert_eq!(run(&[&a, &a]), StatsError::NothingToTest);
        assert_eq!(run(&[]), StatsError::NothingToTest);
        assert_eq!(run(&[&[0.1, f64::NAN, 0.2]]), StatsError::NotFinite);
        assert!(matches!(
            run(&[&[0.1, 0.2]]),
            StatsError::TooFewPeriods { needed: 3, got: 2 }
        ));
        assert!(matches!(
            luck(&[&a], &config(0)),
            Err(StatsError::BadSetting(_))
        ));
    }
}
