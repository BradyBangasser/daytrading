//! Features describing the situation when a strategy wants to enter. Logged with every
//! trade so the trade filter can learn which situations tend to work.
use crate::indicators::{Atr, RollingMean, Vwap};
use crate::models::Bar;
use crate::strategy::BarContext;

pub const FEATURE_NAMES: [&str; 19] = [
    "time_of_day",
    "atr_pct",
    "vwap_distance_atr",
    "gap_pct",
    "relative_volume",
    "spy_trend",
    "sentiment_recent",
    "sentiment_day",
    "news_count",
    "strong_news_recency",
    "political_post_recency",
    "market_sentiment",
    "congress_bias",
    "is_orb",
    "is_news_momentum",
    "is_noise_breakout",
    "is_late_momentum",
    "is_orb_sip",
    "is_gap_fade",
];

/// Per-symbol indicators maintained by the engine regardless of which strategy runs.
#[derive(Clone, Debug)]
pub struct FeatureTracker {
    atr: Atr,
    vwap: Vwap,
    volume: RollingMean,
    day_open: Option<f64>,
    prev_close: Option<f64>,
    last_close: Option<f64>,
    rvol: f64,
}

impl Default for FeatureTracker {
    fn default() -> Self {
        Self {
            atr: Atr::new(14),
            vwap: Vwap::default(),
            volume: RollingMean::new(20),
            day_open: None,
            prev_close: None,
            last_close: None,
            rvol: 1.0,
        }
    }
}

impl FeatureTracker {
    pub fn new_day(&mut self) {
        let prev = self.last_close.or(self.prev_close);
        *self = Self { prev_close: prev, ..Self::default() };
    }

    pub fn seed_prev_close(&mut self, close: f64) {
        if self.prev_close.is_none() && self.last_close.is_none() {
            self.prev_close = Some(close);
        }
    }

    pub fn update(&mut self, b: &Bar) {
        self.day_open.get_or_insert(b.open);
        self.atr.update(b.high, b.low, b.close);
        self.vwap.update(b.high, b.low, b.close, b.volume);
        self.rvol = self.volume.mean().filter(|m| *m > 0.0).map_or(1.0, |m| b.volume / m);
        self.volume.push(b.volume);
        self.last_close = Some(b.close);
    }

    fn trend(&self) -> f64 {
        match (self.last_close, self.vwap.value) {
            (Some(c), Some(v)) if c > v => 1.0,
            (Some(c), Some(v)) if c < v => -1.0,
            _ => 0.0,
        }
    }
}

fn recency(minutes: f64, scale: f64) -> f64 {
    if minutes.is_finite() { (-minutes.max(0.0) / scale).exp() } else { 0.0 }
}

pub fn build(
    t: &FeatureTracker,
    spy: Option<&FeatureTracker>,
    ctx: &BarContext,
    minutes_since_political: f64,
    strategy_kind: usize,
) -> Vec<f64> {
    let b = ctx.bar;
    let atr = t.atr.value.unwrap_or(0.0);
    let minutes_in = (b.ts.time() - crate::models::session_open()).num_minutes() as f64;
    let vwap_dist = match (t.vwap.value, atr > 0.0) {
        (Some(v), true) => ((b.close - v) / atr).clamp(-5.0, 5.0),
        _ => 0.0,
    };
    let gap = match (t.day_open, t.prev_close) {
        (Some(o), Some(p)) if p > 0.0 => ((o / p - 1.0) * 100.0).clamp(-10.0, 10.0),
        _ => 0.0,
    };
    vec![
        minutes_in / 390.0,
        if b.close > 0.0 { (atr / b.close * 100.0).min(5.0) } else { 0.0 },
        vwap_dist,
        gap,
        t.rvol.clamp(0.0, 10.0),
        spy.map_or(0.0, |s| s.trend()),
        ctx.sentiment.recent.clamp(-3.0, 3.0),
        ctx.sentiment.day.clamp(-5.0, 5.0),
        ctx.sentiment.count.max(0.0).ln_1p(),
        recency(ctx.sentiment.minutes_since_strong, 60.0),
        recency(minutes_since_political, 120.0),
        ctx.market.recent.clamp(-3.0, 3.0),
        ctx.congress_bias,
        (strategy_kind == 1) as u8 as f64,
        (strategy_kind == 2) as u8 as f64,
        (strategy_kind == 3) as u8 as f64,
        (strategy_kind == 4) as u8 as f64,
        (strategy_kind == 5) as u8 as f64,
        (strategy_kind == 6) as u8 as f64,
    ]
}
