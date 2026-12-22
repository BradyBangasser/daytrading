use chrono::NaiveTime;

use super::{BarContext, Signal, Strategy};
use crate::indicators::{Atr, RollingMean, Vwap};
use crate::models::hm;

/// Ride a news catalyst: long when recent symbol sentiment is strongly positive AND the
/// tape confirms it (price above VWAP, volume spike) AND the market backdrop isn't sharply
/// negative. Exits if the symbol's sentiment turns negative.
pub struct NewsMomentum {
    threshold: f64,
    min_rvol: f64,
    stop_atr: f64,
    target_atr: f64,
    atr: Atr,
    vwap: Vwap,
    volume: RollingMean,
    entries: u32,
    no_entry_before: NaiveTime,
    no_entry_after: NaiveTime,
}

impl NewsMomentum {
    pub fn new(threshold: f64, min_rvol: f64, stop_atr: f64, target_atr: f64) -> Self {
        Self {
            threshold,
            min_rvol,
            stop_atr,
            target_atr,
            atr: Atr::new(14),
            vwap: Vwap::default(),
            volume: RollingMean::new(20),
            entries: 0,
            no_entry_before: hm(9, 35),
            no_entry_after: hm(15, 30),
        }
    }
}

impl Strategy for NewsMomentum {
    fn on_bar(&mut self, ctx: &BarContext) -> Option<Signal> {
        let b = ctx.bar;
        let atr = self.atr.update(b.high, b.low, b.close);
        let vwap = self.vwap.update(b.high, b.low, b.close, b.volume);
        let avg_vol = self.volume.mean();
        self.volume.push(b.volume);

        if ctx.in_position {
            return (ctx.sentiment.recent < 0.0).then(|| Signal::exit("symbol sentiment turned negative"));
        }
        let atr = atr?;
        let rvol = b.volume / avg_vol.filter(|v| *v > 0.0)?;
        let t = b.ts.time();
        if self.entries >= 2 || t < self.no_entry_before || t >= self.no_entry_after {
            return None;
        }
        if ctx.sentiment.recent >= self.threshold && b.close > vwap && rvol >= self.min_rvol && ctx.market.recent > -0.5 {
            self.entries += 1;
            return Some(Signal::buy(
                b.close - self.stop_atr * atr,
                b.close + self.target_atr * atr,
                format!("news sentiment {:.2}, rvol {rvol:.1}, above VWAP", ctx.sentiment.recent),
            ));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::test_util::{bar_at, ctx};

    #[test]
    fn needs_sentiment_and_volume() {
        let mut s = NewsMomentum::new(0.6, 1.5, 1.5, 3.0);
        for m in 30..50 {
            s.on_bar(&ctx(&bar_at(9, m, 100.0, 100.5, 99.5, 100.0), false, 0.0));
        }
        let mut spike = bar_at(9, 50, 100.0, 101.5, 100.0, 101.4);
        spike.volume = 5000.0;
        assert!(s.on_bar(&ctx(&spike, false, 0.1)).is_none(), "no news, no trade");
        let mut spike2 = bar_at(9, 51, 101.4, 102.5, 101.3, 102.4);
        spike2.volume = 5000.0;
        assert!(s.on_bar(&ctx(&spike2, false, 0.9)).is_some(), "news + volume + above VWAP");
    }
}
