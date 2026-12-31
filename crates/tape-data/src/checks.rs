//! What market data must look like before a backtest may use it.
//!
//! The same checks run when an archive is converted and every time a stored
//! file is loaded. Two kinds of finding are kept apart:
//!
//! - **Errors** mean the data is wrong: duplicate, conflicting or
//!   overlapping bars, prices that aren't positive, bars from another
//!   interval or month, or no bars at all.
//! - **Notes** describe real history that a strategy should know about:
//!   missing bars, and bars cut short when the exchange stopped. Binance's
//!   own data has both (it halted on 24 March 2023), so they are reported
//!   and never rejected.

use tape_core::{Bar, TimeDelta, Timestamp, Trade};

/// A stretch with no bars.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gap {
    pub from: Timestamp,
    pub to: Timestamp,
    /// How many whole bars are missing; 0 if the interval isn't known.
    pub missing: u64,
}

/// A bar that is shorter than the interval or off its grid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IrregularBar {
    pub open_ts: Timestamp,
    pub close_ts: Timestamp,
}

/// What is unusual about data that is otherwise fine to use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Quality {
    pub gaps: Vec<Gap>,
    pub irregular: Vec<IrregularBar>,
}

impl Quality {
    pub fn is_clean(&self) -> bool {
        self.gaps.is_empty() && self.irregular.is_empty()
    }

    /// One line per finding, in time order within each kind, cut off after
    /// a few so a badly broken file doesn't flood the terminal.
    pub fn notes(&self) -> Vec<String> {
        const SHOWN: usize = 5;
        let mut out = Vec::new();
        for gap in self.gaps.iter().take(SHOWN) {
            let missing = match gap.missing {
                0 => "no data".to_owned(),
                1 => "1 bar missing".to_owned(),
                n => format!("{n} bars missing"),
            };
            out.push(format!("{missing} between {} and {}", gap.from, gap.to));
        }
        if self.gaps.len() > SHOWN {
            out.push(format!("and {} more gaps", self.gaps.len() - SHOWN));
        }
        for bar in self.irregular.iter().take(SHOWN) {
            out.push(format!(
                "irregular bar from {} to {} ({} s)",
                bar.open_ts,
                bar.close_ts,
                (bar.close_ts - bar.open_ts).as_secs_f64()
            ));
        }
        if self.irregular.len() > SHOWN {
            out.push(format!(
                "and {} more irregular bars",
                self.irregular.len() - SHOWN
            ));
        }
        out
    }
}

fn check_window(window: Option<(Timestamp, Timestamp)>, ts: Timestamp) -> Result<(), String> {
    match window {
        Some((from, to)) if ts < from || ts >= to => Err(format!(
            "{ts} is outside the period this file covers ({from} to {to})"
        )),
        _ => Ok(()),
    }
}

/// Checks bars one at a time, in order.
#[derive(Debug, Default)]
pub struct BarChecker {
    length: Option<TimeDelta>,
    window: Option<(Timestamp, Timestamp)>,
    previous: Option<Bar>,
    rows: u64,
    quality: Quality,
}

impl BarChecker {
    /// `length` is the bar interval and `window` the period the file should
    /// cover, `[from, to)`. Leave out what isn't known.
    pub fn new(length: Option<TimeDelta>, window: Option<(Timestamp, Timestamp)>) -> Self {
        Self {
            length,
            window,
            ..Self::default()
        }
    }

    fn missing(&self, from: Timestamp, to: Timestamp) -> u64 {
        self.length.map_or(0, |length| {
            ((to - from).as_nanos() / length.as_nanos()).max(0) as u64
        })
    }

    pub fn observe(&mut self, bar: &Bar) -> Result<(), String> {
        let at = bar.open_ts;
        if !(bar.open.is_positive()
            && bar.high.is_positive()
            && bar.low.is_positive()
            && bar.close.is_positive())
        {
            return Err(format!("bar at {at} has a price that isn't positive"));
        }
        if !bar.is_consistent() {
            return Err(format!(
                "bar at {at} is inconsistent: open {}, high {}, low {}, close {}, volume {}",
                bar.open, bar.high, bar.low, bar.close, bar.volume
            ));
        }
        check_window(self.window, at).map_err(|why| format!("bar at {why}"))?;

        if let Some(previous) = &self.previous {
            if at == previous.open_ts {
                return Err(if bar == previous {
                    format!("duplicate bar at {at}")
                } else {
                    format!("conflicting bars at {at}")
                });
            }
            if at < previous.open_ts {
                return Err(format!("bars go backwards: {} then {at}", previous.open_ts));
            }
            if at < previous.close_ts {
                return Err(format!(
                    "bar at {at} overlaps the one before, which closes at {}",
                    previous.close_ts
                ));
            }
            if at > previous.close_ts {
                // Counted from the previous open, so a bar cut short still
                // accounts for its own interval.
                let missing = self.missing(previous.open_ts, at).saturating_sub(1);
                self.quality.gaps.push(Gap {
                    from: previous.close_ts,
                    to: at,
                    missing,
                });
            }
        } else if let Some((from, _)) = self.window
            && at > from
            && self.missing(from, at) > 0
        {
            self.quality.gaps.push(Gap {
                from,
                to: at,
                missing: self.missing(from, at),
            });
        }

        if let Some(length) = self.length {
            let actual = bar.close_ts - bar.open_ts;
            if actual > length {
                return Err(format!(
                    "bar at {at} covers {} s, longer than the {} s interval",
                    actual.as_secs_f64(),
                    length.as_secs_f64()
                ));
            }
            // Up to a day, bars start at multiples of their length.
            let off_grid = length <= TimeDelta::from_days(1)
                && at.as_nanos().rem_euclid(length.as_nanos()) != 0;
            if actual < length || off_grid {
                self.quality.irregular.push(IrregularBar {
                    open_ts: at,
                    close_ts: bar.close_ts,
                });
            }
        }
        self.previous = Some(bar.clone());
        self.rows += 1;
        Ok(())
    }

    /// Call once every bar has been seen.
    pub fn finish(mut self) -> Result<Quality, String> {
        let Some(last) = &self.previous else {
            return Err("contains no bars".into());
        };
        if let Some(length) = self.length
            && self.quality.irregular.len() as u64 * 2 > self.rows
        {
            return Err(format!(
                "most bars don't fit the {} s interval; this is data for another one",
                length.as_secs_f64()
            ));
        }
        if let Some((_, to)) = self.window {
            let missing = self.missing(last.close_ts, to);
            if missing > 0 {
                self.quality.gaps.push(Gap {
                    from: last.close_ts,
                    to,
                    missing,
                });
            }
        }
        Ok(self.quality)
    }
}

/// Checks that trades fall in the period their file covers. Order, price
/// and size are checked by the reader and the writer.
#[derive(Debug, Default)]
pub struct TradeChecker {
    window: Option<(Timestamp, Timestamp)>,
    rows: u64,
}

impl TradeChecker {
    pub fn new(window: Option<(Timestamp, Timestamp)>) -> Self {
        Self { window, rows: 0 }
    }

    pub fn observe(&mut self, trade: &Trade) -> Result<(), String> {
        if !trade.price.is_positive() || !trade.qty.is_positive() {
            return Err(format!(
                "trade at {} has a price or size that isn't positive",
                trade.ts
            ));
        }
        check_window(self.window, trade.ts).map_err(|why| format!("trade at {why}"))?;
        self.rows += 1;
        Ok(())
    }

    pub fn finish(self) -> Result<(), String> {
        if self.rows == 0 {
            return Err("contains no trades".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tape_core::{InstrumentId, Price, Qty};

    const MINUTE: TimeDelta = TimeDelta::from_mins(1);

    fn start() -> Timestamp {
        Timestamp::from_ymd(2024, 1, 1)
    }

    fn window() -> Option<(Timestamp, Timestamp)> {
        Some((start(), start() + TimeDelta::from_mins(5)))
    }

    fn bar(minute: i64, length: TimeDelta, price: i64) -> Bar {
        let open_ts = start() + TimeDelta::from_mins(minute);
        let price = Price::from_int(price).unwrap();
        Bar {
            open_ts,
            close_ts: open_ts + length,
            instrument: InstrumentId(1),
            open: price,
            high: price,
            low: price,
            close: price,
            volume: Qty::from_int(1).unwrap(),
        }
    }

    fn check(bars: &[Bar]) -> Result<Quality, String> {
        let mut checker = BarChecker::new(Some(MINUTE), window());
        for bar in bars {
            checker.observe(bar)?;
        }
        checker.finish()
    }

    fn minutes(which: &[i64]) -> Vec<Bar> {
        which.iter().map(|m| bar(*m, MINUTE, 100)).collect()
    }

    #[test]
    fn a_full_period_is_clean() {
        assert!(check(&minutes(&[0, 1, 2, 3, 4])).unwrap().is_clean());
    }

    #[test]
    fn wrong_data_is_rejected_with_the_reason() {
        let hour = TimeDelta::from_hours(1);
        let cases: [(&str, Vec<Bar>); 9] = [
            ("duplicate bar at 2024-01-01T00:01:00Z", minutes(&[0, 1, 1])),
            (
                "conflicting bars at 2024-01-01T00:00:00Z",
                vec![bar(0, MINUTE, 100), bar(0, MINUTE, 999)],
            ),
            ("go backwards", minutes(&[0, 2, 1])),
            (
                "overlaps the one before",
                vec![
                    bar(0, MINUTE, 100),
                    Bar {
                        open_ts: start() + TimeDelta::from_secs(30),
                        ..bar(0, MINUTE, 100)
                    },
                ],
            ),
            ("isn't positive", vec![bar(0, MINUTE, 0)]),
            ("isn't positive", vec![bar(0, MINUTE, -5)]),
            (
                "covers 3600 s, longer than the 60 s interval",
                vec![bar(0, hour, 100)],
            ),
            ("outside the period", minutes(&[0, 5])),
            ("contains no bars", vec![]),
        ];
        for (expected, bars) in cases {
            let err = check(&bars).unwrap_err();
            assert!(err.contains(expected), "expected {expected:?}, got {err:?}");
        }
    }

    #[test]
    fn a_file_of_shorter_bars_is_the_wrong_interval() {
        let mut checker = BarChecker::new(Some(TimeDelta::from_hours(1)), None);
        for bar in minutes(&[0, 1, 2]) {
            checker.observe(&bar).unwrap();
        }
        assert!(checker.finish().unwrap_err().contains("another one"));
    }

    #[test]
    fn gaps_and_short_bars_are_reported_not_rejected() {
        // The shape of 24 March 2023: a bar cut short, then nothing for a
        // while. Here minutes 2 and 3 are missing.
        let mut bars = minutes(&[0, 1, 4]);
        bars[1].close_ts = bars[1].open_ts + TimeDelta::from_millis(41_647);
        let quality = check(&bars).unwrap();
        assert_eq!(quality.irregular.len(), 1);
        assert_eq!(quality.gaps.len(), 1);
        assert_eq!(quality.gaps[0].missing, 2);
        assert_eq!(quality.gaps[0].from, bars[1].close_ts);
        assert_eq!(
            quality.notes(),
            [
                "2 bars missing between 2024-01-01T00:01:41.647Z and 2024-01-01T00:04:00Z",
                "irregular bar from 2024-01-01T00:01:00Z to 2024-01-01T00:01:41.647Z (41.647 s)",
            ]
        );
    }

    #[test]
    fn missing_ends_are_gaps_too() {
        let quality = check(&minutes(&[1, 2])).unwrap();
        let missing: Vec<u64> = quality.gaps.iter().map(|g| g.missing).collect();
        assert_eq!(missing, [1, 2]);
    }
}
