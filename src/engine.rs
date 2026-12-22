//! The trading engine. The same code drives backtests (SimBroker) and live trading
//! (AlpacaBroker): bars and sentiment events go in, orders come out.
use std::collections::HashMap;

use anyhow::Result;
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use tracing::{info, warn};

use crate::broker::{Broker, EntryOrder, Side};
use crate::history::DaySummary;
use crate::learn::features::{self, FeatureTracker};
use crate::learn::logistic::TradeFilter;
use crate::models::{Bar, EtTime};
use crate::risk::{RiskConfig, RiskManager};
use crate::sentiment::{Impact, SentimentBook, MARKET};
use crate::strategy::{Action, BarContext, Strategy, StrategySpec};

/// Every entry signal, whether taken or filtered out.
#[derive(Clone, Debug)]
pub struct SignalRecord {
    pub ts: EtTime,
    pub symbol: String,
    pub strategy: String,
    pub reason: String,
    pub features: Vec<f64>,
    pub win_probability: Option<f64>,
    pub taken: bool,
    pub qty: i64,
}

pub struct Engine<B: Broker> {
    pub broker: B,
    pub risk: RiskManager,
    pub flatten_at: NaiveTime,
    /// Which strategy trades each symbol today. Symbols without one aren't traded.
    pub assignments: HashMap<String, StrategySpec>,
    pub book: SentimentBook,
    pub congress_bias: HashMap<String, f64>,
    pub filter: Option<TradeFilter>,
    /// Previous sessions per symbol, oldest first, for strategies that need them.
    pub history: HashMap<String, Vec<DaySummary>>,
    /// When false, bars only warm up indicators (startup catch-up in live mode).
    pub trading_enabled: bool,
    pub signals: Vec<SignalRecord>,
    /// Keep `signals` (live logging). Backtests turn it off to save memory.
    pub record_signals: bool,
    /// Value of the broker's excluded holdings at the session start (see Broker::excluded_value).
    excluded_start: f64,
    strategies: HashMap<String, Box<dyn Strategy>>,
    trackers: HashMap<String, FeatureTracker>,
    day: Option<NaiveDate>,
}

impl<B: Broker> Engine<B> {
    pub fn new(broker: B, risk: RiskConfig, flatten_at: NaiveTime, book: SentimentBook) -> Self {
        Self {
            broker,
            risk: RiskManager::new(risk),
            flatten_at,
            assignments: HashMap::new(),
            book,
            congress_bias: HashMap::new(),
            filter: None,
            history: HashMap::new(),
            trading_enabled: true,
            signals: Vec::new(),
            record_signals: false,
            excluded_start: 0.0,
            strategies: HashMap::new(),
            trackers: HashMap::new(),
            day: None,
        }
    }

    pub fn seed_prev_close(&mut self, symbol: &str, close: f64) {
        self.trackers.entry(symbol.to_string()).or_default().seed_prev_close(close);
    }

    pub fn on_event(&mut self, impact: &Impact, at: DateTime<Utc>) {
        for (key, value) in &impact.keys {
            self.book.add(key, *value, at);
        }
        if impact.political {
            self.book.mark_political(at);
        }
    }

    pub fn on_bar(&mut self, symbol: &str, bar: &Bar) -> Result<()> {
        self.on_bar_exec(symbol, bar, None)
    }

    /// `exec`: the consolidated bar for the same minute, used by the broker for fills and
    /// stops (backtests). Strategies still see `bar`, the feed the live bot gets.
    pub fn on_bar_exec(&mut self, symbol: &str, bar: &Bar, exec: Option<&Bar>) -> Result<()> {
        if self.day != Some(bar.day()) {
            self.day = Some(bar.day());
            self.strategies.clear(); // fresh indicators each session
            self.trackers.values_mut().for_each(FeatureTracker::new_day);
            let equity = self.broker.equity()?;
            self.excluded_start = self.broker.excluded_value()?;
            self.risk.new_day(equity);
            info!("session {} starts, equity {equity:.2}", bar.day());
        }

        self.trackers.entry(symbol.to_string()).or_default().update(bar);
        self.broker.on_bar(symbol, exec.unwrap_or(bar));
        let qty = self.broker.position_qty(symbol)?;
        let now = bar.end_utc();
        let ctx = BarContext {
            bar,
            in_position: qty != 0,
            sentiment: self.book.get(symbol, now),
            market: self.book.get(MARKET, now),
            congress_bias: self.congress_bias.get(symbol).copied().unwrap_or(0.0),
            history: self.history.get(symbol).map_or(&[], Vec::as_slice),
            exec,
        };
        let spec = self.assignments.get(symbol);
        let signal = match spec {
            Some(spec) => self.strategies.entry(symbol.to_string()).or_insert_with(|| spec.build()).on_bar(&ctx),
            None => None,
        };

        if !self.trading_enabled {
            return Ok(());
        }
        let equity = self.broker.equity()?;
        // Only this engine's trades count toward the daily loss limit, not moves in the
        // slow strategy's fund held in the same account.
        let own_equity = equity - (self.broker.excluded_value()? - self.excluded_start);
        if self.risk.update(own_equity) {
            warn!("daily loss limit hit (equity {equity:.2}): flattening, no more trades today");
            return self.flatten_all("daily loss limit");
        }
        if bar.end().time() >= self.flatten_at {
            if qty != 0 {
                self.broker.close(symbol, "end of day")?;
            }
            return Ok(());
        }
        let (Some(signal), Some(spec)) = (signal, spec) else { return Ok(()) };

        match signal.action {
            Action::Exit if qty != 0 => {
                info!("{} {symbol} EXIT: {}", bar.ts, signal.reason);
                self.broker.close(symbol, &signal.reason)?;
            }
            Action::Buy | Action::Short if qty == 0 && self.risk.can_enter() => {
                let side = if signal.action == Action::Short { Side::Short } else { Side::Long };
                let tracker = &self.trackers[symbol];
                let feats = features::build(
                    tracker,
                    self.trackers.get("SPY"),
                    &ctx,
                    self.book.minutes_since_political(now),
                    spec.kind_index(),
                );
                let judged = self.filter.as_ref().and_then(|f| f.evaluate(&feats, spec.kind_index()));
                let passes = self.filter.as_ref().is_none_or(|f| f.passes(&feats, spec.kind_index()));
                let prob = judged.map(|j| j.0);
                let entry = signal.entry_price.unwrap_or(bar.close);
                let size = if passes { self.risk.position_size(equity, entry, signal.stop, side == Side::Short) } else { 0 };
                if !passes {
                    let (p, ev) = judged.unwrap_or_default();
                    info!("{} {symbol} skip {}: win chance {:.0}%, expected {ev:+.2}R", bar.ts, spec.kind(), p * 100.0);
                } else if size > 0 {
                    info!(
                        "{} {symbol} {} {size} @~{:.2} stop {:.2} target {} [{}]: {}",
                        bar.ts,
                        if side == Side::Short { "SHORT" } else { "BUY" },
                        entry,
                        signal.stop.unwrap_or(0.0),
                        signal.target.map_or("-".into(), |t| format!("{t:.2}")),
                        spec.kind(),
                        signal.reason
                    );
                    self.broker.enter(EntryOrder {
                        symbol: symbol.to_string(),
                        side,
                        ref_price: entry,
                        entry_price: signal.entry_price,
                        qty: size,
                        stop: signal.stop,
                        target: signal.target,
                        strategy: spec.label(),
                        features: feats.clone(),
                    })?;
                    self.risk.record_entry();
                }
                if self.record_signals {
                    self.signals.push(SignalRecord {
                        ts: bar.ts,
                        symbol: symbol.to_string(),
                        strategy: spec.label(),
                        reason: signal.reason,
                        features: feats,
                        win_probability: prob,
                        taken: passes && size > 0,
                        qty: size,
                    });
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn flatten_all(&mut self, reason: &str) -> Result<()> {
        for symbol in self.broker.open_symbols()? {
            self.broker.close(&symbol, reason)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::SimBroker;
    use crate::learn::logistic::{Logistic, Payoff};
    use crate::models::hm;
    use crate::sentiment::SentimentConfig;
    use crate::strategy::test_util::bar_at;

    fn engine(risk: RiskConfig) -> Engine<SimBroker> {
        let mut e = Engine::new(SimBroker::new(10_000.0, 0.0, 0.0), risk, hm(15, 55), SentimentConfig::default().book());
        e.assignments.insert("X".into(), StrategySpec::default_for("orb").unwrap());
        e
    }

    /// ORB with a 15-minute range at 100 +/- 1, then a breakout bar at the given time.
    fn feed_range_and_breakout(e: &mut Engine<SimBroker>, h: u32, m: u32) {
        for min in 30..45 {
            e.on_bar("X", &bar_at(9, min, 100.0, 101.0, 99.0, 100.0)).unwrap();
        }
        e.on_bar("X", &bar_at(h, m, 101.0, 102.0, 101.0, 101.5)).unwrap();
    }

    #[test]
    fn flattens_at_end_of_day() {
        let mut e = engine(RiskConfig::default());
        feed_range_and_breakout(&mut e, 9, 45);
        assert!(e.broker.position_qty("X").unwrap() > 0);
        let day = bar_at(15, 50, 0.0, 0.0, 0.0, 0.0).ts;
        let mut t = day;
        while t.time() < hm(16, 0) {
            e.on_bar("X", &Bar { ts: t, open: 101.5, high: 101.6, low: 101.4, close: 101.5, volume: 1000.0 }).unwrap();
            t += chrono::Duration::minutes(1);
        }
        assert_eq!(e.broker.trades.len(), 1);
        assert_eq!(e.broker.trades[0].reason, "end of day");
        assert!(e.broker.open_symbols().unwrap().is_empty());
    }

    #[test]
    fn daily_loss_limit_flattens_and_halts() {
        let mut e = engine(RiskConfig { max_daily_loss_pct: 0.02, ..Default::default() });
        // "Y" has no strategy; open a position directly to isolate the loss-limit logic.
        e.on_bar("Y", &bar_at(10, 0, 100.0, 100.0, 100.0, 100.0)).unwrap();
        e.broker
            .enter(EntryOrder { symbol: "Y".into(), side: Side::Long, ref_price: 100.0, entry_price: None, qty: 99, stop: Some(50.0), target: None, strategy: "t".into(), features: vec![] })
            .unwrap();
        e.on_bar("Y", &bar_at(10, 1, 100.0, 100.0, 96.0, 96.0)).unwrap(); // -4% on ~99% of equity
        assert_eq!(e.broker.trades[0].reason, "daily loss limit");
        assert!(e.risk.halted && !e.risk.can_enter());
    }

    #[test]
    fn warmup_never_trades() {
        let mut e = engine(RiskConfig::default());
        e.trading_enabled = false;
        feed_range_and_breakout(&mut e, 9, 45);
        assert!(e.broker.open_symbols().unwrap().is_empty());
    }

    #[test]
    fn filter_blocks_low_probability_trades() {
        let mut e = engine(RiskConfig::default());
        let x = vec![vec![0.0; 19], vec![1.0; 19]];
        let mut model = Logistic::fit(&x, &[false, false], 1.0, 10);
        model.bias = -5.0; // always predicts ~0.7% win rate
        let pay = Payoff { avg_win_r: 2.0, avg_loss_r: 1.0, trades: 100 };
        e.filter = Some(TradeFilter { model, payoffs: vec![pay; 8], min_expected_r: 0.0, min_kind_trades: 20 });
        e.record_signals = true;
        feed_range_and_breakout(&mut e, 9, 45);
        assert!(e.broker.open_symbols().unwrap().is_empty());
        assert_eq!(e.signals.len(), 1);
        assert!(!e.signals[0].taken);
    }
}
