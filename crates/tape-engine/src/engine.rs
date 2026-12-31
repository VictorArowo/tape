//! The event loop and the simulated exchange.
//!
//! Two queues drive a run: market events from the data, in time order, and
//! commands from the strategy (submits and cancels), each scheduled to
//! arrive after the configured latency. The loop always takes whichever is
//! earlier. When they share a timestamp the market event goes first, so an
//! order arriving at time `t` can never match a trade that printed at `t`.
//!
//! Events that share a timestamp (different instruments' bars closing
//! together) are one step: every order is matched, every price is marked and
//! equity is measured once, and only then does the strategy hear about any of
//! it. Results therefore don't depend on the order instruments are listed in.
//!
//! Order fills follow these rules, from the moment an order arrives:
//!
//! - **Bars that were already under way** when an order arrived can't fill
//!   it: the open, and possibly the high and low, are prices from before it
//!   existed. The order waits for the next bar. `open_tolerance` says how
//!   late an order may be and still get the open; without some allowance, 100
//!   ms of latency would cost a whole bar. A cancel that arrives mid-bar
//!   likewise can't undo a fill in that bar, since the bar doesn't say which
//!   came first.
//! - **At the open**, market orders and marketable limits fill at the open
//!   (or at the next trade), moved against the order by the slippage
//!   setting. Sells go before buys, so a sale can fund a purchase.
//! - **During the bar**, resting limits and stops fill. Buys go before
//!   sells, because nothing says a sale happened first, so its proceeds
//!   can't be spent until the next step.
//! - **Limit orders** treat slippage as half the spread: a bar's prices must
//!   cross the limit by that much, whether the order is aggressive or
//!   resting. Otherwise placing a limit at the last price would dodge the
//!   cost of crossing the spread. Trades carry their own evidence, so on
//!   trade data a resting order needs a print through (or, if the model
//!   allows, at) its price.
//! - **Stop orders** trigger when the market reaches the trigger price and
//!   then fill like market orders. If a bar opens beyond the trigger, the
//!   fill is at the open, not the trigger: gaps hurt.
//! - **Immediate-or-cancel** orders get one look at the open and never rest.
//! - Each bar's fills are capped at a share of its volume. On trade data, a
//!   resting order can't fill more than the trade that crossed it, and when
//!   the volume cap is on, neither can a market order: it works through
//!   successive trades until it's done.
//! - A fill that would overdraw cash, or sell more than is held on a
//!   spot account, cancels the order instead. Short positions must be fully
//!   covered by equity when opened, and a run whose equity reaches zero stops.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::error::Error;

use thiserror::Error;

use tape_core::{
    Fill, Instrument, InstrumentId, Liquidity, MarketEvent, Money, OrderId, OrderRequest,
    OrderType, Price, Qty, Side, TimeInForce, Timestamp,
};

use crate::config::{BacktestConfig, PPM};
use crate::portfolio::Portfolio;
use crate::report::{BacktestResult, EquityPoint, OrderRecord, OrderStatus, fingerprint};
use crate::strategy::{
    CancelReason, Command, Context, OpenOrder, OrderState, OrderUpdate, RejectReason, Strategy,
};

/// A strategy that keeps sending commands at one instant without time
/// moving forward (for example resubmitting every rejected order with zero
/// latency) would otherwise loop forever.
const MAX_COMMANDS_PER_INSTANT: u32 = 100_000;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("market data error: {0}")]
    Data(Box<dyn Error + Send + Sync>),
    #[error("market data goes backwards: {previous} then {next}")]
    OutOfOrder {
        previous: Timestamp,
        next: Timestamp,
    },
    #[error("market data for unknown instrument {0}")]
    UnknownInstrument(InstrumentId),
    #[error(
        "strategy sent more than {MAX_COMMANDS_PER_INSTANT} commands at {0} without time advancing"
    )]
    RunawayStrategy(Timestamp),
    #[error("account went bankrupt at {0}: equity reached zero with short positions open")]
    Bankrupt(Timestamp),
    #[error("strategy aborted at {at}: {reason}")]
    StrategyAborted { at: Timestamp, reason: String },
}

pub struct Backtest {
    config: BacktestConfig,
    instruments: BTreeMap<InstrumentId, Instrument>,
}

impl Backtest {
    pub fn new(config: BacktestConfig, instruments: impl IntoIterator<Item = Instrument>) -> Self {
        let instruments = instruments.into_iter().map(|i| (i.id, i)).collect();
        Self {
            config,
            instruments,
        }
    }

    pub fn config(&self) -> &BacktestConfig {
        &self.config
    }

    pub fn run<E>(
        &self,
        strategy: &mut dyn Strategy,
        events: impl IntoIterator<Item = Result<MarketEvent, E>>,
    ) -> Result<BacktestResult, EngineError>
    where
        E: Into<Box<dyn Error + Send + Sync>>,
    {
        let mut run = Run::new(&self.config, &self.instruments);
        let mut events = events.into_iter();
        let mut last_pulled: Option<Timestamp> = None;
        let mut pull = || -> Result<Option<MarketEvent>, EngineError> {
            match events.next() {
                None => Ok(None),
                Some(Err(err)) => Err(EngineError::Data(err.into())),
                Some(Ok(event)) => {
                    if !self.instruments.contains_key(&event.instrument()) {
                        return Err(EngineError::UnknownInstrument(event.instrument()));
                    }
                    if let Some(previous) = last_pulled
                        && event.ts() < previous
                    {
                        return Err(EngineError::OutOfOrder {
                            previous,
                            next: event.ts(),
                        });
                    }
                    last_pulled = Some(event.ts());
                    Ok(Some(event))
                }
            }
        };

        let mut next = pull()?;
        let mut step: Vec<MarketEvent> = Vec::new();
        run.now = next.as_ref().map_or(Timestamp::EPOCH, MarketEvent::ts);
        run.callback(strategy, |s, ctx| s.on_start(ctx));
        run.check_abort()?;

        let mut instant = (run.now, 0_u32);
        while let Some(event) = next.take() {
            let command_due = run.schedule.peek().map(|Reverse((ts, _))| *ts);
            match command_due {
                Some(due) if due < event.ts() => {
                    next = Some(event);
                    if instant.0 == due {
                        instant.1 += 1;
                        if instant.1 > MAX_COMMANDS_PER_INSTANT {
                            return Err(EngineError::RunawayStrategy(due));
                        }
                    } else {
                        instant = (due, 1);
                    }
                    run.process_command(strategy);
                }
                _ => {
                    let ts = event.ts();
                    step.clear();
                    step.push(event);
                    next = pull()?;
                    // Several prints of one instrument at one instant happened
                    // in sequence, so a repeat starts a new step.
                    while let Some(event) = next.take_if(|event| {
                        event.ts() == ts
                            && step.iter().all(|e| e.instrument() != event.instrument())
                    }) {
                        step.push(event);
                        next = pull()?;
                    }
                    run.process_step(strategy, &step);
                    if next.as_ref().is_none_or(|event| event.ts() > ts) {
                        run.sample_equity(false);
                        run.check_solvent()?;
                    }
                }
            }
            run.check_abort()?;
        }

        run.finish(strategy);
        run.check_abort()?;
        Ok(run.into_result(strategy.name()))
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Mode {
    /// Fills at the next price: a bar's open, or the next trade.
    Taker,
    /// A limit order waiting for the market to come to it.
    Resting,
    /// A stop order waiting for its trigger.
    StopPending,
}

struct Working {
    request: OrderRequest,
    remaining: Qty,
    mode: Mode,
    arrived_at: Timestamp,
    /// A cancel that arrived while a bar was in progress. It applies once
    /// that bar has had its chance to fill the order.
    cancel_at: Option<Timestamp>,
}

enum Notice {
    Fill(Fill),
    Order(OrderUpdate),
}

/// Remaining capacity for fills within one market event.
struct Capacity {
    /// Bar volume still available under the participation cap.
    bar_volume: Option<Qty>,
    /// Trade quantity still available.
    trade_qty: Option<Qty>,
}

impl Capacity {
    fn take(&mut self, qty: Qty) {
        for left in [&mut self.bar_volume, &mut self.trade_qty]
            .into_iter()
            .flatten()
        {
            *left = (*left - qty).max(Qty::ZERO);
        }
    }
}

struct Run<'a> {
    config: &'a BacktestConfig,
    instruments: &'a BTreeMap<InstrumentId, Instrument>,
    now: Timestamp,
    portfolio: Portfolio,
    marks: BTreeMap<InstrumentId, Price>,
    /// When each instrument's latest bar closed, if its latest event was a
    /// bar: the next one is then under way.
    bar_closed: BTreeMap<InstrumentId, Timestamp>,
    open_orders: BTreeMap<OrderId, OpenOrder>,
    working: BTreeMap<OrderId, Working>,
    records: BTreeMap<OrderId, OrderRecord>,
    fills: Vec<Fill>,
    equity: Vec<EquityPoint>,
    next_sample: Option<Timestamp>,
    schedule: BinaryHeap<Reverse<(Timestamp, u64)>>,
    scheduled: BTreeMap<u64, Command>,
    seq: u64,
    next_order_id: u64,
    outbox: Vec<Command>,
    notices: Vec<Notice>,
    events: u64,
    span: Option<(Timestamp, Timestamp)>,
    aborted: Option<String>,
}

impl<'a> Run<'a> {
    fn new(
        config: &'a BacktestConfig,
        instruments: &'a BTreeMap<InstrumentId, Instrument>,
    ) -> Self {
        Self {
            config,
            instruments,
            now: Timestamp::EPOCH,
            portfolio: Portfolio::new(config.initial_cash),
            marks: BTreeMap::new(),
            bar_closed: BTreeMap::new(),
            open_orders: BTreeMap::new(),
            working: BTreeMap::new(),
            records: BTreeMap::new(),
            fills: Vec::new(),
            equity: Vec::new(),
            next_sample: None,
            schedule: BinaryHeap::new(),
            scheduled: BTreeMap::new(),
            seq: 0,
            next_order_id: 0,
            outbox: Vec::new(),
            notices: Vec::new(),
            events: 0,
            span: None,
            aborted: None,
        }
    }

    fn check_abort(&mut self) -> Result<(), EngineError> {
        match self.aborted.take() {
            Some(reason) => Err(EngineError::StrategyAborted {
                at: self.now,
                reason,
            }),
            None => Ok(()),
        }
    }

    /// Runs a strategy callback, then schedules whatever it sent.
    fn callback(
        &mut self,
        strategy: &mut dyn Strategy,
        f: impl FnOnce(&mut dyn Strategy, &mut Context<'_>),
    ) {
        let mut ctx = Context {
            now: self.now,
            portfolio: &self.portfolio,
            marks: &self.marks,
            instruments: self.instruments,
            open_orders: &self.open_orders,
            fees: &self.config.execution.fees,
            next_order_id: &mut self.next_order_id,
            outbox: &mut self.outbox,
            abort: &mut self.aborted,
        };
        f(strategy, &mut ctx);
        let arrival = self.now + self.config.execution.latency;
        for command in std::mem::take(&mut self.outbox) {
            if let Command::Submit(id, request) = &command {
                self.open_orders.insert(
                    *id,
                    OpenOrder {
                        request: request.clone(),
                        remaining: request.qty,
                        state: OrderState::InFlight,
                    },
                );
                self.records.insert(
                    *id,
                    OrderRecord {
                        id: *id,
                        request: request.clone(),
                        submitted_at: self.now,
                        arrived_at: None,
                        finished_at: None,
                        filled: Qty::ZERO,
                        status: OrderStatus::InFlight,
                    },
                );
            }
            self.seq += 1;
            self.schedule.push(Reverse((arrival, self.seq)));
            self.scheduled.insert(self.seq, command);
        }
    }

    /// Delivers queued fills and order updates to the strategy. Callbacks
    /// can queue more, so this drains until nothing is left.
    fn deliver(&mut self, strategy: &mut dyn Strategy) {
        while !self.notices.is_empty() {
            for notice in std::mem::take(&mut self.notices) {
                match notice {
                    Notice::Fill(fill) => self.callback(strategy, |s, ctx| s.on_fill(ctx, &fill)),
                    Notice::Order(update) => {
                        self.callback(strategy, |s, ctx| s.on_order(ctx, &update));
                    }
                }
            }
        }
    }

    fn finish_order(&mut self, id: OrderId, status: OrderStatus) {
        self.working.remove(&id);
        self.open_orders.remove(&id);
        if let Some(record) = self.records.get_mut(&id) {
            record.status = status;
            record.finished_at = Some(self.now);
        }
    }

    fn cancel(&mut self, id: OrderId, reason: CancelReason) {
        let remaining = self
            .open_orders
            .get(&id)
            .map_or(Qty::ZERO, |order| order.remaining);
        self.finish_order(id, OrderStatus::Cancelled(reason));
        self.notices.push(Notice::Order(OrderUpdate::Cancelled {
            id,
            ts: self.now,
            remaining,
            reason,
        }));
    }

    fn reject(&mut self, id: OrderId, reason: RejectReason) {
        self.finish_order(id, OrderStatus::Rejected(reason));
        self.notices.push(Notice::Order(OrderUpdate::Rejected {
            id,
            ts: self.now,
            reason,
        }));
    }

    fn process_command(&mut self, strategy: &mut dyn Strategy) {
        let Reverse((ts, seq)) = self.schedule.pop().expect("caller checked the schedule");
        self.now = ts;
        match self
            .scheduled
            .remove(&seq)
            .expect("scheduled command exists")
        {
            Command::Submit(id, request) => self.arrive(id, request),
            Command::Cancel(id) => self.request_cancel(id),
        }
        self.deliver(strategy);
    }

    /// Whether an order (or cancel) that arrived at `arrived` was too late for
    /// a bar that opened at `open`.
    fn missed_open(&self, arrived: Timestamp, open: Timestamp) -> bool {
        arrived > open + self.config.execution.open_tolerance
    }

    fn request_cancel(&mut self, id: OrderId) {
        let Some(w) = self.working.get(&id) else {
            return;
        };
        // If a bar is in progress that could fill this order, whether the
        // fill or the cancel came first is unknowable. Assume the fill did.
        let exposed = self
            .bar_closed
            .get(&w.request.instrument)
            .is_some_and(|&open| {
                self.missed_open(self.now, open) && !self.missed_open(w.arrived_at, open)
            });
        if exposed {
            let now = self.now;
            let w = self.working.get_mut(&id).expect("working");
            w.cancel_at.get_or_insert(now);
        } else {
            self.cancel(id, CancelReason::Requested);
        }
    }

    /// Price used to estimate what an order will cost.
    fn reference_price(&self, request: &OrderRequest) -> Option<Price> {
        match request.order_type {
            OrderType::Limit { price } => Some(price),
            OrderType::Stop { trigger } => Some(trigger),
            OrderType::Market => self.marks.get(&request.instrument).copied(),
        }
    }

    fn estimated_cost(&self, request: &OrderRequest, qty: Qty) -> Money {
        let taker_ppm = self.config.execution.fees.taker_ppm;
        self.reference_price(request).map_or(Money::ZERO, |price| {
            (price * qty).mul_ratio(PPM + taker_ppm, PPM)
        })
    }

    /// Quantity of an instrument already promised to working sell orders.
    fn committed_sells(&self, instrument: InstrumentId) -> Qty {
        self.working
            .values()
            .filter(|w| w.request.instrument == instrument && w.request.side == Side::Sell)
            .map(|w| w.remaining)
            .sum()
    }

    /// What market sells sent no later than `buy` should bring in. They fill
    /// at the open, before any buy does, so a rotation can sell one holding
    /// and buy another in one go. If a sale falls short, the fill-time cash
    /// check still cancels the purchase.
    fn expected_proceeds(&self, buy: OrderId) -> Money {
        let sent = |id: &OrderId| self.records.get(id).map(|record| record.submitted_at);
        let buy_sent = sent(&buy);
        let execution = &self.config.execution;
        let kept_ppm = PPM - execution.fees.taker_ppm - execution.slippage_ppm;
        self.open_orders
            .iter()
            .filter(|(id, order)| {
                order.request.side == Side::Sell
                    && order.request.order_type == OrderType::Market
                    && sent(id) <= buy_sent
            })
            .map(|(_, order)| {
                let request = &order.request;
                let held = self.portfolio.position(request.instrument);
                let qty = order.remaining.min(held.max(Qty::ZERO));
                self.reference_price(request)
                    .map_or(Money::ZERO, |price| (price * qty).mul_ratio(kept_ppm, PPM))
            })
            .sum()
    }

    /// Opening a short needs equity to cover every short position in full.
    fn check_short(&self, request: &OrderRequest) -> Result<(), RejectReason> {
        let after = |instrument: InstrumentId| {
            let extra = if instrument == request.instrument {
                request.qty
            } else {
                Qty::ZERO
            };
            self.portfolio.position(instrument) - self.committed_sells(instrument) - extra
        };
        if !after(request.instrument).is_negative() {
            return Ok(());
        }
        let price = |instrument: InstrumentId| {
            self.marks.get(&instrument).copied().or_else(|| {
                (instrument == request.instrument)
                    .then(|| self.reference_price(request))
                    .flatten()
            })
        };
        let mut short = Money::ZERO;
        for &instrument in self.instruments.keys() {
            let qty = after(instrument);
            if qty.is_negative() {
                let price = price(instrument).ok_or(RejectReason::InsufficientCash)?;
                short += price * -qty;
            }
        }
        if short > self.portfolio.equity(&self.marks) {
            return Err(RejectReason::InsufficientCash);
        }
        Ok(())
    }

    fn check_solvent(&self) -> Result<(), EngineError> {
        if self.config.allow_short
            && self.portfolio.positions().any(|(_, qty)| qty.is_negative())
            && !self.portfolio.equity(&self.marks).is_positive()
        {
            return Err(EngineError::Bankrupt(self.now));
        }
        Ok(())
    }

    fn validate(&self, id: OrderId, request: &OrderRequest) -> Result<Mode, RejectReason> {
        let instrument = self
            .instruments
            .get(&request.instrument)
            .ok_or(RejectReason::UnknownInstrument)?;
        if !instrument.is_valid_qty(request.qty) {
            return Err(RejectReason::InvalidQty);
        }
        if let OrderType::Limit { price } | OrderType::Stop { trigger: price } = request.order_type
            && !instrument.is_valid_price(price)
        {
            return Err(RejectReason::InvalidPrice);
        }

        match request.side {
            Side::Sell if self.config.allow_short => self.check_short(request)?,
            Side::Sell => {
                let held = self.portfolio.position(request.instrument);
                if request.qty > held - self.committed_sells(request.instrument) {
                    return Err(RejectReason::InsufficientPosition);
                }
            }
            Side::Buy => {
                let reserved: Money = self
                    .working
                    .values()
                    .filter(|w| w.request.side == Side::Buy)
                    .map(|w| self.estimated_cost(&w.request, w.remaining))
                    .sum();
                let available = self.portfolio.cash() + self.expected_proceeds(id) - reserved;
                if self.estimated_cost(request, request.qty) > available {
                    return Err(RejectReason::InsufficientCash);
                }
            }
        }

        Ok(match request.order_type {
            OrderType::Market => Mode::Taker,
            OrderType::Stop { .. } => Mode::StopPending,
            // Gets one look at the next price; it never rests.
            OrderType::Limit { .. } if request.time_in_force == TimeInForce::Ioc => Mode::Taker,
            OrderType::Limit { price } => {
                let marketable =
                    self.marks
                        .get(&request.instrument)
                        .is_some_and(|mark| match request.side {
                            Side::Buy => price >= *mark,
                            Side::Sell => price <= *mark,
                        });
                if marketable {
                    Mode::Taker
                } else {
                    Mode::Resting
                }
            }
        })
    }

    fn arrive(&mut self, id: OrderId, request: OrderRequest) {
        match self.validate(id, &request) {
            Err(reason) => self.reject(id, reason),
            Ok(mode) => {
                if let Some(record) = self.records.get_mut(&id) {
                    record.arrived_at = Some(self.now);
                    record.status = OrderStatus::Working;
                }
                if let Some(open) = self.open_orders.get_mut(&id) {
                    open.state = OrderState::Working;
                }
                self.working.insert(
                    id,
                    Working {
                        remaining: request.qty,
                        request,
                        mode,
                        arrived_at: self.now,
                        cancel_at: None,
                    },
                );
                self.notices
                    .push(Notice::Order(OrderUpdate::Accepted { id, ts: self.now }));
            }
        }
    }

    /// Handles everything that became known at one instant: at most one
    /// event per instrument.
    fn process_step(&mut self, strategy: &mut dyn Strategy, step: &[MarketEvent]) {
        self.now = step[0].ts();
        self.events += step.len() as u64;
        self.span = Some(match self.span {
            None => (self.now, self.now),
            Some((first, _)) => (first, self.now),
        });

        if !self.working.is_empty() {
            self.match_orders(step);
        }

        for event in step {
            let instrument = event.instrument();
            match event {
                MarketEvent::Bar(bar) => {
                    self.marks.insert(instrument, bar.close);
                    self.bar_closed.insert(instrument, bar.close_ts);
                }
                MarketEvent::Trade(trade) => {
                    self.marks.insert(instrument, trade.price);
                    self.bar_closed.remove(&instrument);
                }
            }
        }

        self.deliver(strategy);
        for event in step {
            self.callback(strategy, |s, ctx| s.on_market(ctx, event));
        }
        self.callback(strategy, |s, ctx| s.on_step(ctx, step));
    }

    fn match_orders(&mut self, step: &[MarketEvent]) {
        let mut capacity: Vec<Capacity> = step.iter().map(|event| self.capacity(event)).collect();

        // Which orders this step can touch, and with which event.
        let mut eligible: Vec<(OrderId, usize)> = Vec::new();
        let mut withdrawn: Vec<OrderId> = Vec::new();
        for (&id, w) in &self.working {
            let Some(at) = step
                .iter()
                .position(|e| e.instrument() == w.request.instrument)
            else {
                continue;
            };
            let (missed, cancelled_first) = match &step[at] {
                MarketEvent::Bar(bar) => (
                    self.missed_open(w.arrived_at, bar.open_ts),
                    w.cancel_at
                        .is_some_and(|ts| !self.missed_open(ts, bar.open_ts)),
                ),
                MarketEvent::Trade(_) => (false, w.cancel_at.is_some()),
            };
            if cancelled_first {
                withdrawn.push(id);
            } else if !missed {
                eligible.push((id, at));
            }
        }
        for id in withdrawn {
            self.cancel(id, CancelReason::Requested);
        }

        let side_of = |run: &Self, id: &OrderId| run.working.get(id).map(|w| w.request.side);
        // At the open: sells fund buys.
        for side in [Side::Sell, Side::Buy] {
            for (id, at) in &eligible {
                if side_of(self, id) == Some(side)
                    && let Some((price, liquidity)) = self.open_fill(*id, &step[*at])
                {
                    self.execute(*id, &step[*at], price, liquidity, &mut capacity[*at]);
                }
            }
        }
        // During the bar: the order of events is unknown, so buys can't
        // spend what sells bring in.
        for side in [Side::Buy, Side::Sell] {
            for (id, at) in &eligible {
                if side_of(self, id) == Some(side)
                    && let Some((price, liquidity)) = self.later_fill(*id, &step[*at])
                {
                    self.execute(*id, &step[*at], price, liquidity, &mut capacity[*at]);
                }
            }
        }

        for (id, at) in eligible {
            let Some(w) = self.working.get(&id) else {
                continue;
            };
            // A market order on trade data keeps taking the next print.
            let keeps_sweeping = matches!(step[at], MarketEvent::Trade(_))
                && w.request.order_type == OrderType::Market;
            if w.cancel_at.is_some() {
                self.cancel(id, CancelReason::Requested);
            } else if w.request.time_in_force == TimeInForce::Ioc
                && w.mode == Mode::Taker
                && !keeps_sweeping
            {
                self.cancel(id, CancelReason::ImmediateOrCancel);
            }
        }
    }

    fn capacity(&self, event: &MarketEvent) -> Capacity {
        let lot = self.instruments[&event.instrument()].lot_size;
        match event {
            MarketEvent::Bar(bar) => Capacity {
                bar_volume: self
                    .config
                    .execution
                    .max_bar_participation_ppm
                    .map(|ppm| round_down(bar.volume.mul_ratio(ppm, PPM), lot)),
                trade_qty: None,
            },
            MarketEvent::Trade(trade) => Capacity {
                bar_volume: None,
                trade_qty: Some(trade.qty),
            },
        }
    }

    fn sample_equity(&mut self, force: bool) {
        let interval = self.config.equity_interval.as_nanos().max(1);
        let due = *self.next_sample.get_or_insert(Timestamp::from_nanos(
            self.now.as_nanos().div_euclid(interval) * interval,
        ));
        let last_ts = self.equity.last().map(|p| p.ts);
        if (self.now >= due || force) && last_ts != Some(self.now) {
            self.equity.push(EquityPoint {
                ts: self.now,
                equity: self.portfolio.equity(&self.marks),
            });
            let next = (self.now.as_nanos().div_euclid(interval) + 1) * interval;
            self.next_sample = Some(Timestamp::from_nanos(next));
        }
    }

    fn slipped(&self, price: Price, side: Side, tick: Price) -> Price {
        let ppm = self.config.execution.slippage_ppm;
        if ppm == 0 {
            return price;
        }
        let factor = match side {
            Side::Buy => PPM + ppm,
            Side::Sell => PPM - ppm,
        };
        let moved = round_to_tick(price.mul_ratio(factor, PPM), tick, side == Side::Buy);
        moved.max(tick)
    }

    /// The price at which an aggressive order fills when an event begins, if
    /// it does.
    fn open_fill(&mut self, id: OrderId, event: &MarketEvent) -> Option<(Price, Liquidity)> {
        let w = self.working.get(&id)?;
        if w.mode != Mode::Taker {
            return None;
        }
        let tick = self.instruments[&event.instrument()].tick_size;
        let base = match event {
            MarketEvent::Bar(bar) => bar.open,
            MarketEvent::Trade(trade) => trade.price,
        };
        let price = self.slipped(base, w.request.side, tick);
        if let OrderType::Limit { price: limit } = w.request.order_type {
            let outside = match w.request.side {
                Side::Buy => price > limit,
                Side::Sell => price < limit,
            };
            if outside {
                // The market is beyond the limit, so the order joins the book.
                if w.request.time_in_force == TimeInForce::Gtc {
                    self.working.get_mut(&id).expect("working").mode = Mode::Resting;
                }
                return None;
            }
        }
        Some((price, Liquidity::Taker))
    }

    /// The price at which a waiting order fills after an event has begun, if
    /// it does.
    fn later_fill(&mut self, id: OrderId, event: &MarketEvent) -> Option<(Price, Liquidity)> {
        let w = self.working.get(&id)?;
        let side = w.request.side;
        let buy = side == Side::Buy;
        let tick = self.instruments[&event.instrument()].tick_size;
        match (w.mode, w.request.order_type) {
            (Mode::Resting, OrderType::Limit { price: limit }) => {
                let through_only = self.config.execution.require_trade_through;
                let crossed = match event {
                    MarketEvent::Bar(bar) => {
                        let best = self.slipped(if buy { bar.low } else { bar.high }, side, tick);
                        let through = if buy { best < limit } else { best > limit };
                        through || (!through_only && best == limit)
                    }
                    MarketEvent::Trade(trade) => {
                        let through = if buy {
                            trade.price < limit
                        } else {
                            trade.price > limit
                        };
                        let touched = trade.price == limit && trade.aggressor == side.opposite();
                        through || (!through_only && touched)
                    }
                };
                crossed.then_some((limit, Liquidity::Maker))
            }
            (Mode::StopPending, OrderType::Stop { trigger }) => {
                let (triggered, base) = match event {
                    MarketEvent::Bar(bar) if buy => (bar.high >= trigger, bar.open.max(trigger)),
                    MarketEvent::Bar(bar) => (bar.low <= trigger, bar.open.min(trigger)),
                    MarketEvent::Trade(trade) if buy => (trade.price >= trigger, trade.price),
                    MarketEvent::Trade(trade) => (trade.price <= trigger, trade.price),
                };
                if !triggered {
                    return None;
                }
                let price = self.slipped(base, side, tick);
                self.working.get_mut(&id).expect("working").mode = Mode::Taker;
                Some((price, Liquidity::Taker))
            }
            _ => None,
        }
    }

    /// Fills as much of an order as the event's volume and the account allow.
    fn execute(
        &mut self,
        id: OrderId,
        event: &MarketEvent,
        price: Price,
        liquidity: Liquidity,
        capacity: &mut Capacity,
    ) {
        let lot = self.instruments[&event.instrument()].lot_size;
        let volume_limited = self.config.execution.max_bar_participation_ppm.is_some();

        let w = &self.working[&id];
        let side = w.request.side;
        let mut qty = w.remaining;
        if let Some(volume) = capacity.bar_volume {
            qty = qty.min(volume);
        }
        if (liquidity == Liquidity::Maker || volume_limited)
            && let Some(available) = capacity.trade_qty
        {
            qty = qty.min(available);
        }
        let qty = round_down(qty, lot);
        if qty.is_zero() {
            return;
        }

        let notional = price * qty;
        let fee = self.config.execution.fees.fee(notional, liquidity);
        match side {
            Side::Buy if notional + fee > self.portfolio.cash() => {
                self.cancel(id, CancelReason::InsufficientCash);
                return;
            }
            Side::Sell
                if !self.config.allow_short
                    && qty > self.portfolio.position(w.request.instrument) =>
            {
                self.cancel(id, CancelReason::InsufficientPosition);
                return;
            }
            _ => {}
        }

        let fill = Fill {
            order_id: id,
            ts: self.now,
            instrument: event.instrument(),
            side,
            price,
            qty,
            fee,
            liquidity,
        };
        self.portfolio.apply(&fill);
        capacity.take(qty);

        let w = self.working.get_mut(&id).expect("working");
        w.remaining -= qty;
        let remaining = w.remaining;
        if let Some(open) = self.open_orders.get_mut(&id) {
            open.remaining = remaining;
        }
        if let Some(record) = self.records.get_mut(&id) {
            record.filled += qty;
        }
        self.fills.push(fill.clone());
        self.notices.push(Notice::Fill(fill));
        if remaining.is_zero() {
            self.finish_order(id, OrderStatus::Filled);
            self.notices
                .push(Notice::Order(OrderUpdate::Filled { id, ts: self.now }));
        }
    }

    fn finish(&mut self, strategy: &mut dyn Strategy) {
        // Anything still working or in flight when the data runs out never fills.
        for Reverse((_, seq)) in std::mem::take(&mut self.schedule) {
            if let Some(Command::Submit(id, _)) = self.scheduled.remove(&seq) {
                self.cancel(id, CancelReason::EndOfData);
            }
        }
        let ids: Vec<(OrderId, CancelReason)> = self
            .working
            .iter()
            .map(|(id, w)| match w.cancel_at {
                Some(_) => (*id, CancelReason::Requested),
                None => (*id, CancelReason::EndOfData),
            })
            .collect();
        for (id, reason) in ids {
            self.cancel(id, reason);
        }
        self.sample_equity(true);
        self.deliver(strategy);
        self.callback(strategy, |s, ctx| s.on_finish(ctx));
        // Orders sent from on_finish are recorded, then cancelled unfilled.
        for Reverse((_, seq)) in std::mem::take(&mut self.schedule) {
            if let Some(Command::Submit(id, _)) = self.scheduled.remove(&seq) {
                self.finish_order(id, OrderStatus::Cancelled(CancelReason::EndOfData));
            }
        }
    }

    fn into_result(self, strategy: String) -> BacktestResult {
        let orders: Vec<OrderRecord> = self.records.into_values().collect();
        let run_hash = fingerprint(&orders, &self.fills, &self.equity);
        BacktestResult {
            strategy,
            config: self.config.clone(),
            span: self.span,
            events: self.events,
            final_cash: self.portfolio.cash(),
            final_positions: self.portfolio.positions().collect(),
            final_equity: self.portfolio.equity(&self.marks),
            fees_paid: self.portfolio.fees_paid(),
            orders,
            fills: self.fills,
            equity: self.equity,
            run_hash,
        }
    }
}

fn round_to_tick(price: Price, tick: Price, up: bool) -> Price {
    let (raw, step) = (price.raw(), tick.raw());
    let floor = raw.div_euclid(step) * step;
    Price::from_raw(if floor == raw || !up {
        floor
    } else {
        floor + step
    })
}

fn round_down(qty: Qty, lot: Qty) -> Qty {
    let step = lot.raw();
    Qty::from_raw(qty.raw().max(0).div_euclid(step) * step)
}
