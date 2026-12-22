use chrono::NaiveTime;

use super::{Action, BarContext, Signal, Strategy};
use crate::indicators::{Atr, Ema, Vwap};
use crate::models::hm;

/// Momentum: long when the fast EMA crosses above the slow EMA while price is above
/// session VWAP. ATR-based stop/target; exits early on a bearish cross.
pub struct VwapEma {
    fast: Ema,
    slow: Ema,
    atr: Atr,
    vwap: Vwap,
    stop_atr: f64,
    target_atr: f64,
    no_entry_before: NaiveTime,
    no_entry_after: NaiveTime,
    prev_diff: Option<f64>,
}

impl VwapEma {
    pub fn new(fast: usize, slow: usize, stop_atr: f64, target_atr: f64) -> Self {
        Self {
            fast: Ema::new(fast),
            slow: Ema::new(slow),
            atr: Atr::new(14),
            vwap: Vwap::default(),
            stop_atr,
            target_atr,
            no_entry_before: hm(9, 45),
            no_entry_after: hm(15, 30),
            prev_diff: None,
        }
    }
}

impl Strategy for VwapEma {
    fn on_bar(&mut self, ctx: &BarContext) -> Option<Signal> {
        let b = ctx.bar;
        let diff = self.fast.update(b.close) - self.slow.update(b.close);
        let atr = self.atr.update(b.high, b.low, b.close);
        let vwap = self.vwap.update(b.high, b.low, b.close, b.volume);
        let prev = self.prev_diff.replace(diff)?;
        let atr = atr.filter(|_| self.slow.ready())?;

        if ctx.in_position {
            return (prev >= 0.0 && diff < 0.0).then(|| Signal::exit("EMA bearish cross"));
        }
        let t = b.ts.time();
        let crossed_up = prev <= 0.0 && diff > 0.0;
        (crossed_up && b.close > vwap && t >= self.no_entry_before && t < self.no_entry_after).then(|| Signal {
            action: Action::Buy,
            stop: Some(b.close - self.stop_atr * atr),
            target: Some(b.close + self.target_atr * atr),
            reason: format!("EMA bullish cross above VWAP {vwap:.2}"),
            entry_price: None,
        })
    }
}
