use chrono::NaiveTime;

use super::{BarContext, Signal, Strategy};
use crate::history::{minute_index, move_profile};
use crate::indicators::Vwap;
use crate::models::hm;

/// "Noise area" breakout (Zarattini, Aziz & Barbon 2024), long side only.
///
/// The noise area's upper edge at minute m is max(today's open, yesterday's close) x
/// (1 + band_mult x the average |move from the open| at minute m over the last `lookback`
/// days). Moves inside it are ordinary noise; a close above it suggests a trend day.
/// As in the paper, decisions are made only every 30 minutes (10:00, 10:30, ...): buy when
/// price is above both the upper edge and VWAP; exit when it falls back below either.
/// A protective stop half a band below that level guards between checks.
pub struct NoiseBreakout {
    lookback: usize,
    band_mult: f64,
    profile: Option<Vec<f64>>,
    prev_close: Option<f64>,
    prepared: bool,
    day_open: Option<f64>,
    vwap: Vwap,
    entries: u32,
    no_entry_after: NaiveTime,
}

const CHECK_EVERY: usize = 30;
const MAX_ENTRIES: u32 = 3;

impl NoiseBreakout {
    pub fn new(lookback: usize, band_mult: f64) -> Self {
        Self {
            lookback,
            band_mult,
            profile: None,
            prev_close: None,
            prepared: false,
            day_open: None,
            vwap: Vwap::default(),
            entries: 0,
            no_entry_after: hm(15, 30),
        }
    }
}

impl Strategy for NoiseBreakout {
    fn on_bar(&mut self, ctx: &BarContext) -> Option<Signal> {
        let b = ctx.bar;
        if !self.prepared {
            self.prepared = true;
            self.profile = move_profile(ctx.history, self.lookback);
            self.prev_close = ctx.history.last().map(|d| d.close);
        }
        let open = *self.day_open.get_or_insert(b.open);
        let vwap = self.vwap.update(b.high, b.low, b.close, b.volume);
        let m = minute_index(b)?;
        let sigma = self.profile.as_ref()?[m] * self.band_mult;
        let upper = open.max(self.prev_close.unwrap_or(open)) * (1.0 + sigma);
        let elapsed = m + 1; // minutes completed when this bar closes
        if elapsed < CHECK_EVERY || !elapsed.is_multiple_of(CHECK_EVERY) {
            return None;
        }
        let trail = upper.max(vwap);
        if ctx.in_position {
            return (b.close < trail).then(|| Signal::exit("back inside noise area"));
        }
        if b.close > trail && self.entries < MAX_ENTRIES && b.end().time() <= self.no_entry_after {
            self.entries += 1;
            let stop = trail - 0.5 * sigma * open;
            return Some(Signal::buy_open(stop, format!("above noise area {upper:.2} (band {:.2}%)", sigma * 100.0)));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::{DaySummary, SESSION_MINUTES};
    use crate::strategy::test_util::{bar_at, ctx};
    use chrono::NaiveDate;

    fn history() -> Vec<DaySummary> {
        (0..14)
            .map(|i| DaySummary {
                day: NaiveDate::from_ymd_opt(2026, 11, 1 + i).unwrap(),
                open: 100.0,
                high: 101.0,
                low: 99.0,
                close: 100.0,
                volume: 1e6,
                open5: None,
                moves: Some(vec![0.005; SESSION_MINUTES]), // typical move: 0.5%
            })
            .collect()
    }

    #[test]
    fn buys_only_outside_noise_at_half_hour_checks() {
        let h = history();
        let mut s = NoiseBreakout::new(14, 1.0);
        let run = |s: &mut NoiseBreakout, h_: u32, m: u32, c: f64, inpos: bool| {
            let b = bar_at(h_, m, c, c, c, c);
            let mut x = ctx(&b, inpos, 0.0);
            x.history = &h;
            s.on_bar(&x)
        };
        assert!(run(&mut s, 9, 30, 100.0, false).is_none());
        // Far above the band but not at a check time.
        assert!(run(&mut s, 9, 45, 101.0, false).is_none());
        // 9:59 bar closes at 10:00: check. Upper = 100.5; 100.4 is inside the noise.
        assert!(run(&mut s, 9, 59, 100.4, false).is_none());
        let sig = run(&mut s, 10, 29, 101.0, false).expect("breakout at 10:30");
        assert!(sig.target.is_none());
        assert!(sig.stop.unwrap() < 101.0);
        // In position: exits at the next check if back below the band/VWAP.
        assert!(run(&mut s, 10, 59, 100.2, true).is_some());
    }

    #[test]
    fn no_history_no_trades() {
        let mut s = NoiseBreakout::new(14, 1.0);
        for m in 30..60 {
            assert!(s.on_bar(&ctx(&bar_at(9, m, 100.0, 105.0, 100.0, 105.0), false, 0.0)).is_none());
        }
    }
}
