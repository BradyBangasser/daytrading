//! Trading strategies. One instance per symbol per trading day.
//!
//! A strategy sees each completed bar plus the current sentiment context and may return:
//! - `Action::Buy` with a stop (required) and optional target: open a long position;
//! - `Action::Short` with a stop above the price and optional target below: open a short;
//! - `Action::Exit`: close the open position.
//!
//! Stops and targets are enforced by the broker; the engine flattens everything at day end.
mod gap_fade;
mod late_momentum;
mod news_momentum;
mod noise_breakout;
mod orb;
mod orb_sip;
mod vwap_ema;

pub use late_momentum::LateMomentum;
pub use news_momentum::NewsMomentum;
pub use noise_breakout::NoiseBreakout;
pub use orb::OpeningRangeBreakout;
pub use orb_sip::OrbStocksInPlay;
pub use vwap_ema::VwapEma;

use serde::{Deserialize, Serialize};

use crate::history::DaySummary;
use crate::models::Bar;

/// Sentiment state for one symbol (or the whole market) at a moment in time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SymbolSentiment {
    /// Sum of event scores decayed with the short half-life (~1h): "what's the news right now".
    pub recent: f64,
    /// Same with a long half-life (~a session): "how has today's news been".
    pub day: f64,
    /// Decayed count of scored events (long half-life).
    pub count: f64,
    /// Minutes since the last event whose |score| crossed the "strong" threshold.
    pub minutes_since_strong: f64,
}

impl Default for SymbolSentiment {
    fn default() -> Self {
        Self { recent: 0.0, day: 0.0, count: 0.0, minutes_since_strong: f64::INFINITY }
    }
}

pub struct BarContext<'a> {
    pub bar: &'a Bar,
    pub in_position: bool,
    pub sentiment: SymbolSentiment,
    pub market: SymbolSentiment,
    /// Net congressional buying (+) or selling (-) disclosed recently, in [-1, 1].
    pub congress_bias: f64,
    /// Summaries of this symbol's previous sessions, oldest first (may be empty).
    pub history: &'a [DaySummary],
    /// Backtests: the same minute's consolidated (SIP) bar, which is what resting orders
    /// trade against. None live and when not loaded; strategies then use `bar`.
    pub exec: Option<&'a Bar>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Buy,
    Short,
    Exit,
}

#[derive(Clone, Debug)]
pub struct Signal {
    pub action: Action,
    pub stop: Option<f64>,
    pub target: Option<f64>,
    pub reason: String,
    /// Fill price of a resting stop order that triggered during this bar (None = market order
    /// at the bar's close).
    pub entry_price: Option<f64>,
}

impl Signal {
    pub fn buy(stop: f64, target: f64, reason: impl Into<String>) -> Self {
        Self { action: Action::Buy, stop: Some(stop), target: Some(target), reason: reason.into(), entry_price: None }
    }
    /// Buy with a protective stop and no profit target: held until the strategy exits,
    /// the stop is hit, or the end-of-day flatten.
    pub fn buy_open(stop: f64, reason: impl Into<String>) -> Self {
        Self { action: Action::Buy, stop: Some(stop), target: None, reason: reason.into(), entry_price: None }
    }
    /// Sell short with a stop above the price and a target below it.
    pub fn short(stop: f64, target: f64, reason: impl Into<String>) -> Self {
        Self { action: Action::Short, stop: Some(stop), target: Some(target), reason: reason.into(), entry_price: None }
    }
    /// Sell short with a stop and no target: covered by the strategy, the stop, or the day-end flatten.
    pub fn short_open(stop: f64, reason: impl Into<String>) -> Self {
        Self { action: Action::Short, stop: Some(stop), target: None, reason: reason.into(), entry_price: None }
    }
    /// Mark this entry as filled by a resting stop order at `price`.
    pub fn at(mut self, price: f64) -> Self {
        self.entry_price = Some(price);
        self
    }
    pub fn exit(reason: impl Into<String>) -> Self {
        Self { action: Action::Exit, stop: None, target: None, reason: reason.into(), entry_price: None }
    }
}

pub trait Strategy {
    fn on_bar(&mut self, ctx: &BarContext) -> Option<Signal>;
}

/// A strategy plus its parameters. Serializable so configs and selector decisions can name it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StrategySpec {
    VwapEma { fast: usize, slow: usize, stop_atr: f64, target_atr: f64 },
    Orb { range_minutes: u32, reward_risk: f64 },
    NewsMomentum { threshold: f64, min_rvol: f64, stop_atr: f64, target_atr: f64 },
    /// Zarattini, Aziz & Barbon (2024), "Beat the Market": buy when price leaves the
    /// day's "noise area" (the typical move from the open by this time of day).
    NoiseBreakout { lookback: usize, band_mult: f64 },
    /// Gao, Han, Li & Zhou (2018), "Market Intraday Momentum": a positive first half-hour
    /// predicts a positive last half-hour. Buy at 15:30, sell at the close.
    LateMomentum { min_first_pct: f64, confirm: bool, stop_pct: f64 },
    /// Zarattini, Barbon & Aziz (2024), "A Profitable Day Trading Strategy for the U.S.
    /// Equity Market": 5-minute opening range breakout, only on unusually active
    /// ("in play") stocks. Stop at a fraction of daily ATR, hold to the close.
    /// `short`: also take the paper's short side (bearish opening candle, break of the low).
    OrbSip {
        min_rvol: f64,
        stop_atr_frac: f64,
        #[serde(default)]
        short: bool,
        /// Enter with a stop order resting at the range high (low for shorts) instead of a
        /// market order after a 1-minute close beyond it, as in the paper.
        #[serde(default)]
        stop_entry: bool,
        /// Skip stocks whose 14-day ATR is below this % of price (0 = off).
        #[serde(default)]
        min_atr_pct: f64,
    },
    /// Short a stock that gapped up at least `min_gap` once it breaks its opening range low.
    GapFade { min_gap: f64, range_minutes: u32, fill_target: bool },
}

pub const STRATEGY_KINDS: [&str; 7] =
    ["vwap_ema", "orb", "news_momentum", "noise_breakout", "late_momentum", "orb_sip", "gap_fade"];

impl StrategySpec {
    pub fn build(&self) -> Box<dyn Strategy> {
        match *self {
            StrategySpec::VwapEma { fast, slow, stop_atr, target_atr } => {
                Box::new(VwapEma::new(fast, slow, stop_atr, target_atr))
            }
            StrategySpec::Orb { range_minutes, reward_risk } => {
                Box::new(OpeningRangeBreakout::new(range_minutes, reward_risk))
            }
            StrategySpec::NewsMomentum { threshold, min_rvol, stop_atr, target_atr } => {
                Box::new(NewsMomentum::new(threshold, min_rvol, stop_atr, target_atr))
            }
            StrategySpec::NoiseBreakout { lookback, band_mult } => Box::new(NoiseBreakout::new(lookback, band_mult)),
            StrategySpec::LateMomentum { min_first_pct, confirm, stop_pct } => {
                Box::new(LateMomentum::new(min_first_pct, confirm, stop_pct))
            }
            StrategySpec::OrbSip { min_rvol, stop_atr_frac, short, stop_entry, min_atr_pct } => {
                Box::new(OrbStocksInPlay::new(min_rvol, stop_atr_frac, short).with_stop_entry(stop_entry).with_min_atr_pct(min_atr_pct))
            }
            StrategySpec::GapFade { min_gap, range_minutes, fill_target } => {
                Box::new(gap_fade::GapFade::new(min_gap, range_minutes, fill_target))
            }
        }
    }

    pub fn kind(&self) -> &'static str {
        STRATEGY_KINDS[self.kind_index()]
    }

    pub fn kind_index(&self) -> usize {
        match self {
            StrategySpec::VwapEma { .. } => 0,
            StrategySpec::Orb { .. } => 1,
            StrategySpec::NewsMomentum { .. } => 2,
            StrategySpec::NoiseBreakout { .. } => 3,
            StrategySpec::LateMomentum { .. } => 4,
            StrategySpec::OrbSip { .. } => 5,
            StrategySpec::GapFade { .. } => 6,
        }
    }

    /// Short human-readable name including parameters.
    pub fn label(&self) -> String {
        match self {
            StrategySpec::VwapEma { fast, slow, stop_atr, target_atr } => {
                format!("vwap_ema({fast}/{slow} stop {stop_atr}atr tgt {target_atr}atr)")
            }
            StrategySpec::Orb { range_minutes, reward_risk } => format!("orb({range_minutes}m {reward_risk}R)"),
            StrategySpec::NewsMomentum { threshold, min_rvol, stop_atr, target_atr } => {
                format!("news_momentum(>{threshold} rvol {min_rvol} stop {stop_atr}atr tgt {target_atr}atr)")
            }
            StrategySpec::NoiseBreakout { lookback, band_mult } => format!("noise_breakout({lookback}d x{band_mult})"),
            StrategySpec::LateMomentum { min_first_pct, confirm, stop_pct } => {
                format!("late_momentum(>{min_first_pct}%{} stop {stop_pct}%)", if *confirm { " confirmed" } else { "" })
            }
            StrategySpec::OrbSip { min_rvol, stop_atr_frac, short, stop_entry, min_atr_pct } => {
                format!(
                    "orb_sip(rvol {min_rvol} stop {stop_atr_frac}atr{}{}{})",
                    if *short { " long+short" } else { "" },
                    if *stop_entry { " stop-entry" } else { "" },
                    if *min_atr_pct > 0.0 { format!(" atr>={min_atr_pct}%") } else { String::new() }
                )
            }
            StrategySpec::GapFade { min_gap, range_minutes, fill_target } => {
                format!("gap_fade(>{:.0}% {range_minutes}m{})", min_gap * 100.0, if *fill_target { " fill" } else { "" })
            }
        }
    }

    /// The default parameters for a strategy name.
    pub fn default_for(kind: &str) -> Option<Self> {
        Some(match kind {
            "vwap_ema" => StrategySpec::VwapEma { fast: 9, slow: 21, stop_atr: 1.5, target_atr: 3.0 },
            "orb" => StrategySpec::Orb { range_minutes: 15, reward_risk: 2.0 },
            "news_momentum" => {
                StrategySpec::NewsMomentum { threshold: 0.6, min_rvol: 1.5, stop_atr: 1.5, target_atr: 3.0 }
            }
            "noise_breakout" => StrategySpec::NoiseBreakout { lookback: 14, band_mult: 1.0 },
            "late_momentum" => StrategySpec::LateMomentum { min_first_pct: 0.0, confirm: false, stop_pct: 0.5 },
            "orb_sip" => StrategySpec::OrbSip { min_rvol: 1.0, stop_atr_frac: 0.1, short: false, stop_entry: false, min_atr_pct: 0.0 },
            "gap_fade" => StrategySpec::GapFade { min_gap: 0.2, range_minutes: 5, fill_target: false },
            _ => return None,
        })
    }
}

#[cfg(test)]
pub(crate) mod test_util {
    use super::*;
    use crate::models::{et_at, hm};
    use chrono::NaiveDate;

    pub fn bar_at(h: u32, m: u32, o: f64, hi: f64, lo: f64, c: f64) -> Bar {
        let day = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
        Bar { ts: et_at(day, hm(h, m)), open: o, high: hi, low: lo, close: c, volume: 1000.0 }
    }

    pub fn ctx<'a>(bar: &'a Bar, in_position: bool, recent: f64) -> BarContext<'a> {
        BarContext {
            bar,
            in_position,
            sentiment: SymbolSentiment { recent, ..Default::default() },
            market: SymbolSentiment::default(),
            congress_bias: 0.0,
            history: &[],
            exec: None,
        }
    }
}
