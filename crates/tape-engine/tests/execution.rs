//! Regression tests for ways a backtest can quietly flatter a strategy.
//! Each was a real defect found by auditing the engine in December 2026.

use std::convert::Infallible;

use tape_core::{
    Bar, Instrument, InstrumentId, Liquidity, MarketEvent, Money, OrderId, OrderRequest, Price,
    Qty, Side, TimeDelta, TimeInForce, Timestamp, Trade,
};
use tape_engine::{
    Backtest, BacktestConfig, BacktestResult, CancelReason, Context, EngineError, ExecutionModel,
    OrderStatus, RejectReason, Strategy,
};

const A: InstrumentId = InstrumentId(1);
const B: InstrumentId = InstrumentId(2);

fn p(s: &str) -> Price {
    s.parse().unwrap()
}

fn q(s: &str) -> Qty {
    s.parse().unwrap()
}

fn m(s: &str) -> Money {
    s.parse().unwrap()
}

fn t0() -> Timestamp {
    Timestamp::from_ymd(2024, 1, 1)
}

/// The `n`-th one-minute bar, with prices as (open, high, low, close).
fn bar(id: InstrumentId, n: i64, ohlc: (&str, &str, &str, &str)) -> MarketEvent {
    bar_of(id, n, 1, ohlc)
}

fn bar_of(
    id: InstrumentId,
    n: i64,
    mins: i64,
    (open, high, low, close): (&str, &str, &str, &str),
) -> MarketEvent {
    let open_ts = t0() + TimeDelta::from_mins(n * mins);
    MarketEvent::Bar(Bar {
        open_ts,
        close_ts: open_ts + TimeDelta::from_mins(mins),
        instrument: id,
        open: p(open),
        high: p(high),
        low: p(low),
        close: p(close),
        volume: q("1000000"),
    })
}

fn flat(id: InstrumentId, n: i64, price: &str) -> MarketEvent {
    bar(id, n, (price, price, price, price))
}

fn trade(ms: i64, price: &str, qty: &str) -> MarketEvent {
    MarketEvent::Trade(Trade {
        ts: t0() + TimeDelta::from_millis(ms),
        instrument: A,
        price: p(price),
        qty: q(qty),
        aggressor: Side::Buy,
    })
}

enum Act {
    Send(OrderRequest),
    Cancel(u64),
}

/// Does scripted things on the n-th market event.
struct Script(Vec<(usize, Act)>, usize);

impl Script {
    fn new(plan: Vec<(usize, Act)>) -> Self {
        Self(plan, 0)
    }

    fn sending(plan: Vec<(usize, OrderRequest)>) -> Self {
        Self::new(plan.into_iter().map(|(n, o)| (n, Act::Send(o))).collect())
    }
}

impl Strategy for Script {
    fn name(&self) -> String {
        "script".into()
    }

    fn on_market(&mut self, ctx: &mut Context<'_>, _event: &MarketEvent) {
        for (n, act) in &self.0 {
            if *n == self.1 {
                match act {
                    Act::Send(order) => {
                        ctx.submit(order.clone());
                    }
                    Act::Cancel(id) => ctx.cancel(OrderId(*id)),
                }
            }
        }
        self.1 += 1;
    }
}

fn naive_with(change: impl FnOnce(&mut BacktestConfig)) -> BacktestConfig {
    let mut config = BacktestConfig {
        initial_cash: m("10000"),
        execution: ExecutionModel::naive(),
        ..BacktestConfig::default()
    };
    change(&mut config);
    config
}

fn try_run(
    config: BacktestConfig,
    events: Vec<MarketEvent>,
    mut script: Script,
) -> Result<BacktestResult, EngineError> {
    let instrument =
        |id: InstrumentId| Instrument::new(id, format!("I{id}"), p("0.01"), q("0.001"));
    Backtest::new(config, [instrument(A), instrument(B)])
        .run(&mut script, events.into_iter().map(Ok::<_, Infallible>))
}

fn run(config: BacktestConfig, events: Vec<MarketEvent>, script: Script) -> BacktestResult {
    try_run(config, events, script).unwrap()
}

fn buy(id: InstrumentId, qty: &str) -> OrderRequest {
    OrderRequest::market(id, Side::Buy, q(qty))
}

fn sell(id: InstrumentId, qty: &str) -> OrderRequest {
    OrderRequest::market(id, Side::Sell, q(qty))
}

fn equity(result: &BacktestResult) -> Vec<Money> {
    result.equity.iter().map(|point| point.equity).collect()
}

#[test]
fn an_order_that_arrives_mid_bar_waits_for_the_next_bar() {
    let events = || {
        vec![
            flat(A, 0, "100"),
            bar(A, 1, ("100", "150", "100", "150")),
            flat(A, 2, "150"),
        ]
    };
    let fill_with_latency = |ms| {
        let config = naive_with(|c| c.execution.latency = TimeDelta::from_millis(ms));
        run(config, events(), Script::sending(vec![(0, buy(A, "1"))])).fills[0].price
    };
    // Within the tolerance, the open stands in for the price it met.
    assert_eq!(fill_with_latency(0), p("100"));
    assert_eq!(fill_with_latency(1_000), p("100"));
    // Later than that, the open was history before the order existed.
    assert_eq!(fill_with_latency(1_001), p("150"));
    assert_eq!(fill_with_latency(59_999), p("150"));
}

#[test]
fn a_fast_signal_cannot_buy_a_slow_bars_past_open() {
    // B ticks every minute; A trades in hourly bars. B's signal comes 30
    // minutes into A's bar, after A has already doubled.
    let mut events: Vec<MarketEvent> = (0..120).map(|n| flat(B, n, "1")).collect();
    events.push(bar_of(A, 0, 60, ("100", "200", "100", "200")));
    events.push(bar_of(A, 1, 60, ("200", "200", "200", "200")));
    events.sort_by_key(MarketEvent::ts);
    let result = run(
        naive_with(|_| {}),
        events,
        Script::sending(vec![(29, buy(A, "1"))]),
    );
    assert_eq!(result.fills[0].price, p("200"));
}

#[test]
fn a_resting_limit_ignores_lows_from_before_it_arrived() {
    let config = naive_with(|c| c.execution.latency = TimeDelta::from_secs(59));
    let events = vec![
        flat(A, 0, "100"),
        bar(A, 1, ("100", "100", "90", "100")),
        flat(A, 2, "100"),
    ];
    let limit = OrderRequest::limit(A, Side::Buy, q("1"), p("95"));
    let result = run(config, events, Script::sending(vec![(0, limit)]));
    assert!(result.fills.is_empty());
}

#[test]
fn a_cancel_that_lands_mid_bar_cannot_dodge_that_bars_fill() {
    let events = || {
        vec![
            flat(A, 0, "100"),
            flat(A, 1, "100"),
            bar(A, 2, ("100", "100", "90", "90")),
            flat(A, 3, "90"),
        ]
    };
    let status_with_latency = |secs| {
        let config = naive_with(|c| c.execution.latency = TimeDelta::from_secs(secs));
        let limit = OrderRequest::limit(A, Side::Buy, q("1"), p("95"));
        let plan = vec![(0, Act::Send(limit)), (1, Act::Cancel(1))];
        run(config, events(), Script::new(plan)).orders[0].status
    };
    let cancelled = OrderStatus::Cancelled(CancelReason::Requested);
    assert_eq!(status_with_latency(0), cancelled);
    assert_eq!(status_with_latency(1), cancelled);
    assert_eq!(status_with_latency(30), OrderStatus::Filled);
}

#[test]
fn a_mid_bar_cancel_still_cancels_when_nothing_filled() {
    let config = naive_with(|c| c.execution.latency = TimeDelta::from_secs(30));
    let limit = OrderRequest::limit(A, Side::Buy, q("1"), p("50"));
    let events = (0..5).map(|n| flat(A, n, "100")).collect();
    let plan = vec![(0, Act::Send(limit)), (2, Act::Cancel(1))];
    let result = run(config, events, Script::new(plan));
    assert_eq!(
        result.orders[0].status,
        OrderStatus::Cancelled(CancelReason::Requested)
    );
    assert_eq!(
        result.orders[0].finished_at,
        Some(t0() + TimeDelta::from_mins(4))
    );
}

#[test]
fn equity_does_not_depend_on_instrument_order() {
    // Half in A, half in B. A halves while B gains the same amount, so the
    // account is worth 10,000 throughout.
    let curve = |b_first: bool| {
        let mut events = vec![];
        for (n, (a, b)) in [("100", "100"), ("100", "100"), ("50", "150"), ("50", "150")]
            .into_iter()
            .enumerate()
        {
            let mut step = vec![flat(A, n as i64, a), flat(B, n as i64, b)];
            if b_first {
                step.reverse();
            }
            events.extend(step);
        }
        let plan = vec![(0, buy(A, "50")), (0, buy(B, "50"))];
        run(naive_with(|_| {}), events, Script::sending(plan))
    };
    let (a_first, b_first) = (curve(false), curve(true));
    assert_eq!(equity(&a_first), vec![m("10000"); 4]);
    assert_eq!(a_first.equity, b_first.equity);
    assert_eq!(a_first.final_equity, m("10000"));
}

#[test]
fn the_last_equity_point_is_the_final_equity() {
    let events = vec![
        flat(A, 0, "100"),
        flat(B, 0, "100"),
        flat(A, 1, "100"),
        flat(B, 1, "100"),
        flat(A, 2, "110"),
        flat(B, 2, "120"),
    ];
    let plan = vec![(0, buy(A, "10")), (0, buy(B, "10"))];
    let result = run(naive_with(|_| {}), events, Script::sending(plan));
    assert_eq!(result.equity.last().unwrap().equity, m("10300"));
    assert_eq!(result.final_equity, m("10300"));
}

/// Switches the whole account from A to B at each instant's end.
struct Rotate(u32);

impl Strategy for Rotate {
    fn name(&self) -> String {
        "rotate".into()
    }

    fn on_market(&mut self, _ctx: &mut Context<'_>, _event: &MarketEvent) {}

    fn on_step(&mut self, ctx: &mut Context<'_>, events: &[MarketEvent]) {
        assert_eq!(events.len(), 2, "both bars arrive together");
        self.0 += 1;
        match self.0 {
            1 => {
                ctx.submit(buy(A, "99"));
            }
            // The purchase goes first: order of sending must not matter.
            3 => {
                ctx.submit(buy(B, "98"));
                ctx.submit(sell(A, "99"));
            }
            _ => {}
        }
    }
}

#[test]
fn a_sale_can_fund_a_purchase_at_the_same_open() {
    let events: Vec<_> = (0..5)
        .flat_map(|n| [flat(A, n, "100"), flat(B, n, "100")])
        .collect();
    let config = BacktestConfig {
        initial_cash: m("10000"),
        ..BacktestConfig::default()
    };
    let instruments = [A, B].map(|id| Instrument::new(id, "X", p("0.01"), q("0.001")));
    let result = Backtest::new(config, instruments)
        .run(&mut Rotate(0), events.into_iter().map(Ok::<_, Infallible>))
        .unwrap();
    assert!(
        result
            .orders
            .iter()
            .all(|o| o.status == OrderStatus::Filled),
        "{:?}",
        result.orders
    );
    assert_eq!(result.final_positions, vec![(B, q("98"))]);
    assert!(!result.final_cash.is_negative());
}

#[test]
fn a_purchase_is_cancelled_if_its_funding_sale_cannot_fill() {
    // B's market is open but A's isn't, so the sale has to wait.
    let mut events: Vec<_> = (0..3)
        .flat_map(|n| [flat(A, n, "100"), flat(B, n, "100")])
        .collect();
    events.extend([flat(B, 3, "100"), flat(B, 4, "100")]);
    let plan = vec![(0, buy(A, "100")), (5, sell(A, "100")), (5, buy(B, "100"))];
    let result = run(naive_with(|_| {}), events, Script::sending(plan));
    assert_eq!(
        result.orders[2].status,
        OrderStatus::Cancelled(CancelReason::InsufficientCash)
    );
}

#[test]
fn proceeds_from_later_in_a_bar_cannot_pay_for_its_open() {
    let events = vec![
        flat(A, 0, "100"),
        flat(B, 0, "100"),
        flat(A, 1, "100"),
        flat(B, 1, "100"),
        bar(A, 2, ("100", "120", "100", "100")),
        flat(B, 2, "100"),
    ];
    let take_profit = OrderRequest::limit(A, Side::Sell, q("100"), p("110"));
    let plan = vec![
        (0, buy(A, "100")),
        (3, take_profit),
        (3, buy(B, "100")), // no cash until the profit is taken
    ];
    let result = run(naive_with(|_| {}), events, Script::sending(plan));
    assert_eq!(
        result.orders[2].status,
        OrderStatus::Rejected(RejectReason::InsufficientCash)
    );
}

#[test]
fn a_limit_at_the_last_price_does_not_dodge_the_spread() {
    let config = || naive_with(|c| c.execution.slippage_ppm = 200);
    let limit = || OrderRequest::limit(A, Side::Buy, q("1"), p("100"));
    // Never comes down far enough for a buyer paying the spread.
    let shallow = vec![flat(A, 0, "100"), bar(A, 1, ("100", "101", "99.99", "101"))];
    let result = run(config(), shallow, Script::sending(vec![(0, limit())]));
    assert!(result.fills.is_empty(), "{:?}", result.fills);
    // Falls through the limit by more than the spread, so it's hit.
    let deep = vec![flat(A, 0, "100"), bar(A, 1, ("100", "101", "99.9", "101"))];
    let result = run(config(), deep, Script::sending(vec![(0, limit())]));
    assert_eq!(result.fills[0].price, p("100"));
    assert_eq!(result.fills[0].liquidity, Liquidity::Maker);
}

#[test]
fn an_immediate_or_cancel_limit_never_rests() {
    let limit =
        OrderRequest::limit(A, Side::Buy, q("1"), p("95")).with_time_in_force(TimeInForce::Ioc);
    let events = vec![
        flat(A, 0, "100"),
        bar(A, 1, ("100", "100", "90", "95")), // trades through 95, but later
        flat(A, 2, "90"),
    ];
    let result = run(
        naive_with(|_| {}),
        events,
        Script::sending(vec![(0, limit)]),
    );
    assert_eq!(
        result.orders[0].status,
        OrderStatus::Cancelled(CancelReason::ImmediateOrCancel)
    );
}

#[test]
fn cash_is_reserved_across_instruments() {
    let events = vec![
        flat(A, 0, "100"),
        flat(B, 0, "100"),
        flat(A, 1, "100"),
        flat(B, 1, "100"),
    ];
    let bid = |id| OrderRequest::limit(id, Side::Buy, q("90"), p("99"));
    let result = run(
        naive_with(|_| {}),
        events,
        Script::sending(vec![(1, bid(A)), (1, bid(B))]),
    );
    assert_eq!(
        result.orders[1].status,
        OrderStatus::Rejected(RejectReason::InsufficientCash)
    );
}

#[test]
fn with_a_volume_cap_market_orders_work_through_successive_trades() {
    let config = naive_with(|c| c.execution.max_bar_participation_ppm = Some(100_000));
    let events = vec![
        trade(0, "100", "1"),
        trade(10, "100", "2"),
        trade(20, "101", "2"),
        trade(30, "102", "50"),
    ];
    let result = run(config, events, Script::sending(vec![(0, buy(A, "5"))]));
    let fills: Vec<_> = result.fills.iter().map(|f| (f.price, f.qty)).collect();
    assert_eq!(
        fills,
        vec![(p("100"), q("2")), (p("101"), q("2")), (p("102"), q("1"))]
    );
}

#[test]
fn orders_at_the_open_get_the_volume_before_orders_later_in_the_bar() {
    let config = naive_with(|c| c.execution.max_bar_participation_ppm = Some(1)); // 1 unit a bar
    let events = vec![
        flat(A, 0, "100"),
        flat(A, 1, "100"),
        bar(A, 2, ("100", "100", "90", "95")),
    ];
    let plan = vec![
        (0, OrderRequest::limit(A, Side::Buy, q("1"), p("95"))),
        (1, buy(A, "1")),
    ];
    let result = run(config, events, Script::sending(plan));
    assert_eq!(result.orders[1].filled, q("1"));
    assert_eq!(result.orders[0].filled, Qty::ZERO);
}

#[test]
fn shorts_need_equity_behind_them() {
    let config = || naive_with(|c| c.allow_short = true);
    let events = |last: &str| vec![flat(A, 0, "100"), flat(A, 1, "100"), flat(A, 2, last)];
    let too_big = run(
        config(),
        events("100"),
        Script::sending(vec![(0, sell(A, "101"))]),
    );
    assert_eq!(
        too_big.orders[0].status,
        OrderStatus::Rejected(RejectReason::InsufficientCash)
    );
    let covered = run(
        config(),
        events("90"),
        Script::sending(vec![(0, sell(A, "100"))]),
    );
    assert_eq!(covered.final_equity, m("11000"));
    // Doubling wipes out a fully extended short; the run must not carry on
    // and "recover" from below zero.
    let ruined = try_run(
        config(),
        events("200"),
        Script::sending(vec![(0, sell(A, "100"))]),
    );
    assert!(matches!(ruined, Err(EngineError::Bankrupt(_))));
}

/// Every setting on [`ExecutionModel`] has to be able to change a result. A
/// setting that can't is a claim the engine doesn't keep.
#[test]
fn every_execution_setting_matters() {
    let events = || -> Vec<MarketEvent> {
        (0..40)
            .map(|n| {
                let base = 100 + (n * 7) % 13;
                let s = |v: i64| v.to_string();
                bar(A, n, (&s(base), &s(base + 3), &s(base - 3), &s(base + 1)))
            })
            .collect()
    };
    let script = || {
        Script::sending(vec![
            (1, OrderRequest::limit(A, Side::Buy, q("1"), p("98"))),
            (2, buy(A, "5")),
            (9, OrderRequest::limit(A, Side::Sell, q("1"), p("112"))),
            (20, sell(A, "2")),
        ])
    };
    let base = run(naive_with(|_| {}), events(), script());
    type Change = fn(&mut ExecutionModel);
    let changes: [(&str, Change); 6] = [
        ("latency", |e| e.latency = TimeDelta::from_secs(5)),
        ("maker fee", |e| e.fees.maker_ppm = 1_000),
        ("taker fee", |e| e.fees.taker_ppm = 1_000),
        ("slippage", |e| e.slippage_ppm = 200),
        ("volume cap", |e| e.max_bar_participation_ppm = Some(1)),
        ("trade-through", |e| e.require_trade_through = true),
    ];
    for (name, change) in changes {
        let changed = run(naive_with(|c| change(&mut c.execution)), events(), script());
        assert_ne!(base.run_hash, changed.run_hash, "{name} changed nothing");
    }
    let late = |tolerance| {
        let config = naive_with(|c| {
            c.execution.latency = TimeDelta::from_secs(5);
            c.execution.open_tolerance = TimeDelta::from_secs(tolerance);
        });
        run(config, events(), script()).run_hash
    };
    assert_ne!(late(1), late(10), "open tolerance changed nothing");
}
