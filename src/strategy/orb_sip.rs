use chrono::NaiveTime;

use super::{BarContext, Signal, Strategy};
use crate::history::{avg_open5_volume, daily_atr, minute_index};
use crate::models::hm;

/// 5-minute opening range breakout on "stocks in play" (Zarattini, Barbon & Aziz 2024).
/// Long side by default; with `short` also the paper's short side (a bearish opening
/// candle, then a close below the range low). Trades only when the first 5 minutes'
/// direction is clear and their volume is at
/// least `min_rvol` x the 14-day average for that window. Buys a close above the range
/// high, with a stop `stop_atr_frac` x the 14-day daily ATR below the entry, and holds to
/// the close: the paper's edge comes from a few large trend days.
pub struct OrbStocksInPlay {
    min_rvol: f64,
    stop_atr_frac: f64,
    short: bool,
    prepared: bool,
    atr: Option<f64>,
    avg_open_volume: Option<f64>,
    open: Option<f64>,
    high: f64,
    low: f64,
    close: f64,
    volume: f64,
    /// After the first 5 minutes: Some(true) = long setup, Some(false) = short setup.
    direction: Option<Option<bool>>,
    attempted: bool,
    no_entry_after: NaiveTime,
    stop_entry: bool,
    min_atr_pct: f64,
}

impl OrbStocksInPlay {
    pub fn new(min_rvol: f64, stop_atr_frac: f64, short: bool) -> Self {
        Self {
            min_rvol,
            stop_atr_frac,
            short,
            prepared: false,
            atr: None,
            avg_open_volume: None,
            open: None,
            high: f64::MIN,
            low: f64::MAX,
            close: 0.0,
            volume: 0.0,
            direction: None,
            attempted: false,
            no_entry_after: hm(15, 0),
            stop_entry: false,
            min_atr_pct: 0.0,
        }
    }

    pub fn with_min_atr_pct(mut self, pct: f64) -> Self {
        self.min_atr_pct = pct;
        self
    }

    pub fn with_stop_entry(mut self, on: bool) -> Self {
        self.stop_entry = on;
        self
    }

    /// Opening-range volume relative to its 14-day average.
    pub fn relative_volume(&self) -> Option<f64> {
        self.avg_open_volume.filter(|a| *a > 0.0).map(|a| self.volume / a)
    }
}

impl Strategy for OrbStocksInPlay {
    fn on_bar(&mut self, ctx: &BarContext) -> Option<Signal> {
        let b = ctx.bar;
        if !self.prepared {
            self.prepared = true;
            self.atr = daily_atr(ctx.history, 14);
            self.avg_open_volume = avg_open5_volume(ctx.history, 14);
        }
        let m = minute_index(b)?;
        if m < 5 {
            self.open.get_or_insert(b.open);
            self.high = self.high.max(b.high);
            self.low = self.low.min(b.low);
            self.close = b.close;
            self.volume += b.volume;
            return None;
        }
        if self.direction.is_none() {
            // Daily ATR as % of yesterday's close: quiet stocks rarely trend far enough.
            let lively = self.min_atr_pct <= 0.0
                || match (self.atr, ctx.history.last()) {
                    (Some(a), Some(d)) if d.close > 0.0 => a / d.close * 100.0 >= self.min_atr_pct,
                    _ => false,
                };
            let in_play = lively && self.relative_volume().is_some_and(|r| r >= self.min_rvol);
            let dir = match self.open {
                Some(o) if in_play && self.close > o => Some(true),
                Some(o) if in_play && self.short && self.close < o => Some(false),
                _ => None,
            };
            self.direction = Some(dir);
        }
        let Some(Some(long)) = self.direction else { return None };
        // Market entry: a 1-minute close beyond the range. Stop entry: an order resting one
        // cent beyond the range fills as soon as price trades there, at that price or at the
        // bar's open if it gapped past.
        // A resting order trades against the whole market, so use the consolidated bar.
        let tick = 0.01;
        let x = ctx.exec.unwrap_or(b);
        let (broke, fill) = match (self.stop_entry, long) {
            (false, true) => (b.close > self.high, b.close),
            (false, false) => (b.close < self.low, b.close),
            (true, true) => (x.high >= self.high + tick, x.open.max(self.high + tick)),
            (true, false) => (x.low <= self.low - tick, x.open.min(self.low - tick)),
        };
        if self.attempted || ctx.in_position || b.end().time() > self.no_entry_after || !broke {
            return None;
        }
        let atr = self.atr?;
        self.attempted = true;
        let rvol = self.relative_volume().unwrap_or(0.0);
        let sig = if long {
            Signal::buy_open(
                fill - self.stop_atr_frac * atr,
                format!("in play (opening volume {rvol:.1}x), broke 5-min high {:.2}", self.high),
            )
        } else {
            Signal::short_open(
                fill + self.stop_atr_frac * atr,
                format!("in play (opening volume {rvol:.1}x), broke 5-min low {:.2}", self.low),
            )
        };
        Some(if self.stop_entry { sig.at(fill) } else { sig })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{DaySummary, Ohlcv};
    use crate::models::Bar;
    use crate::strategy::test_util::{bar_at, ctx};
    use chrono::NaiveDate;

    fn history() -> Vec<DaySummary> {
        (0..15)
            .map(|i| DaySummary {
                day: NaiveDate::from_ymd_opt(2026, 11, 1 + i).unwrap(),
                open: 50.0,
                high: 51.0,
                low: 49.0,
                close: 50.0,
                volume: 1e6,
                open5: Some(Ohlcv { volume: 5000.0, ..Default::default() }),
                moves: None,
            })
            .collect()
    }

    fn feed(s: &mut OrbStocksInPlay, h: &[DaySummary], bars: &[Bar]) -> Vec<Signal> {
        bars.iter()
            .filter_map(|b| {
                let mut x = ctx(b, false, 0.0);
                x.history = h;
                s.on_bar(&x)
            })
            .collect()
    }

    #[test]
    fn needs_bullish_high_volume_open() {
        let h = history();
        // First 5 bars: bullish, 2000 volume each = 10000 = 2x the 5000 average.
        let mut bars: Vec<Bar> = (0..5).map(|i| bar_at(9, 30 + i, 50.0 + i as f64 * 0.1, 50.5, 49.9, 50.1 + i as f64 * 0.1)).collect();
        bars.iter_mut().for_each(|b| b.volume = 2000.0);
        bars.push(bar_at(9, 35, 50.5, 50.7, 50.4, 50.6)); // above the 50.5 high
        let sigs = feed(&mut OrbStocksInPlay::new(1.0, 0.1, false), &h, &bars);
        assert_eq!(sigs.len(), 1);
        assert!((sigs[0].stop.unwrap() - (50.6 - 0.2)).abs() < 1e-9); // ATR 2.0
        assert!(sigs[0].target.is_none());

        // Same, but only 1.5x volume vs a 2x requirement: no trade.
        assert!(feed(&mut OrbStocksInPlay::new(2.5, 0.1, false), &h, &bars).is_empty());

        // Bearish opening candle: no trade.
        let mut bear = bars.clone();
        bear[4].close = 49.0;
        assert!(feed(&mut OrbStocksInPlay::new(1.0, 0.1, false), &h, &bear).is_empty());
    }

    #[test]
    fn stop_entry_triggers_on_the_high_and_fills_at_the_level() {
        let h = history();
        let mut bars: Vec<Bar> = (0..5).map(|i| bar_at(9, 30 + i, 50.0 + i as f64 * 0.1, 50.5, 49.9, 50.1 + i as f64 * 0.1)).collect();
        bars.iter_mut().for_each(|b| b.volume = 2000.0);
        // Trades through 50.51 but closes back inside: market entry ignores it, stop entry fills.
        bars.push(bar_at(9, 35, 50.4, 50.7, 50.3, 50.45));
        assert!(feed(&mut OrbStocksInPlay::new(1.0, 0.1, false), &h, &bars).is_empty());
        let sigs = feed(&mut OrbStocksInPlay::new(1.0, 0.1, false).with_stop_entry(true), &h, &bars);
        assert_eq!(sigs.len(), 1);
        assert!((sigs[0].entry_price.unwrap() - 50.51).abs() < 1e-9);
        assert!((sigs[0].stop.unwrap() - (50.51 - 0.2)).abs() < 1e-9);
        // ATR 2.0 on a 50.0 close is 4%: a 5% minimum skips the trade.
        assert!(feed(&mut OrbStocksInPlay::new(1.0, 0.1, false).with_stop_entry(true).with_min_atr_pct(5.0), &h, &bars).is_empty());
        assert_eq!(feed(&mut OrbStocksInPlay::new(1.0, 0.1, false).with_stop_entry(true).with_min_atr_pct(3.0), &h, &bars).len(), 1);
        // Gapped past the level: fills at the open.
        bars[5] = bar_at(9, 35, 50.8, 50.9, 50.7, 50.85);
        let sigs = feed(&mut OrbStocksInPlay::new(1.0, 0.1, false).with_stop_entry(true), &h, &bars);
        assert!((sigs[0].entry_price.unwrap() - 50.8).abs() < 1e-9);
    }

    #[test]
    fn short_side_on_bearish_open() {
        let h = history();
        let mut bars: Vec<Bar> = (0..5).map(|i| bar_at(9, 30 + i, 50.0 - i as f64 * 0.1, 50.1, 49.5, 49.9 - i as f64 * 0.1)).collect();
        bars.iter_mut().for_each(|b| b.volume = 2000.0);
        bars.push(bar_at(9, 35, 49.5, 49.6, 49.3, 49.4)); // below the 49.5 low
        assert!(feed(&mut OrbStocksInPlay::new(1.0, 0.1, false), &h, &bars).is_empty(), "long-only ignores it");
        let sigs = feed(&mut OrbStocksInPlay::new(1.0, 0.1, true), &h, &bars);
        assert_eq!(sigs.len(), 1);
        assert_eq!(sigs[0].action, crate::strategy::Action::Short);
        assert!((sigs[0].stop.unwrap() - (49.4 + 0.2)).abs() < 1e-9);
    }
}
