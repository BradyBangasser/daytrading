//! "Stocks in play" screener (after Zarattini, Barbon & Aziz 2024).
//!
//! Each morning at 9:35, rank every liquid US stock by how unusual its first five minutes
//! of volume are compared with its own 14-day average for the same window, and trade the
//! top names with the 5-minute opening range breakout (`orb_sip`). Stocks are usually "in
//! play" because of news (earnings, FDA decisions, upgrades), which is where intraday
//! trends tend to persist.
//!
//! Data: the list of tradable symbols, daily bars for all of them (consolidated SIP feed by
//! default: free on Alpaca for data older than 15 minutes), the 9:30 5-minute bar for the
//! liquid ones (the configured real-time feed, so backtests match what live trading sees),
//! and full minute bars only for the stocks actually picked.
use std::collections::{BTreeMap, HashMap};

use anyhow::{Context, Result};
use chrono::{Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::broker::alpaca::AlpacaClient;
use crate::history::{avg_open5_volume, avg_volume, DaySummary, Ohlcv};
use crate::models::{et_at, hm, in_session, session_close, session_open, ET};
use crate::store::{BarTable, DayTable, Store};
use crate::strategy::StrategySpec;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreenConfig {
    pub enabled: bool,
    /// How many of the highest relative-volume stocks to consider each day (the long side
    /// trades the ones whose first 5 minutes were up).
    pub top_n: usize,
    pub min_price: f64,
    /// Minimum average daily share volume over `lookback` days.
    pub min_avg_volume: f64,
    /// Minimum opening-5-minute volume vs its `lookback`-day average (1.0 = normal).
    pub min_rvol: f64,
    pub lookback: usize,
    /// Feed for daily bars: "sip" (all exchanges; free when >15 min old) or "iex".
    pub daily_feed: String,
    /// The strategy run on screened stocks.
    pub strategy: StrategySpec,
}

impl Default for ScreenConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            top_n: 20,
            min_price: 5.0,
            min_avg_volume: 1_000_000.0,
            min_rvol: 1.0,
            lookback: 14,
            daily_feed: "sip".into(),
            strategy: StrategySpec::OrbSip { min_rvol: 1.0, stop_atr_frac: 0.1, short: false, stop_entry: false, min_atr_pct: 0.0 },
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Pick {
    pub symbol: String,
    pub rvol: f64,
    pub open5: Ohlcv,
}

impl Pick {
    pub fn bullish(&self) -> bool {
        self.open5.close > self.open5.open
    }
}

/// The `top_n` stocks by opening relative volume on `day` (bullish or not), using only
/// each stock's 9:30-9:35 bar for that day and data from earlier days.
pub fn rank(day: NaiveDate, data: &HashMap<String, Vec<DaySummary>>, cfg: &ScreenConfig) -> Vec<Pick> {
    let mut picks: Vec<Pick> = data
        .iter()
        .filter_map(|(sym, days)| {
            let i = days.partition_point(|d| d.day < day);
            let open5 = days.get(i).filter(|d| d.day == day)?.open5?;
            let prior = &days[i.saturating_sub(cfg.lookback)..i];
            if prior.iter().filter(|d| d.open5.is_some()).count() < cfg.lookback / 2 || open5.open < cfg.min_price {
                return None;
            }
            if avg_volume(prior, cfg.lookback)? < cfg.min_avg_volume {
                return None;
            }
            let avg5 = avg_open5_volume(prior, cfg.lookback).filter(|v| *v > 0.0)?;
            let rvol = open5.volume / avg5;
            (rvol >= cfg.min_rvol).then(|| Pick { symbol: sym.clone(), rvol, open5 })
        })
        .collect();
    picks.sort_by(|a, b| b.rvol.total_cmp(&a.rvol).then_with(|| a.symbol.cmp(&b.symbol)));
    picks.truncate(cfg.top_n);
    picks
}

/// Bullish picks per day for [from, to], plus the day summaries they need.
pub struct Screened {
    pub picks: BTreeMap<NaiveDate, Vec<Pick>>,
    pub daily: HashMap<String, Vec<DaySummary>>,
}

impl ScreenConfig {
    /// Whether the screener's strategy also trades the short side (bearish opens).
    pub fn trades_short(&self) -> bool {
        matches!(self.strategy, StrategySpec::OrbSip { short: true, .. })
    }

    /// Picks the strategy can act on: bullish opens, plus bearish ones when it shorts.
    pub fn tradable(&self, p: &Pick) -> bool {
        p.bullish() || (self.trades_short() && p.open5.close < p.open5.open)
    }
}

pub fn screen_days(store: &Store, cfg: &ScreenConfig, days: &[NaiveDate], exclude: &[String]) -> Result<Screened> {
    let (Some(first), Some(last)) = (days.first(), days.last()) else {
        return Ok(Screened { picks: BTreeMap::new(), daily: HashMap::new() });
    };
    let all = store.load_screen(*first, *last, cfg.lookback as i64 * 2 + 10)?;
    let mut picks = BTreeMap::new();
    for day in days {
        let p: Vec<Pick> = rank(*day, &all, cfg).into_iter().filter(|p| cfg.tradable(p) && !exclude.contains(&p.symbol)).collect();
        if !p.is_empty() {
            picks.insert(*day, p);
        }
    }
    let used: std::collections::HashSet<&String> = picks.values().flatten().map(|p| &p.symbol).collect();
    let daily = all.into_iter().filter(|(s, _)| used.contains(s)).collect();
    Ok(Screened { picks, daily })
}

const CHUNK: usize = 200;

fn to_rows(map: HashMap<String, Vec<crate::models::Bar>>, keep: impl Fn(&crate::models::Bar) -> bool) -> Vec<(String, NaiveDate, Ohlcv)> {
    map.into_iter()
        .flat_map(|(s, list)| {
            list.into_iter().filter(|b| keep(b)).map(move |b| {
                (s.clone(), b.day(), Ohlcv { open: b.open, high: b.high, low: b.low, close: b.close, volume: b.volume })
            })
        })
        .collect()
}

/// Every US-listed symbol, including delisted ones (refreshed weekly), so screening past
/// days isn't limited to the stocks that survived to today.
pub fn history_universe(store: &Store, client: &AlpacaClient) -> Result<Vec<String>> {
    let today = Utc::now().date_naive();
    let fresh = store.meta_get("universe_all_at")?.and_then(|d| d.parse::<NaiveDate>().ok()).is_some_and(|d| today - d < Duration::days(7));
    if fresh && let Some(list) = store.meta_get("universe_all")? {
        return Ok(serde_json::from_str(&list)?);
    }
    let list: Vec<String> = client.all_equity_symbols()?.into_iter().map(|(s, _)| s).collect();
    store.meta_set("universe_all", &serde_json::to_string(&list)?)?;
    store.meta_set("universe_all_at", &today.to_string())?;
    Ok(list)
}

/// Incremental download of everything the screener needs for the last `days` calendar
/// days (completed sessions only).
pub fn backfill(store: &mut Store, client: &AlpacaClient, cfg: &ScreenConfig, core: &[String], days: i64, say: &dyn Fn(String)) -> Result<()> {
    let yesterday = Utc::now().with_timezone(&ET).date_naive() - Duration::days(1);
    let start = yesterday - Duration::days(days);
    let daily_start = start - Duration::days(cfg.lookback as i64 * 2 + 10);
    // All prices and volumes are split-adjusted: otherwise a split's jump in share volume
    // looks like a stock coming "in play" for weeks.
    let symbols = history_universe(store, client)?;
    say(format!("screen universe: {} symbols (incl. delisted)", symbols.len()));

    // 1. Daily bars for everything.
    let (have_from, have_to) = store.day_bar_range(DayTable::Daily)?;
    let mut ranges = Vec::new();
    match (have_from, have_to) {
        (Some(a), Some(b)) => {
            if daily_start < a {
                ranges.push((daily_start, a - Duration::days(1)));
            }
            if b < yesterday {
                ranges.push((b + Duration::days(1), yesterday));
            }
        }
        _ => ranges.push((daily_start, yesterday)),
    }
    for (a, b) in ranges {
        let mut n = 0;
        for (i, chunk) in symbols.chunks(CHUNK).enumerate() {
            let map = client
                .bars_adjusted(chunk, "1Day", et_at(a, hm(0, 0)).to_utc(), et_at(b, hm(23, 59)).to_utc(), &cfg.daily_feed, "split")
                .with_context(|| format!("daily bars from the {:?} feed (set [screen] daily_feed = \"iex\" if your plan lacks it)", cfg.daily_feed))?;
            n += store.insert_day_bars(DayTable::Daily, &to_rows(map, |_| true))?;
            if i % 10 == 9 {
                say(format!("screen daily {a} .. {b}: {}/{} symbols", (i + 1) * CHUNK, symbols.len()));
            }
        }
        say(format!("screen daily {a} .. {b}: +{n} bars"));
    }

    // 2. The 9:30 5-minute bar for each liquid stock, each session.
    let sessions = store.daily_days(start, yesterday)?;
    let todo: Vec<NaiveDate> = sessions.iter().copied().filter(|d| !store.screen_day_done(*d).unwrap_or(false)).collect();
    for (k, day) in todo.iter().enumerate() {
        let liquid = store.liquid_symbols(*day, cfg.lookback, cfg.min_avg_volume * 0.8, cfg.min_price * 0.8)?;
        let mut rows = Vec::new();
        for chunk in liquid.chunks(CHUNK) {
            let map = client.bars_adjusted(chunk, "5Min", et_at(*day, session_open()).to_utc(), et_at(*day, hm(9, 31)).to_utc(), client.feed(), "split")?;
            rows.extend(to_rows(map, |b| b.ts.time() == session_open()));
        }
        store.insert_day_bars(DayTable::Open5, &rows)?;
        store.mark_screen_day(*day)?;
        say(format!("screen open {day}: {} liquid, {} opening bars ({}/{})", liquid.len(), rows.len(), k + 1, todo.len()));
    }

    // 3. Minute bars for the stocks each day picks (not already stored as core symbols).
    let screened = screen_days(store, cfg, &sessions, core)?;
    let mut fetched = 0;
    for (day, picks) in &screened.picks {
        let need: Vec<String> =
            picks.iter().map(|p| p.symbol.clone()).filter(|s| !store.screen_minutes_done(s, *day).unwrap_or(false)).collect();
        if need.is_empty() {
            continue;
        }
        let (open, close) = (et_at(*day, session_open()).to_utc(), et_at(*day, session_close()).to_utc());
        let map = client.bars_adjusted(&need, "1Min", open, close, client.feed(), "split")?;
        // Consolidated bars too, for realistic fills and stops in backtests.
        let sip = client.bars_adjusted(&need, "1Min", open, close, "sip", "split")?;
        for s in &need {
            let list: Vec<_> = map.get(s).into_iter().flatten().filter(|b| in_session(&b.ts)).cloned().collect();
            store.insert_bars(s, &list)?;
            let list: Vec<_> = sip.get(s).into_iter().flatten().filter(|b| in_session(&b.ts)).cloned().collect();
            store.insert_bars_in(BarTable::Exec, s, &list)?;
            store.mark_screen_minutes(s, *day)?;
            fetched += 1;
        }
    }
    say(format!("screen minute bars: +{fetched} stock-days ({} screened days)", screened.picks.len()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(n: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, n).unwrap()
    }

    fn series(today_vol: f64, bullish: bool) -> Vec<DaySummary> {
        (1..=15)
            .map(|i| {
                let v = if i == 15 { today_vol } else { 1000.0 };
                DaySummary {
                    day: day(i),
                    open: 20.0,
                    high: 21.0,
                    low: 19.0,
                    close: 20.0,
                    volume: 2e6,
                    open5: Some(Ohlcv { open: 20.0, high: 20.5, low: 19.8, close: if bullish { 20.3 } else { 19.9 }, volume: v }),
                    moves: None,
                }
            })
            .collect()
    }

    #[test]
    fn ranks_by_relative_opening_volume() {
        let mut data = HashMap::new();
        data.insert("HOT".to_string(), series(5000.0, true));
        data.insert("WARM".to_string(), series(2000.0, false));
        data.insert("COLD".to_string(), series(500.0, true));
        let mut thin = series(9000.0, true);
        thin.iter_mut().for_each(|d| d.volume = 1e5); // illiquid
        data.insert("THIN".to_string(), thin);
        let cfg = ScreenConfig { top_n: 5, min_rvol: 1.5, ..Default::default() };
        let picks = rank(day(15), &data, &cfg);
        let names: Vec<&str> = picks.iter().map(|p| p.symbol.as_str()).collect();
        assert_eq!(names, ["HOT", "WARM"]);
        assert!((picks[0].rvol - 5.0).abs() < 1e-9);
        assert!(picks[0].bullish() && !picks[1].bullish());
        // Only earlier days count toward the average: on day 14 nothing is unusual (1.0x).
        assert!(rank(day(14), &data, &cfg).is_empty());
    }
}
