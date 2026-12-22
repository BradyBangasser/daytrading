//! Choosing which strategy (and parameters) to run per symbol, and the walk-forward
//! backtest that proves whether doing so actually helps.
//!
//! Everything here is strictly out-of-sample: decisions for day D are made only from
//! simulations of days before D.
use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use tracing::info;

use super::features::FEATURE_NAMES;
use super::logistic::{Logistic, Payoff, TradeFilter};
use crate::backtest::{feed_symbols, sim_engine, simulate_day, MarketData, RunResult, SimConfig};
use crate::models::Trade;
use crate::strategy::{StrategySpec, STRATEGY_KINDS};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SelectorConfig {
    /// false: skip the daily choice and trade `default_strategy` on every symbol.
    pub enabled: bool,
    /// Trailing sessions each candidate is evaluated on.
    pub lookback_days: usize,
    /// Candidates with fewer trades than this in the lookback are ignored.
    pub min_trades: usize,
    /// Shrinkage: score = mean_R * n / (n + k). Larger k distrusts small samples more.
    pub shrink_k: f64,
}

impl Default for SelectorConfig {
    fn default() -> Self {
        Self { enabled: true, lookback_days: 20, min_trades: 5, shrink_k: 10.0 }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterConfig {
    pub enabled: bool,
    /// Take a signal only if its expected profit, in R (multiples of the amount risked),
    /// is at least this. 0 = any positive expectation.
    pub min_expected_r: f64,
    /// Strategy kinds with fewer training trades than this pass unfiltered.
    pub min_kind_trades: usize,
    pub lookback_days: usize,
    pub retrain_every_days: usize,
    pub min_samples: usize,
    pub l2: f64,
}

impl Default for FilterConfig {
    fn default() -> Self {
        Self { enabled: true, min_expected_r: 0.0, min_kind_trades: 20, lookback_days: 60, retrain_every_days: 5, min_samples: 60, l2: 1.0 }
    }
}

/// Cached single-symbol, single-day simulations: (candidate index, symbol, day) -> trades.
/// Each day's simulation is independent (fresh account), so results can be reused by
/// every later lookback window.
#[derive(Default)]
pub struct DayCache {
    map: HashMap<(usize, String, NaiveDate), Vec<Trade>>,
}

impl DayCache {
    pub fn trades(
        &mut self,
        ci: usize,
        spec: &StrategySpec,
        symbol: &str,
        day: NaiveDate,
        data: &MarketData,
        cfg: &SimConfig,
    ) -> Result<&[Trade]> {
        let key = (ci, symbol.to_string(), day);
        if !self.map.contains_key(&key) {
            let mut engine = sim_engine(cfg, cfg.cash);
            engine.assignments.insert(symbol.to_string(), spec.clone());
            simulate_day(&mut engine, data, day, &feed_symbols(data, &[symbol.to_string()]), None)?;
            self.map.insert(key.clone(), std::mem::take(&mut engine.broker.trades));
        }
        Ok(&self.map[&key])
    }

    /// All cached trades from the given days (training data for the filter).
    pub fn trades_in(&self, days: &[NaiveDate]) -> Vec<&Trade> {
        let mut keys: Vec<_> = self.map.keys().filter(|(_, _, d)| days.binary_search(d).is_ok()).collect();
        keys.sort();
        keys.into_iter().flat_map(|k| self.map[k].iter()).collect()
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Choice {
    pub symbol: String,
    pub spec: Option<StrategySpec>,
    pub score: f64,
    pub trades: usize,
    pub mean_r: f64,
    /// (label, score, trades) for every candidate, best first.
    pub ranking: Vec<(String, f64, usize)>,
}

impl Choice {
    pub fn describe(&self) -> String {
        match &self.spec {
            Some(s) => format!(
                "{:<6} -> {}  (score {:+.3}, avg {:+.2}R over {} trades)",
                self.symbol,
                s.label(),
                self.score,
                self.mean_r,
                self.trades
            ),
            None => format!("{:<6} -> no trade (no candidate had a positive edge in the lookback)", self.symbol),
        }
    }
}

pub fn choose(
    symbol: &str,
    candidates: &[StrategySpec],
    past_days: &[NaiveDate],
    cache: &mut DayCache,
    data: &MarketData,
    sim: &SimConfig,
    cfg: &SelectorConfig,
) -> Result<Choice> {
    let mut ranking = Vec::new();
    let mut best: Option<(usize, f64, usize, f64)> = None;
    for (ci, spec) in candidates.iter().enumerate() {
        let mut rs = Vec::new();
        for day in past_days {
            rs.extend(cache.trades(ci, spec, symbol, *day, data, sim)?.iter().map(Trade::r_multiple));
        }
        let n = rs.len();
        let mean_r = if n > 0 { rs.iter().sum::<f64>() / n as f64 } else { 0.0 };
        let score = if n >= cfg.min_trades { mean_r * n as f64 / (n as f64 + cfg.shrink_k) } else { f64::NEG_INFINITY };
        ranking.push((spec.label(), score, n));
        if score.is_finite() && best.is_none_or(|b| score > b.1) {
            best = Some((ci, score, n, mean_r));
        }
    }
    ranking.sort_by(|a, b| b.1.total_cmp(&a.1));
    let (spec, score, trades, mean_r) = match best {
        Some((ci, score, n, m)) if score > 0.0 => (Some(candidates[ci].clone()), score, n, m),
        Some((_, score, n, m)) => (None, score, n, m),
        None => (None, 0.0, 0, 0.0),
    };
    Ok(Choice { symbol: symbol.to_string(), spec, score, trades, mean_r, ranking })
}

pub fn train_filter(cache: &DayCache, days: &[NaiveDate], cfg: &FilterConfig) -> Option<TradeFilter> {
    let trades = cache.trades_in(days);
    if trades.len() < cfg.min_samples {
        return None;
    }
    let x: Vec<Vec<f64>> = trades.iter().map(|t| t.features.clone()).collect();
    let y: Vec<bool> = trades.iter().map(|t| t.r_multiple() > 0.0).collect();
    let payoffs = STRATEGY_KINDS
        .iter()
        .map(|k| Payoff::from_r(trades.iter().filter(|t| t.strategy.split('(').next() == Some(*k)).map(|t| t.r_multiple())))
        .collect();
    Some(TradeFilter {
        model: Logistic::fit(&x, &y, cfg.l2, 400),
        payoffs,
        min_expected_r: cfg.min_expected_r,
        min_kind_trades: cfg.min_kind_trades,
    })
}

pub struct WalkForward {
    pub result: RunResult,
    /// Per day: the choices made that morning.
    pub decisions: Vec<(NaiveDate, Vec<Choice>)>,
    pub last_filter: Option<TradeFilter>,
}

/// Trade `test_days` one at a time. Before each day, pick a strategy per symbol from the
/// preceding `lookback_days` sessions and (optionally) retrain the trade filter on the
/// preceding `filter.lookback_days` sessions.
#[allow(clippy::too_many_arguments)]
pub fn walk_forward(
    name: &str,
    data: &MarketData,
    symbols: &[String],
    candidates: &[StrategySpec],
    sim: &SimConfig,
    sel: &SelectorConfig,
    filter_cfg: Option<&FilterConfig>,
    screen: Option<&StrategySpec>,
    test_days: &[NaiveDate],
    cache: &mut DayCache,
) -> Result<WalkForward> {
    let mut engine = sim_engine(sim, sim.cash);
    let feed = feed_symbols(data, symbols);
    let mut curve = Vec::new();
    let mut picks: BTreeMap<String, usize> = BTreeMap::new();
    let mut decisions = Vec::new();
    let mut since_train = usize::MAX;

    for day in test_days {
        let idx = data.days.partition_point(|d| d < day);
        let past = &data.days[idx.saturating_sub(sel.lookback_days)..idx];
        let mut choices = Vec::new();
        engine.assignments.clear();
        for s in symbols {
            let c = choose(s, candidates, past, cache, data, sim, sel)?;
            let label = c.spec.as_ref().map_or("no trade".to_string(), StrategySpec::label);
            *picks.entry(label).or_default() += 1;
            if let Some(spec) = &c.spec {
                engine.assignments.insert(s.clone(), spec.clone());
            }
            choices.push(c);
        }
        if let Some(fc) = filter_cfg {
            since_train = since_train.saturating_add(1);
            if since_train >= fc.retrain_every_days {
                let window = &data.days[idx.saturating_sub(fc.lookback_days)..idx];
                // Make sure every candidate has been simulated on the whole training window.
                for s in symbols {
                    for (ci, spec) in candidates.iter().enumerate() {
                        for d in window {
                            cache.trades(ci, spec, s, *d, data, sim)?;
                        }
                    }
                }
                engine.filter = train_filter(cache, window, fc);
                since_train = 0;
            }
        }
        let mut today_feed = feed.clone();
        if let Some(spec) = screen {
            for p in data.picks(*day) {
                if !today_feed.contains(&p.symbol) {
                    engine.assignments.insert(p.symbol.clone(), spec.clone());
                    today_feed.push(p.symbol.clone());
                    *picks.entry(format!("screened {}", spec.kind())).or_default() += 1;
                }
            }
        }
        simulate_day(&mut engine, data, *day, &today_feed, Some(&mut curve))?;
        decisions.push((*day, choices));
    }
    info!("walk-forward {name}: {} days", test_days.len());
    let last_filter = engine.filter.clone();
    Ok(WalkForward {
        result: RunResult {
            name: name.to_string(),
            start_cash: sim.cash,
            end_equity: engine.broker.equity_now(),
            trades: std::mem::take(&mut engine.broker.trades),
            curve,
            picks,
        },
        decisions,
        last_filter,
    })
}

pub fn describe_filter(f: &TradeFilter) -> String {
    let mut out = f.model.describe(&FEATURE_NAMES);
    out.push_str(&format!("\n  take a signal if expected profit >= {:+.2}R; payoffs by strategy:", f.min_expected_r));
    for (k, p) in STRATEGY_KINDS.iter().zip(&f.payoffs) {
        if p.trades == 0 {
            continue;
        }
        let breakeven = p.avg_loss_r / (p.avg_win_r + p.avg_loss_r);
        let note = if p.trades < f.min_kind_trades { " (too few to filter)" } else { "" };
        out.push_str(&format!(
            "\n    {k:<15} avg win {:+.2}R, avg loss -{:.2}R over {} trades -> needs win chance >= {:.0}%{note}",
            p.avg_win_r,
            p.avg_loss_r,
            p.trades,
            breakeven * 100.0
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::session_open;
    use crate::sentiment::SentimentConfig;
    use crate::synthetic;

    fn sim() -> SimConfig {
        SimConfig {
            risk: Default::default(),
            flatten_at: crate::models::hm(15, 55),
            cash: 25_000.0,
            slippage_bps: 2.0,
            slippage_cents: 0.0,
            sentiment: SentimentConfig::default(),
        }
    }

    #[test]
    fn selection_never_uses_today_or_later() {
        let days = synthetic::weekdays_ending(NaiveDate::from_ymd_opt(2026, 12, 4).unwrap(), 30);
        let mut bars = BTreeMap::new();
        bars.insert("AAA".to_string(), synthetic::bars(&days, 1, 100.0));
        let data = MarketData::new(bars, vec![], vec![]);
        let candidates = vec![StrategySpec::default_for("vwap_ema").unwrap(), StrategySpec::default_for("orb").unwrap()];
        let mut cache = DayCache::default();
        let test_days = &data.days[20..];
        walk_forward("t", &data, &["AAA".into()], &candidates, &sim(), &SelectorConfig::default(), Some(&FilterConfig { min_samples: 5, ..Default::default() }), None, test_days, &mut cache).unwrap();
        // The cache holds only per-candidate simulations used for decisions. None may be
        // from the last test day: it is never in any lookback or training window.
        let last = *data.days.last().unwrap();
        assert!(cache.map.keys().all(|(_, _, d)| *d < last));
    }

    #[test]
    fn walk_forward_ends_flat_every_day() {
        let days = synthetic::weekdays_ending(NaiveDate::from_ymd_opt(2026, 12, 4).unwrap(), 25);
        let mut bars = BTreeMap::new();
        bars.insert("AAA".to_string(), synthetic::bars(&days, 2, 100.0));
        bars.insert("SPY".to_string(), synthetic::bars(&days, 3, 500.0));
        let data = MarketData::new(bars, vec![], vec![]);
        let candidates = vec![StrategySpec::default_for("vwap_ema").unwrap()];
        let mut cache = DayCache::default();
        let wf = walk_forward("t", &data, &["AAA".into()], &candidates, &sim(), &SelectorConfig { min_trades: 1, ..Default::default() }, None, None, &data.days[20..], &mut cache).unwrap();
        for t in &wf.result.trades {
            assert_eq!(t.entry_ts.date_naive(), t.exit_ts.date_naive());
            assert!(t.exit_ts.time() <= crate::models::hm(15, 56));
            assert!(t.entry_ts.time() >= session_open());
        }
    }
}
