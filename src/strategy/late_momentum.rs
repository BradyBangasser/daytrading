use chrono::{NaiveTime, Timelike};

use super::{BarContext, Signal, Strategy};
use crate::models::hm;

/// Market intraday momentum (Gao, Han, Li & Zhou, Journal of Financial Economics 2018),
/// long side only. The return from yesterday's close to 10:00 predicts the return of the
/// last half hour. If it is above `min_first_pct`, buy at 15:30 and hold to the close
/// (the engine's end-of-day flatten). `confirm` also requires the 15:00-15:30 return to be
/// positive, which the paper found strengthens the signal.
pub struct LateMomentum {
    min_first_pct: f64,
    confirm: bool,
    stop_pct: f64,
    prev_close: Option<f64>,
    prepared: bool,
    first_ret: Option<f64>,
    px_1500: Option<f64>,
    done: bool,
}

impl LateMomentum {
    pub fn new(min_first_pct: f64, confirm: bool, stop_pct: f64) -> Self {
        Self { min_first_pct, confirm, stop_pct, prev_close: None, prepared: false, first_ret: None, px_1500: None, done: false }
    }
}

const FIRST_DONE: (u32, u32) = (10, 0);
const CONFIRM_AT: (u32, u32) = (15, 0);
const ENTRY_AT: (u32, u32) = (15, 30);

fn at_or_after(t: NaiveTime, hm_: (u32, u32)) -> bool {
    t >= hm(hm_.0, hm_.1)
}

impl Strategy for LateMomentum {
    fn on_bar(&mut self, ctx: &BarContext) -> Option<Signal> {
        let b = ctx.bar;
        if !self.prepared {
            self.prepared = true;
            self.prev_close = ctx.history.last().map(|d| d.close);
        }
        let end = b.end().time();
        if self.first_ret.is_none() && at_or_after(end, FIRST_DONE) {
            self.first_ret = Some(self.prev_close.map_or(0.0, |p| b.close / p - 1.0) * 100.0);
        }
        if self.px_1500.is_none() && at_or_after(end, CONFIRM_AT) {
            self.px_1500 = Some(b.close);
        }
        if self.done || ctx.in_position || !at_or_after(end, ENTRY_AT) || end.hour() >= 16 {
            return None;
        }
        self.done = true;
        let first = self.first_ret?;
        self.prev_close?;
        let confirmed = !self.confirm || self.px_1500.is_some_and(|p| b.close > p);
        (first > self.min_first_pct && confirmed).then(|| {
            Signal::buy_open(b.close * (1.0 - self.stop_pct / 100.0), format!("first half-hour {first:+.2}%"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::DaySummary;
    use crate::strategy::test_util::{bar_at, ctx};
    use chrono::NaiveDate;

    fn run(first_close: f64, confirm: bool) -> Option<Signal> {
        let h = vec![DaySummary {
            day: NaiveDate::from_ymd_opt(2026, 12, 4).unwrap(),
            open: 100.0,
            high: 100.0,
            low: 100.0,
            close: 100.0,
            volume: 0.0,
            open5: None,
            moves: None,
        }];
        let mut s = LateMomentum::new(0.0, confirm, 0.5);
        let mut out = None;
        for (hh, mm, c) in [(9, 30, 100.0), (9, 59, first_close), (14, 59, 101.0), (15, 29, 100.5), (15, 30, 100.6)] {
            let b = bar_at(hh, mm, c, c, c, c);
            let mut x = ctx(&b, false, 0.0);
            x.history = &h;
            if let Some(sig) = s.on_bar(&x) {
                assert!(out.is_none(), "one entry per day");
                out = Some(sig);
            }
        }
        out
    }

    #[test]
    fn buys_at_1530_after_positive_first_half_hour() {
        let sig = run(100.4, false).expect("entry");
        assert!((sig.stop.unwrap() - 100.5 * 0.995).abs() < 1e-9);
        assert!(run(99.8, false).is_none());
        // Confirmation: 15:30 price (100.5) is below 15:00 (101.0): skip.
        assert!(run(100.4, true).is_none());
    }
}
