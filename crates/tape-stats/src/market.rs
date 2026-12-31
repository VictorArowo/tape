//! Splitting a strategy's return into market exposure and the rest.

use serde::{Deserialize, Serialize};

use crate::sharpe::is_flat;
use crate::{Interval, norm_inv};

/// The result of [`market_model`]. Everything is per period: multiply
/// `alpha` and `alpha_std_error` by the number of periods in a year to
/// annualise them.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MarketModel {
    /// Average return left after taking out `beta` times the benchmark's.
    pub alpha: f64,
    pub alpha_std_error: f64,
    /// Average market exposure: 0 for cash, 1 for holding the benchmark.
    pub beta: f64,
    pub beta_std_error: f64,
    /// Share of the strategy's variance explained by the benchmark.
    pub r_squared: f64,
    pub periods: usize,
    /// Autocorrelation lags allowed for in the standard errors.
    pub lags: usize,
}

impl MarketModel {
    /// Alpha in standard errors. Above about 1.6 is significant at 5%
    /// one-sided for a strategy chosen in advance; the best of many needs
    /// more. See [`spa`](crate::spa). Not finite or meaningful if the
    /// strategy tracks the benchmark exactly, since the error is then zero.
    pub fn alpha_t(&self) -> f64 {
        self.alpha / self.alpha_std_error
    }

    /// Two-sided confidence interval for alpha, for example at 0.95.
    pub fn alpha_interval(&self, confidence: f64) -> Interval {
        let margin = norm_inv(0.5 + confidence / 2.0) * self.alpha_std_error;
        Interval {
            low: self.alpha - margin,
            high: self.alpha + margin,
        }
    }

    /// `returns - beta * benchmark`: what the strategy would have earned
    /// with its average market exposure hedged away. Averages alpha.
    pub fn hedged(&self, returns: &[f64], benchmark: &[f64]) -> Vec<f64> {
        returns
            .iter()
            .zip(benchmark)
            .map(|(r, b)| r - self.beta * b)
            .collect()
    }
}

/// Newey and West's (1994) rule of thumb for `lags` in [`market_model`]:
/// `floor(4 * (n / 100)^(2/9))`, which is 6 for two years of daily returns.
pub fn newey_west_lags(periods: usize) -> usize {
    (4.0 * (periods as f64 / 100.0).powf(2.0 / 9.0)).floor() as usize
}

/// Ordinary least squares of a strategy's returns on a benchmark's,
/// `r_t = alpha + beta * b_t + e_t`, with standard errors that allow for
/// changing volatility and for errors correlated over up to `lags` periods.
///
/// Alpha is the part of the return that holding a fixed amount of the
/// benchmark can't explain. The risk-free rate is taken as zero.
///
/// Beta is a single average. A strategy that moves in and out of the market
/// has a changing exposure, and its alpha includes whatever its timing
/// earned. The standard errors are large-sample ones and run a little small
/// on short records. `None` if lengths differ, there are fewer than ten
/// periods, or either series doesn't vary.
///
/// Jensen (1968), "The performance of mutual funds in the period 1945-1964";
/// Newey and West (1987), "A simple, positive semi-definite,
/// heteroskedasticity and autocorrelation consistent covariance matrix".
pub fn market_model(returns: &[f64], benchmark: &[f64], lags: usize) -> Option<MarketModel> {
    let n = returns.len();
    if n != benchmark.len() || n < 10 {
        return None;
    }
    if returns.iter().chain(benchmark).any(|r| !r.is_finite()) {
        return None;
    }
    let periods = n as f64;
    let mean = |xs: &[f64]| xs.iter().sum::<f64>() / periods;
    let (mean_r, mean_b) = (mean(returns), mean(benchmark));
    let sum_bb: f64 = benchmark.iter().map(|b| (b - mean_b).powi(2)).sum();
    let sum_rr: f64 = returns.iter().map(|r| (r - mean_r).powi(2)).sum();
    if is_flat((sum_bb / periods).sqrt(), benchmark) || is_flat((sum_rr / periods).sqrt(), returns)
    {
        return None;
    }
    let sum_rb: f64 = returns
        .iter()
        .zip(benchmark)
        .map(|(r, b)| (r - mean_r) * (b - mean_b))
        .sum();
    let beta = sum_rb / sum_bb;
    let alpha = mean_r - beta * mean_b;

    // Each estimate is a weighted sum of the errors, so its variance is the
    // long-run variance of `weight * error`.
    let errors: Vec<f64> = returns
        .iter()
        .zip(benchmark)
        .map(|(r, b)| r - alpha - beta * b)
        .collect();
    let slope: Vec<f64> = benchmark.iter().map(|b| (b - mean_b) / sum_bb).collect();
    let spread = |weight: &dyn Fn(usize) -> f64| {
        let influence: Vec<f64> = errors
            .iter()
            .enumerate()
            .map(|(i, e)| weight(i) * e)
            .collect();
        newey_west_sum(&influence, lags).sqrt()
    };
    Some(MarketModel {
        alpha,
        alpha_std_error: spread(&|i| 1.0 / periods - mean_b * slope[i]),
        beta,
        beta_std_error: spread(&|i| slope[i]),
        r_squared: (sum_rb * sum_rb / (sum_bb * sum_rr)).min(1.0),
        periods: n,
        lags,
    })
}

/// Variance of the sum of `xs`, allowing for correlation up to `lags`
/// apart with Bartlett weights, which keep it from going negative.
fn newey_west_sum(xs: &[f64], lags: usize) -> f64 {
    let lags = lags.min(xs.len() - 1);
    let product = |lag: usize| -> f64 { xs.iter().zip(&xs[lag..]).map(|(a, b)| a * b).sum() };
    let correlated: f64 = (1..=lags)
        .map(|lag| 2.0 * (1.0 - lag as f64 / (lags as f64 + 1.0)) * product(lag))
        .sum();
    (product(0) + correlated).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::noise;
    use crate::{Rng, moments};

    fn close(a: f64, b: f64, tolerance: f64) -> bool {
        (a - b).abs() < tolerance
    }

    #[test]
    fn recovers_a_known_line_exactly() {
        let benchmark: Vec<f64> = (0..20).map(|i| f64::from(i % 5) * 0.01).collect();
        let returns: Vec<f64> = benchmark.iter().map(|b| 0.002 + 0.5 * b).collect();
        let m = market_model(&returns, &benchmark, 0).unwrap();
        assert!(close(m.alpha, 0.002, 1e-12) && close(m.beta, 0.5, 1e-12));
        assert!(close(m.r_squared, 1.0, 1e-9) && m.alpha_std_error < 1e-12);
        let hedged = m.hedged(&returns, &benchmark);
        assert!(hedged.iter().all(|h| close(*h, 0.002, 1e-12)));
    }

    #[test]
    fn standard_errors_match_simulation() {
        let mut rng = Rng::new(30);
        let (mut alphas, mut betas, mut errors) = (Vec::new(), Vec::new(), [0.0; 2]);
        let mut covered = 0;
        let runs = 1_000;
        for _ in 0..runs {
            let benchmark = noise(&mut rng, 300, 0.002, 0.02);
            let returns: Vec<f64> = noise(&mut rng, 300, 0.001, 0.01)
                .iter()
                .zip(&benchmark)
                .map(|(e, b)| e + 0.7 * b)
                .collect();
            let m = market_model(&returns, &benchmark, newey_west_lags(300)).unwrap();
            alphas.push(m.alpha);
            betas.push(m.beta);
            errors[0] += m.alpha_std_error / f64::from(runs);
            errors[1] += m.beta_std_error / f64::from(runs);
            let interval = m.alpha_interval(0.9);
            covered += i32::from(interval.low < 0.001 && 0.001 < interval.high);
        }
        let (a, b) = (moments(&alphas).unwrap(), moments(&betas).unwrap());
        assert!(close(a.mean, 0.001, 0.0001) && close(b.mean, 0.7, 0.005));
        assert!(close(errors[0] / a.std_dev, 1.0, 0.08), "{errors:?} {a:?}");
        assert!(close(errors[1] / b.std_dev, 1.0, 0.08), "{errors:?} {b:?}");
        assert!(close(f64::from(covered) / f64::from(runs), 0.9, 0.04));
    }

    #[test]
    fn autocorrelated_errors_widen_the_standard_error() {
        let mut rng = Rng::new(31);
        let benchmark = noise(&mut rng, 1_000, 0.0, 0.01);
        let mut last = 0.0;
        let returns: Vec<f64> = noise(&mut rng, 1_000, 0.0, 0.01)
            .iter()
            .map(|e| {
                last = 0.5 * last + e;
                last
            })
            .collect();
        let naive = market_model(&returns, &benchmark, 0).unwrap();
        let robust = market_model(&returns, &benchmark, 10).unwrap();
        // In the limit the true ratio is sqrt((1 + 0.5) / (1 - 0.5)) = 1.73.
        let ratio = robust.alpha_std_error / naive.alpha_std_error;
        assert!((1.4..1.9).contains(&ratio), "{ratio}");
    }

    #[test]
    fn series_that_cannot_be_fitted_give_none() {
        let varied = noise(&mut Rng::new(32), 50, 0.0, 0.01);
        assert_eq!(market_model(&varied, &[0.01; 50], 0), None);
        assert_eq!(market_model(&[0.0; 50], &varied, 0), None);
        assert_eq!(market_model(&varied, &varied[..49], 0), None);
        assert_eq!(market_model(&varied[..5], &varied[..5], 0), None);
        assert_eq!(newey_west_lags(731), 6);
    }
}
