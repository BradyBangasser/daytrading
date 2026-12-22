use chrono::NaiveTime;

use super::{BarContext, Signal, Strategy};
use crate::history::minute_index;
use crate::models::hm;

/// Gap fade (short side): a stock that opens at least `min_gap` above yesterday's close
/// often gives part of the jump back during the day, most of all in small, thinly traded
/// names. Waits for the first `range_minutes` to set an opening range, then shorts the
/// first close below the range low, with a stop just above the range high. Covers at the
/// close, or at yesterday's close (the gap "filled") when `fill_target` is set.
/// With `range_minutes` = 0 it shorts the first minute instead, with a stop
/// `OPEN_SHORT_STOP` above that price (the daily-bar study's rule).
pub struct GapFade {
    min_gap: f64,
    range_minutes: u32,
    fill_target: bool,
    prev_close: Option<f64>,
    open: Option<f64>,
    high: f64,
    low: f64,
    attempted: bool,
    no_entry_after: NaiveTime,
}

/// Stop this far above the opening-range high, so a single tick through it doesn't stop us out.
const STOP_BUFFER: f64 = 0.005;
/// Stop distance when shorting the first minute.
const OPEN_SHORT_STOP: f64 = 0.30;

impl GapFade {
    pub fn new(min_gap: f64, range_minutes: u32, fill_target: bool) -> Self {
        Self {
            min_gap,
            range_minutes,
            fill_target,
            prev_close: None,
            open: None,
            high: f64::MIN,
            low: f64::MAX,
            attempted: false,
            no_entry_after: hm(14, 0),
        }
    }
}

impl Strategy for GapFade {
    fn on_bar(&mut self, ctx: &BarContext) -> Option<Signal> {
        let b = ctx.bar;
        if self.prev_close.is_none() {
            self.prev_close = ctx.history.last().map(|d| d.close);
        }
        let m = minute_index(b)?;
        if self.range_minutes == 0 {
            let prev = self.prev_close?;
            let gap = b.open / prev - 1.0;
            if self.attempted || ctx.in_position || m != 0 || gap < self.min_gap {
                return None;
            }
            self.attempted = true;
            let reason = format!("gapped {:+.0}%, short the first minute", gap * 100.0);
            let stop = b.close * (1.0 + OPEN_SHORT_STOP);
            return Some(if self.fill_target && prev < b.close { Signal::short(stop, prev, reason) } else { Signal::short_open(stop, reason) });
        }
        if m < self.range_minutes as usize {
            self.open.get_or_insert(b.open);
            self.high = self.high.max(b.high);
            self.low = self.low.min(b.low);
            return None;
        }
        let (prev, open) = (self.prev_close?, self.open?);
        let gap = open / prev - 1.0;
        if gap < self.min_gap || self.attempted || ctx.in_position || b.end().time() > self.no_entry_after || b.close >= self.low {
            return None;
        }
        self.attempted = true;
        let stop = self.high * (1.0 + STOP_BUFFER);
        let reason = format!("gapped {:+.0}%, broke the {}-minute low {:.4}", gap * 100.0, self.range_minutes, self.low);
        if self.fill_target && prev < b.close {
            Some(Signal::short(stop, prev, reason))
        } else {
            Some(Signal::short_open(stop, reason))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::DaySummary;
    use crate::strategy::test_util::bar_at;
    use crate::strategy::{Action, BarContext};
    use crate::strategy::SymbolSentiment;

    fn run(prev_close: f64, bars: &[(u32, u32, f64, f64, f64, f64)]) -> Vec<Signal> {
        let hist = vec![DaySummary {
            day: chrono::NaiveDate::from_ymd_opt(2026, 12, 4).unwrap(),
            open: prev_close,
            high: prev_close,
            low: prev_close,
            close: prev_close,
            volume: 1e6,
            open5: None,
            moves: None,
        }];
        let mut s = GapFade::new(0.2, 5, true);
        let mut out = Vec::new();
        for (h, m, o, hi, lo, c) in bars {
            let bar = bar_at(*h, *m, *o, *hi, *lo, *c);
            let ctx = BarContext {
                bar: &bar,
                in_position: false,
                sentiment: SymbolSentiment::default(),
                market: SymbolSentiment::default(),
                congress_bias: 0.0,
                history: &hist,
                exec: None,
            };
            out.extend(s.on_bar(&ctx));
        }
        out
    }

    fn opening(o: f64) -> Vec<(u32, u32, f64, f64, f64, f64)> {
        (30..35).map(|m| (9, m, o, o * 1.05, o * 0.97, o)).collect()
    }

    #[test]
    fn shorts_a_big_gap_breaking_its_opening_low() {
        let mut bars = opening(1.30); // +30% gap from 1.00
        bars.push((9, 35, 1.27, 1.28, 1.25, 1.26)); // closes below the range low 1.261
        let sig = run(1.0, &bars);
        assert_eq!(sig.len(), 1);
        assert_eq!(sig[0].action, Action::Short);
        assert!((sig[0].stop.unwrap() - 1.365 * 1.005).abs() < 1e-9);
        assert_eq!(sig[0].target, Some(1.0));
    }

    #[test]
    fn ignores_small_gaps() {
        let mut bars = opening(1.10);
        bars.push((9, 35, 1.0, 1.0, 0.9, 0.9));
        assert!(run(1.0, &bars).is_empty());
    }
}
