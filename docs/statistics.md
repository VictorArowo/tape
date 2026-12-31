# Statistics

How tape decides how much to trust a backtest: what each measure calculates, when to use it, and
where it fails. The code is in [`crates/tape-stats`](../crates/tape-stats), which works on plain
return series and depends on nothing else in tape.

## Conventions

- A return series is one simple return per period, oldest first. `n` is the number of periods.
- Everything is **per period** unless it says "annual". To annualise a Sharpe ratio, its standard
  error or a threshold, multiply by the square root of the number of periods in a year. To
  annualise alpha or an average return, multiply by the number of periods. Crypto trades daily, so
  tape uses 365.
- The risk-free rate is zero.
- Tests that use randomness have a fixed seed, so results are repeatable.

## Which one to use

| Question | Measure |
|---|---|
| How precisely is this Sharpe ratio known? | [Standard error](#how-precise-is-a-sharpe-ratio) |
| How long a record do I need? | [Minimum track record](#how-long-a-record-is-needed) |
| I tried many strategies. Could the best be luck? | [Luck test](#could-the-best-of-many-be-luck) |
| The same, without the return series of every trial | [Deflated Sharpe ratio](#the-deflated-sharpe-ratio) |
| Does it earn anything beyond market exposure? | [Alpha](#alpha-return-beyond-market-exposure) |
| Does any of my strategies beat the benchmark? | [SPA](#does-any-strategy-beat-the-benchmark) |
| Does choosing the best in-sample work at all? | [PBO](#does-choosing-the-best-work) |

Two habits matter more than any formula. Count every strategy you tried, including the ones you
threw away. And fix the settings before you look at the results.

## The Sharpe ratio

```
S = mean(r) / sd(r)          sd divides by n - 1
```

A series that doesn't vary has no Sharpe ratio. Equity is rounded, so constant returns differ in
their last digits. tape therefore treats a standard deviation below one millionth of the largest
return as zero.

An account that reaches zero is ruined: that period returns −100% and every later one 0%. Those
later periods stay in the series.

## How precise is a Sharpe ratio?

```
SE(S) = sqrt( (1 - skew × S + (kurtosis - 1) / 4 × S²) / (n - 1) )
```

`skew` and `kurtosis` describe the returns (0 and 3 for a normal distribution). Bad days that are
larger than good ones, and fat tails, make the estimate less precise. A confidence interval is
`S ± z × SE`.

For daily data the first term dominates, so the annual standard error is close to
`sqrt(365 / days)`: about 2.0 after three months, 1.0 after a year and 0.7 after two. A three-month
test can't separate a Sharpe ratio of 2 from zero.

**Limits.** Assumes returns are independent over time and come from an unchanging distribution. It's
a large-sample formula: be wary below 30 periods, or when a few returns make up most of the result.
It doesn't allow for having picked the strategy out of many.

*Lo (2002), "The statistics of Sharpe ratios". Mertens (2002) added the skew and kurtosis terms.*

## Probabilistic Sharpe ratio

```
PSR(b) = Phi( (S - b) / SE(S) )
```

How confident the data makes us that the true Sharpe ratio is above `b`. This is one minus a
one-sided p-value. It isn't the probability that the strategy works, which would also depend on how
common working strategies are.

*Bailey and López de Prado (2012), "The Sharpe ratio efficient frontier".*

## How long a record is needed?

```
MinTRL = 1 + (1 - skew × S + (kurtosis - 1) / 4 × S²) × (z / (S - b))²
```

The number of periods after which the observed Sharpe ratio would be significantly above `b`, if it
stayed the same. Daily returns with a true annual Sharpe ratio of 1 need about 2.7 years at 95%
confidence, and that gives only an even chance of passing. For an 80% chance, allow about 6 years.

**Limits.** Uses the observed ratio, which is too high if you selected for it, so the answer is too
short.

## The stationary bootstrap

Several tests need to know what else could have happened. The stationary bootstrap builds
alternative histories by joining blocks of consecutive days from the real one. Each block starts at
a random day and has a random length averaging 10 days. Blocks keep short-term patterns, such as
volatile days coming together. Using the same days for every strategy keeps the correlation between
them.

**Limits.** It can only rearrange what happened. If the period had no crash, no resample has one.
Links that last much longer than a block are lost.

*Politis and Romano (1994), "The stationary bootstrap".*

## Could the best of many be luck?

This is tape's main luck figure.

1. Subtract each strategy's own average return. None has an edge now, but each keeps its volatility,
   tails and correlation with the others.
2. Resample days, using the same days for every strategy. Record the best Sharpe ratio.
3. Repeat 10,000 times.

The average of those is what the best strategy reaches by luck. The **p-value** is how often luck
does at least as well as the strategy you found:

```
p = (1 + number of resamples with best ≥ observed) / (resamples + 1)
```

A p-value of 0.10 means "luck alone does this well 10% of the time". It does **not** mean "there's a
90% chance the edge is real".

**Rarely active strategies.** A strategy that trades on 5 days out of 700 breaks this test. Some
resamples contain almost none of those days, so its variance collapses and its Sharpe ratio
explodes. Two settings deal with this:

- `min_active_periods` (60): strategies with fewer non-zero returns are left out *and reported*.
- `min_std_dev_ratio` (0.5): a resampled standard deviation is never taken as less than half the
  strategy's own.

These choices change the answer, so a new run should fix them in advance. For the published
experiment they were set after it had run. Here is what other choices give, with the engine as it was
on 31 December 2026:

| Average block | Active days required | Strategies | Lucky best, annual | p-value |
|---|---|---|---|---|
| 10 (default) | 60 (default) | 157 | 1.61 | 0.11 |
| 10 | none | 188 | 1.90 | 0.24 |
| 10 | 120 | 138 | 1.50 | 0.08 |
| 5 | 60 | 157 | 1.60 | 0.10 |
| 20 | 60 | 157 | 1.64 | 0.14 |
| 40 | 60 | 157 | 1.69 | 0.18 |

None of them makes the best strategy significant at 5%.

**Limits.** "No edge" here means an average return of zero. In a rising market, simply owning the
asset beats that, so a small p-value doesn't show skill. Test that separately with alpha or SPA. The
test covers only the strategies you pass in.

*Based on White (2000), "A reality check for data snooping".*

## The deflated Sharpe ratio

A formula for the same question, needing only the number of trials `N` and the variance `V` of a
lucky strategy's Sharpe ratio:

```
threshold = sqrt(V) × ( (1 - g) × Phi⁻¹(1 - 1/N) + g × Phi⁻¹(1 - 1/(N × e)) )
DSR       = PSR(threshold)                              g = 0.5772...
```

`V` should be sampling error alone, `1 / (n - 1)`. It's common to use the spread of the trials' own
Sharpe ratios instead. That is only right if none of them has an edge *or a handicap*. tape used to
do this. Many lab strategies steadily lost money to fees, that real difference was counted as luck,
and the threshold came out at 4.54 instead of about 1.9.

DSR is the confidence that the true Sharpe ratio is above the threshold. The best of `N` lucky
strategies scores about 0.5, so 0.6 is unremarkable. It isn't the chance that an edge is real.

**Limits.** Treats trials as independent, so similar strategies push the threshold too high. tape
reports it as a second opinion, next to the luck test.

*Bailey and López de Prado (2014), "The deflated Sharpe ratio".*

## Alpha: return beyond market exposure

A regression of the strategy's returns on the benchmark's:

```
r(t) = alpha + beta × b(t) + error(t)
```

`beta` is average market exposure: 0 for cash, 1 for holding. `alpha` is what's left, the part you
couldn't get by holding a fixed amount of the benchmark. Its standard error (Newey and West) allows
for changing volatility and for errors that are correlated over a few days. Alpha divided by its
standard error is its t-statistic. Above about 1.6 is significant at 5%, for one strategy chosen in
advance.

The lab's critic uses this. A strategy passes if alpha is at least one standard error above zero
over the whole training period and positive in both halves, it was active on at least 60 days with at
least 30 fills, and its rules are simple. That is a deliberately low bar for a further test, not a
verdict.

**Limits.** Beta is one average number. If exposure changes over time, alpha includes the effect of
that timing. Standard errors run slightly small on short records.

*Jensen (1968); Newey and West (1987, 1994).*

## Does any strategy beat the benchmark?

Hansen's test for superior predictive ability (SPA). With `d = r - benchmark` for each strategy:

```
T = max( 0, largest over strategies of  sqrt(n) × mean(d) / w )
```

where `w` is the standard deviation of `sqrt(n) × mean(d)`. The bootstrap then shows how large `T`
gets when no strategy is better. Strategies clearly worse than the benchmark stop counting, so adding
bad ones can't hide a good one. The lower and upper p-values bound the answer.

White's Reality Check comes with it. It's older and doesn't scale by risk, so volatile losers make it
too cautious. Prefer SPA.

The lab runs it twice:

- **Total return** against buy-and-hold. A strategy holding half as much of a rising market loses
  this by construction.
- **Beyond exposure**: `r - beta × b` against zero. This asks whether any strategy has alpha, after
  allowing for the number tried.

**Limits.** A large p-value means nothing was detected, not that nothing is there. Over a short or
volatile record even a good strategy won't be detected. Beta is estimated from the same data, which
the test ignores.

*Hansen (2005), "A test for superior predictive ability". White (2000).*

## Does choosing the best work?

The probability of backtest overfitting (PBO). Cut time into 16 blocks and take all 12,870 ways of
using half of them to choose the best strategy. PBO is how often that strategy then ranks in the
bottom half on the other blocks. Around 0.5 means choosing on past results is worthless. Near 0 means
the ranking persists.

**Limits.** It judges the selection process, not a strategy, and it's relative. If some strategies
reliably lose to fees, avoiding them counts as success even when nothing makes money. Strategies that
mostly hold the market also rank consistently. It isn't a p-value, and moving the block boundaries by
a few days can shift it by several points. It isn't part of the lab's report for these reasons.

*Bailey, Borwein, López de Prado and Zhu (2017), "The probability of backtest overfitting".*

## What none of this can fix

- **Trials nobody counted.** Ideas dropped early, earlier experiments, and choices made after reading
  about what worked are all trials.
- **A reused test period.** It's only unseen once.
- **An unrepresentative past.** Every measure here assumes the future resembles the data.
- **A wrong backtest.** Look-ahead, free fills and missing costs produce very significant results.

## Regenerating the published experiment

```sh
./results/lab/regenerate.sh
```

This re-scores the saved strategies, rewrites the reports in `results/lab/full-1` and updates the
site's copy. It calls no model. Bars must be in `data/`, or wherever `TAPE_DATA_DIR` points.

`returns.jsonl` in the same folder holds every strategy's daily returns and run hashes, with
buy-and-hold on the first line, so each figure can be recomputed without the engine.
