//! Resampling a return series in blocks.

use serde::{Deserialize, Serialize};

use crate::{ActivityRule, Rng, StatsError};

/// Settings shared by the tests that resample returns.
#[derive(Copy, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BootstrapConfig {
    /// How many resampled histories to draw. The smallest p-value possible
    /// is one over this plus one.
    pub resamples: usize,
    /// Average block length, in periods. Longer blocks keep more of any
    /// link between one period and the next, but leave fewer distinct
    /// histories. Try half and double: if the conclusion changes, say so.
    pub mean_block: f64,
    pub seed: u64,
    /// Which series are active enough to include.
    pub activity: ActivityRule,
    /// A resampled standard deviation is never taken to be less than this
    /// fraction of the series' own. It stops a resample that missed most of
    /// a series' active periods from producing a huge Sharpe ratio. Used by
    /// [`luck`](crate::luck) only.
    pub min_std_dev_ratio: f64,
}

impl Default for BootstrapConfig {
    fn default() -> Self {
        Self {
            resamples: 10_000,
            mean_block: 10.0,
            seed: 1,
            activity: ActivityRule::default(),
            min_std_dev_ratio: 0.5,
        }
    }
}

impl BootstrapConfig {
    pub(crate) fn check(&self) -> Result<(), StatsError> {
        if self.resamples == 0 {
            return Err(StatsError::BadSetting("resamples must be at least 1"));
        }
        // Written so that NaN fails.
        if !(self.mean_block >= 1.0 && self.mean_block.is_finite()) {
            return Err(StatsError::BadSetting("mean_block must be at least 1"));
        }
        if !(self.min_std_dev_ratio > 0.0 && self.min_std_dev_ratio <= 1.0) {
            return Err(StatsError::BadSetting(
                "min_std_dev_ratio must be above 0 and at most 1",
            ));
        }
        Ok(())
    }

    /// One-sided p-value from a count of resamples at least as extreme as
    /// what was observed, counting the observation itself so it's never 0.
    pub(crate) fn p_value(&self, as_extreme: usize) -> f64 {
        (as_extreme as f64 + 1.0) / (self.resamples as f64 + 1.0)
    }
}

/// The stationary bootstrap: draws alternative histories by joining blocks
/// of consecutive periods, with random starting points and random
/// (geometric) lengths averaging `mean_block`. The series wraps around at
/// the end.
///
/// Blocks keep short-term patterns such as volatility clustering. Applying
/// one draw to several series at once also keeps the correlation between
/// them. Assumes the process doesn't change over time, and that links
/// between periods fade within a few blocks.
///
/// Politis and Romano (1994), "The stationary bootstrap".
#[derive(Clone, Debug)]
pub struct StationaryBootstrap {
    rng: Rng,
    /// Chance that a new block starts at any given period.
    restart: f64,
    indices: Vec<usize>,
}

impl StationaryBootstrap {
    /// For series of `periods` periods. A `mean_block` below 1 is taken as 1,
    /// which resamples periods one at a time.
    pub fn new(periods: usize, mean_block: f64, seed: u64) -> Self {
        Self {
            rng: Rng::new(seed),
            restart: 1.0 / mean_block.max(1.0),
            indices: vec![0; periods],
        }
    }

    /// The next history, as positions in the original series.
    pub fn draw(&mut self) -> &[usize] {
        let n = self.indices.len();
        let mut at = 0;
        for i in 0..n {
            at = if i == 0 || self.rng.uniform() < self.restart {
                self.rng.below(n)
            } else if at + 1 == n {
                0
            } else {
                at + 1
            };
            self.indices[i] = at;
        }
        &self.indices
    }

    /// The next history, as the number of times each period appears. Enough
    /// for anything that ignores order, and quicker to use.
    pub(crate) fn draw_weights(&mut self, weights: &mut [f64]) {
        weights.fill(0.0);
        for &i in self.draw() {
            weights[i] += 1.0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_have_the_requested_average_length() {
        let n = 1_000;
        let mut bootstrap = StationaryBootstrap::new(n, 10.0, 5);
        let mut starts = 0;
        let mut seen = vec![0usize; n];
        for _ in 0..200 {
            let draw = bootstrap.draw();
            assert_eq!(draw.len(), n);
            starts += 1 + draw.windows(2).filter(|w| w[1] != (w[0] + 1) % n).count();
            for &i in draw {
                seen[i] += 1;
            }
        }
        let mean_block = (200 * n) as f64 / starts as f64;
        assert!((mean_block - 10.0).abs() < 0.3, "{mean_block}");
        // Every period is equally likely, including those near the ends.
        let ends: usize = seen[..50].iter().chain(&seen[n - 50..]).sum();
        assert!((ends as f64 / 20_000.0 - 1.0).abs() < 0.1, "{ends}");
    }

    #[test]
    fn the_same_seed_gives_the_same_histories() {
        let mut a = StationaryBootstrap::new(50, 5.0, 9);
        let mut b = StationaryBootstrap::new(50, 5.0, 9);
        assert_eq!(a.draw(), b.draw());
        let first = b.draw().to_vec();
        assert_eq!(a.draw(), first);
        assert_ne!(a.draw(), first, "each draw is different");
    }
}
