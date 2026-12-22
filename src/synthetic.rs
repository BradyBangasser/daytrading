//! Random-walk minute bars for testing the plumbing without API keys.
//! NOT market data: results on it say nothing about whether a strategy works.
use chrono::{Datelike, Duration, NaiveDate, Weekday};

use crate::models::{et_at, session_open, Bar};

/// SplitMix64: tiny, deterministic, good enough for test data.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed ^ 0x9E37_79B9_7F4A_7C15)
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    pub fn uniform(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// Standard normal via Box-Muller.
    pub fn normal(&mut self) -> f64 {
        let u1 = self.uniform().max(1e-12);
        let u2 = self.uniform();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
    }
}

pub fn weekdays_ending(end: NaiveDate, count: usize) -> Vec<NaiveDate> {
    let mut out = Vec::new();
    let mut d = end;
    while out.len() < count {
        if !matches!(d.weekday(), Weekday::Sat | Weekday::Sun) {
            out.push(d);
        }
        d -= Duration::days(1);
    }
    out.reverse();
    out
}

pub fn bars(days: &[NaiveDate], seed: u64, start_price: f64) -> Vec<Bar> {
    let mut rng = Rng::new(seed);
    let mut out = Vec::with_capacity(days.len() * 390);
    let mut price = start_price;
    for day in days {
        let drift = rng.normal() * 0.00003; // ~1.2% daily trend sd
        price *= (rng.normal() * 0.005).exp();
        let mut t = et_at(*day, session_open());
        for i in 0..390 {
            let edge = !(30..=360).contains(&i);
            let vol = if edge { 0.0012 } else { 0.0007 };
            let o = price;
            let c = o * (drift + rng.normal() * vol).exp();
            let h = o.max(c) * (1.0 + (rng.normal() * vol / 2.0).abs());
            let l = o.min(c) * (1.0 - (rng.normal() * vol / 2.0).abs());
            let v = (50_000.0 + rng.uniform() * 100_000.0) * if edge { 3.0 } else { 1.0 };
            out.push(Bar { ts: t, open: o, high: h, low: l, close: c, volume: v.round() });
            price = c;
            t += Duration::minutes(1);
        }
    }
    out
}
