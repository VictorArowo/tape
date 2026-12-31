//! Does picking the best strategy in-sample find one that's any good
//! out-of-sample?

use serde::{Deserialize, Serialize};

use crate::sharpe::is_flat;
use crate::{ActivityRule, Excluded, StatsError, check, screen, sharpe};

/// The result of [`pbo`]. Sharpe ratios are per period.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pbo {
    /// How often the best strategy in one half ranked in the bottom half in
    /// the other. About 0.5 if selection is worthless, near 0 if it works.
    pub probability: f64,
    /// How often it went on to lose money.
    pub probability_of_loss: f64,
    /// Average Sharpe ratio of the chosen strategy in the half it was chosen
    /// on, and in the other half.
    pub mean_in_sample_sharpe: f64,
    pub mean_out_of_sample_sharpe: f64,
    /// Number of ways the data was split.
    pub splits: usize,
    pub included: Vec<usize>,
    pub excluded: Vec<Excluded>,
    pub periods: usize,
}

/// Probability of backtest overfitting, by combinatorially symmetric
/// cross-validation.
///
/// Cuts time into `blocks` equal pieces and takes every way of choosing half
/// of them. For each, it picks the strategy with the best Sharpe ratio on
/// the chosen half and finds its rank on the other half, `w = rank / (K + 1)`
/// among K strategies. The result is the share of splits where
/// `ln(w / (1 - w)) <= 0`, meaning the winner did no better than the median.
///
/// `blocks` must be even, from 2 to 20; 16 is usual and gives 12,870 splits.
///
/// This judges the *selection process*, not a strategy. It's relative: if
/// all strategies are bad but some are reliably worse, picking the best
/// "works" and the result is low even though nothing makes money. Strategies
/// that mostly hold the market will also rank consistently. The splits
/// overlap, so don't read the result as a p-value. Boundaries between blocks
/// ignore links between neighbouring periods.
///
/// Bailey, Borwein, López de Prado and Zhu (2017), "The probability of
/// backtest overfitting".
pub fn pbo(series: &[&[f64]], blocks: usize, activity: &ActivityRule) -> Result<Pbo, StatsError> {
    if !(2..=20).contains(&blocks) || blocks % 2 == 1 {
        return Err(StatsError::BadSetting("blocks must be even, from 2 to 20"));
    }
    let n = check(series, blocks * 2)?;
    let (included, excluded) = screen(series, activity, |i| sharpe(series[i]).is_some());
    if included.len() < 2 {
        return Err(StatsError::NothingToTest);
    }

    // The mean and variance over any set of blocks follow from each block's
    // count, sum and sum of squares.
    let bounds: Vec<usize> = (0..=blocks).map(|b| b * n / blocks).collect();
    let sums: Vec<Vec<[f64; 2]>> = included
        .iter()
        .map(|&i| {
            bounds
                .windows(2)
                .map(|w| {
                    series[i][w[0]..w[1]]
                        .iter()
                        .fold([0.0, 0.0], |[s, q], r| [s + r, q + r * r])
                })
                .collect()
        })
        .collect();
    let score = |k: usize, mask: u32| -> f64 {
        let (mut count, mut sum, mut squares) = (0, 0.0, 0.0);
        for b in (0..blocks).filter(|b| mask >> b & 1 == 1) {
            count += bounds[b + 1] - bounds[b];
            sum += sums[k][b][0];
            squares += sums[k][b][1];
        }
        let count = count as f64;
        let mean = sum / count;
        let sd = ((squares - count * mean * mean).max(0.0) / (count - 1.0)).sqrt();
        // Idle for the whole half: no return and no risk.
        if is_flat(sd, series[included[k]]) {
            0.0
        } else {
            mean / sd
        }
    };

    let all = (1u32 << blocks) - 1;
    let strategies = included.len();
    let (mut splits, mut overfit, mut losses) = (0usize, 0usize, 0usize);
    let (mut in_sample, mut out_of_sample) = (0.0, 0.0);
    let mut scores = vec![0.0; strategies];
    for mask in (0..=all).filter(|m| m.count_ones() as usize == blocks / 2) {
        let (winner, best) = (0..strategies)
            .map(|k| (k, score(k, mask)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .ok_or(StatsError::NothingToTest)?;
        for (k, s) in scores.iter_mut().enumerate() {
            *s = score(k, all & !mask);
        }
        let chosen = scores[winner];
        let below = scores.iter().filter(|s| **s < chosen).count() as f64;
        let ties = scores.iter().filter(|s| **s == chosen).count() as f64;
        let rank = below + (ties + 1.0) / 2.0;
        splits += 1;
        overfit += usize::from(rank / (strategies as f64 + 1.0) <= 0.5);
        losses += usize::from(chosen < 0.0);
        in_sample += best;
        out_of_sample += chosen;
    }
    let total = splits as f64;
    Ok(Pbo {
        probability: overfit as f64 / total,
        probability_of_loss: losses as f64 / total,
        mean_in_sample_sharpe: in_sample / total,
        mean_out_of_sample_sharpe: out_of_sample / total,
        splits,
        included,
        excluded,
        periods: n,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Rng;
    use crate::testing::{noise, slices};

    #[test]
    fn choosing_among_skill_less_strategies_is_a_coin_toss() {
        let mut rng = Rng::new(40);
        let runs = 40;
        let mean = (0..runs)
            .map(|_| {
                let series: Vec<Vec<f64>> =
                    (0..21).map(|_| noise(&mut rng, 160, 0.0, 0.01)).collect();
                let result = pbo(&slices(&series), 8, &ActivityRule::default()).unwrap();
                assert_eq!(result.splits, 70, "8 choose 4");
                assert!(result.mean_in_sample_sharpe > result.mean_out_of_sample_sharpe);
                result.probability
            })
            .sum::<f64>()
            / f64::from(runs);
        assert!((mean - 0.5).abs() < 0.12, "{mean}");
    }

    #[test]
    fn a_real_edge_is_chosen_and_holds_up() {
        let mut rng = Rng::new(41);
        let mut series: Vec<Vec<f64>> = (0..20).map(|_| noise(&mut rng, 480, 0.0, 0.01)).collect();
        series[3].iter_mut().for_each(|r| *r += 0.003);
        let result = pbo(&slices(&series), 10, &ActivityRule::default()).unwrap();
        assert!(result.probability < 0.02, "{result:?}");
        assert!(result.mean_out_of_sample_sharpe > 0.15);
    }

    #[test]
    fn strategies_that_only_worked_once_are_exposed() {
        // Each strategy earns well in one block and loses a little in the
        // rest, so whatever wins in-sample has used up its good stretch.
        let mut rng = Rng::new(42);
        let series: Vec<Vec<f64>> = (0..8)
            .map(|k| {
                let mut s = noise(&mut rng, 160, -0.002, 0.005);
                s[k * 20..(k + 1) * 20].iter_mut().for_each(|r| *r += 0.016);
                s
            })
            .collect();
        let result = pbo(&slices(&series), 8, &ActivityRule::default()).unwrap();
        assert!(result.probability > 0.8, "{result:?}");
        assert!(result.probability_of_loss > 0.8);
    }

    #[test]
    fn inactive_strategies_are_reported_and_bad_settings_refused() {
        let mut rng = Rng::new(43);
        let mut series: Vec<Vec<f64>> = (0..3).map(|_| noise(&mut rng, 160, 0.0, 0.01)).collect();
        series.push(vec![0.0; 160]);
        let rule = ActivityRule::default();
        let result = pbo(&slices(&series), 4, &rule).unwrap();
        assert_eq!(result.included, [0, 1, 2]);
        assert_eq!(result.excluded.len(), 1);
        for blocks in [0, 5, 22] {
            assert!(matches!(
                pbo(&slices(&series), blocks, &rule),
                Err(StatsError::BadSetting(_))
            ));
        }
        assert_eq!(pbo(&[&series[0]], 4, &rule), Err(StatsError::NothingToTest));
    }
}
