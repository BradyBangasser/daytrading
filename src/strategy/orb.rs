use chrono::{NaiveTime, Timelike};

use super::{BarContext, Signal, Strategy};
use crate::models::hm;

/// Opening range breakout: track the high/low of the first N minutes, buy a close above
/// the range high. Stop at the range midpoint, target at reward_risk x risk.
/// At most one attempt per symbol per day.
pub struct OpeningRangeBreakout {
    range_minutes: u32,
    reward_risk: f64,
    no_entry_after: NaiveTime,
    high: Option<f64>,
    low: Option<f64>,
    attempted: bool,
}

impl OpeningRangeBreakout {
    pub fn new(range_minutes: u32, reward_risk: f64) -> Self {
        Self { range_minutes, reward_risk, no_entry_after: hm(11, 30), high: None, low: None, attempted: false }
    }
}

impl Strategy for OpeningRangeBreakout {
    fn on_bar(&mut self, ctx: &BarContext) -> Option<Signal> {
        let b = ctx.bar;
        let minutes_in = (b.ts.hour() * 60 + b.ts.minute()) as i64 - (9 * 60 + 30);
        if minutes_in < self.range_minutes as i64 {
            self.high = Some(self.high.map_or(b.high, |h| h.max(b.high)));
            self.low = Some(self.low.map_or(b.low, |l| l.min(b.low)));
            return None;
        }
        let (high, low) = (self.high?, self.low?);
        if ctx.in_position || self.attempted || b.ts.time() >= self.no_entry_after || b.close <= high {
            return None;
        }
        self.attempted = true;
        let stop = (high + low) / 2.0;
        Some(Signal::buy(
            stop,
            b.close + self.reward_risk * (b.close - stop),
            format!("broke opening range high {high:.2}"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::test_util::{bar_at, ctx};

    #[test]
    fn buys_breakout_once() {
        let mut s = OpeningRangeBreakout::new(15, 2.0);
        for m in 30..45 {
            assert!(s.on_bar(&ctx(&bar_at(9, m, 100.0, 101.0, 99.0, 100.0), false, 0.0)).is_none());
        }
        let b = bar_at(9, 45, 100.5, 102.0, 100.5, 101.5);
        let sig = s.on_bar(&ctx(&b, false, 0.0)).expect("breakout");
        assert_eq!(sig.stop, Some(100.0));
        assert_eq!(sig.target, Some(104.5));
        assert!(s.on_bar(&ctx(&bar_at(9, 46, 101.5, 103.0, 101.0, 102.5), false, 0.0)).is_none());
    }
}
