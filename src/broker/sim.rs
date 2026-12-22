use std::collections::{BTreeMap, HashMap};

use anyhow::Result;

use super::{Broker, EntryOrder, Side};
use crate::models::{Bar, EtTime, Trade};

#[derive(Clone, Debug)]
struct Position {
    /// Negative when short.
    qty: i64,
    entry_price: f64,
    entry_ts: EtTime,
    stop: Option<f64>,
    target: Option<f64>,
    strategy: String,
    features: Vec<f64>,
}

/// Fills market orders at the last close +/- slippage. Stops and targets are checked
/// against each new bar's range; if both are touched in one bar the stop is assumed to
/// have hit first (pessimistic). A gap through the stop fills at the open.
/// Shorts: selling adds the proceeds to cash and the position counts as a liability at
/// the current price; the stop sits above and the target below. Borrow fees are ignored
/// (none on easy-to-borrow stocks held intraday).
pub struct SimBroker {
    pub cash: f64,
    /// Most total position value as a multiple of equity (1.0 = no borrowing).
    pub leverage: f64,
    slip: f64,
    /// Extra cost per share per side, in dollars (part of the bid-ask spread).
    pub slip_cents: f64,
    commission: f64,
    positions: BTreeMap<String, Position>,
    last_price: HashMap<String, f64>,
    /// Range of the last bar per symbol, to judge stop entries that trigger mid-bar.
    last_range: HashMap<String, (f64, f64)>,
    now: Option<EtTime>,
    pub trades: Vec<Trade>,
}

impl SimBroker {
    pub fn new(cash: f64, slippage_bps: f64, commission_per_share: f64) -> Self {
        Self {
            cash,
            leverage: 1.0,
            slip: slippage_bps / 10_000.0,
            slip_cents: 0.0,
            commission: commission_per_share,
            positions: BTreeMap::new(),
            last_price: HashMap::new(),
            last_range: HashMap::new(),
            now: None,
            trades: Vec::new(),
        }
    }

    pub fn equity_now(&self) -> f64 {
        self.cash
            + self.positions.iter().map(|(s, p)| p.qty as f64 * self.last_price.get(s).copied().unwrap_or(p.entry_price)).sum::<f64>()
    }

    fn exit(&mut self, symbol: &str, price: f64, reason: &str) {
        let Some(pos) = self.positions.remove(symbol) else { return };
        self.cash += pos.qty as f64 * price - pos.qty.abs() as f64 * self.commission;
        let risk = pos.stop.map(|s| (pos.entry_price - s).abs()).unwrap_or(0.0);
        self.trades.push(Trade {
            symbol: symbol.to_string(),
            qty: pos.qty,
            entry_ts: pos.entry_ts,
            entry_price: pos.entry_price,
            exit_ts: self.now.unwrap_or(pos.entry_ts),
            exit_price: price,
            reason: reason.to_string(),
            strategy: pos.strategy,
            risk_per_share: risk,
            features: pos.features,
        });
    }
}

impl Broker for SimBroker {
    fn on_bar(&mut self, symbol: &str, bar: &Bar) {
        self.now = Some(bar.end());
        if let Some(pos) = self.positions.get(symbol) {
            let (stop, target) = (pos.stop, pos.target);
            if pos.qty > 0 {
                if let Some(stop) = stop.filter(|s| bar.low <= *s) {
                    self.exit(symbol, bar.open.min(stop) * (1.0 - self.slip) - self.slip_cents, "stop loss");
                } else if let Some(target) = target.filter(|t| bar.high >= *t) {
                    self.exit(symbol, bar.open.max(target), "take profit");
                }
            } else if let Some(stop) = stop.filter(|s| bar.high >= *s) {
                self.exit(symbol, bar.open.max(stop) * (1.0 + self.slip) + self.slip_cents, "stop loss");
            } else if let Some(target) = target.filter(|t| bar.low <= *t) {
                self.exit(symbol, bar.open.min(target), "take profit");
            }
        }
        self.last_price.insert(symbol.to_string(), bar.close);
        self.last_range.insert(symbol.to_string(), (bar.low, bar.high));
    }

    fn equity(&mut self) -> Result<f64> {
        Ok(self.equity_now())
    }

    fn position_qty(&mut self, symbol: &str) -> Result<i64> {
        Ok(self.positions.get(symbol).map_or(0, |p| p.qty))
    }

    fn open_symbols(&mut self) -> Result<Vec<String>> {
        Ok(self.positions.keys().cloned().collect())
    }

    fn enter(&mut self, o: EntryOrder) -> Result<()> {
        let Some(last) = self.last_price.get(&o.symbol).copied() else { return Ok(()) };
        if self.positions.contains_key(&o.symbol) {
            return Ok(());
        }
        // Buying power: total position value (longs + shorts) stays within leverage x equity.
        let gross: f64 = self
            .positions
            .iter()
            .map(|(s, p)| (p.qty as f64).abs() * self.last_price.get(s).copied().unwrap_or(p.entry_price))
            .sum();
        let room = self.equity_now() * self.leverage - gross;
        let base = o.entry_price.unwrap_or(last);
        let price = match o.side {
            Side::Long => base * (1.0 + self.slip) + self.slip_cents,
            Side::Short => base * (1.0 - self.slip) - self.slip_cents,
        };
        let qty = o.qty.min((room / (price + self.commission)).floor().max(0.0) as i64);
        if qty <= 0 {
            return Ok(());
        }
        let signed = if o.side == Side::Short { -qty } else { qty };
        let o_symbol = o.symbol.clone();
        self.cash -= signed as f64 * price + qty as f64 * self.commission;
        self.positions.insert(
            o.symbol,
            Position {
                qty: signed,
                entry_price: price,
                entry_ts: self.now.expect("bar seen before buy"),
                stop: o.stop,
                target: o.target,
                strategy: o.strategy,
                features: o.features,
            },
        );
        // A stop entry filled inside the last bar. If that bar also reached the protective
        // stop we can't tell which came first: assume the worst, stopped out in the same bar.
        if o.entry_price.is_some()
            && let (Some(stop), Some((low, high))) = (o.stop, self.last_range.get(&o_symbol).copied())
        {
            let hit = if signed > 0 { low <= stop } else { high >= stop };
            if hit {
                let px = if signed > 0 { stop * (1.0 - self.slip) - self.slip_cents } else { stop * (1.0 + self.slip) + self.slip_cents };
                self.exit(&o_symbol, px, "stop loss (entry bar)");
            }
        }
        Ok(())
    }

    fn close(&mut self, symbol: &str, reason: &str) -> Result<()> {
        if let Some(price) = self.last_price.get(symbol).copied() {
            let short = self.positions.get(symbol).is_some_and(|p| p.qty < 0);
            let px = if short { price * (1.0 + self.slip) + self.slip_cents } else { price * (1.0 - self.slip) - self.slip_cents };
            self.exit(symbol, px, reason);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::test_util::bar_at;

    fn order(stop: f64, target: f64) -> EntryOrder {
        EntryOrder { symbol: "X".into(), side: Side::Long, ref_price: 100.0, entry_price: None, qty: 10, stop: Some(stop), target: Some(target), strategy: "t".into(), features: vec![] }
    }

    #[test]
    fn stop_beats_target_in_same_bar_and_gap_fill() {
        let mut b = SimBroker::new(10_000.0, 0.0, 0.0);
        b.on_bar("X", &bar_at(10, 0, 100.0, 100.0, 100.0, 100.0));
        b.enter(order(99.0, 102.0)).unwrap();
        b.on_bar("X", &bar_at(10, 1, 100.0, 103.0, 98.0, 101.0));
        assert_eq!(b.trades[0].reason, "stop loss");
        assert_eq!(b.trades[0].exit_price, 99.0);
        assert!((b.trades[0].r_multiple() + 1.0).abs() < 1e-9);

        b.enter(order(99.0, 110.0)).unwrap();
        b.on_bar("X", &bar_at(10, 2, 95.0, 96.0, 94.0, 95.0));
        assert_eq!(b.trades[1].exit_price, 95.0);
        let expected = 10_000.0 + (99.0 - 100.0) * 10.0 + (95.0 - 101.0) * 10.0;
        assert!((b.equity_now() - expected).abs() < 1e-9);
    }

    #[test]
    fn stop_entry_fills_at_its_price_and_assumes_the_worst_inside_the_bar() {
        let mut b = SimBroker::new(10_000.0, 0.0, 0.0);
        b.on_bar("X", &bar_at(10, 0, 100.0, 101.5, 99.8, 101.0));
        // Filled at 100.5 inside a bar whose low (99.8) is under the 100.0 stop: stopped out.
        b.enter(EntryOrder { entry_price: Some(100.5), stop: Some(100.0), target: None, ..order(0.0, 0.0) }).unwrap();
        assert_eq!(b.trades.len(), 1);
        assert_eq!(b.trades[0].reason, "stop loss (entry bar)");
        assert!((b.trades[0].entry_price - 100.5).abs() < 1e-9);
        assert!((b.trades[0].r_multiple() + 1.0).abs() < 1e-9);
        // Stop below the bar's low: the position stays open at the stop-entry price.
        b.enter(EntryOrder { entry_price: Some(100.5), stop: Some(99.5), target: None, ..order(0.0, 0.0) }).unwrap();
        assert_eq!(b.position_qty("X").unwrap(), 10);
        assert_eq!(b.trades.len(), 1);
    }

    #[test]
    fn short_profits_when_price_falls_and_stops_above() {
        let mut b = SimBroker::new(10_000.0, 0.0, 0.0);
        b.on_bar("X", &bar_at(10, 0, 100.0, 100.0, 100.0, 100.0));
        let short = |stop, target| EntryOrder { side: Side::Short, ..order(stop, target) };
        b.enter(short(101.0, 97.0)).unwrap();
        assert_eq!(b.position_qty("X").unwrap(), -10);
        b.on_bar("X", &bar_at(10, 1, 99.0, 99.5, 96.0, 96.5)); // target hit
        assert_eq!(b.trades[0].reason, "take profit");
        assert!((b.trades[0].pnl() - 30.0).abs() < 1e-9);
        assert!((b.trades[0].r_multiple() - 3.0).abs() < 1e-9);
        assert!((b.equity_now() - 10_030.0).abs() < 1e-9);

        b.enter(short(98.0, 90.0)).unwrap(); // entry at the last close, 96.5
        b.on_bar("X", &bar_at(10, 2, 99.0, 99.0, 97.0, 98.0)); // gaps above the stop: fills at the open
        assert_eq!(b.trades[1].reason, "stop loss");
        assert_eq!(b.trades[1].exit_price, 99.0);
        assert!((b.trades[1].pnl() + 25.0).abs() < 1e-9);
    }
}
