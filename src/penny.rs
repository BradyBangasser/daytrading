//! Penny-stock study: classic short-term trades on low-priced US stocks, measured on
//! split-adjusted daily bars for every listed stock, delisted ones included (so the
//! test isn't limited to survivors).
//!
//! Daily bars give each day's open, high, low and close, which is enough for trades that
//! enter at the open and exit at the close (day trades) or hold overnight (close to next
//! open). Fills at exactly the open or close are optimistic for these stocks, so every
//! trade pays a spread-based cost that grows as the price falls.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use anyhow::Result;
use chrono::{Datelike, Duration, NaiveDate};

use crate::broker::alpaca::AlpacaClient;
use crate::history::Ohlcv;
use crate::models::ET;
use crate::store::{DayTable, Store};

const CHUNK: usize = 200;

/// Download split-adjusted daily bars for every US stock (active and delisted).
pub fn fetch(store: &mut Store, client: &AlpacaClient, from: NaiveDate, to: NaiveDate, say: &dyn Fn(String)) -> Result<()> {
    let syms = client.all_equity_symbols()?;
    let inactive = syms.iter().filter(|(_, a)| !a).count();
    say(format!("{} symbols ({} active, {inactive} delisted/inactive)", syms.len(), syms.len() - inactive));
    let start = from.and_hms_opt(0, 0, 0).unwrap().and_local_timezone(ET).unwrap().to_utc();
    let end = to.and_hms_opt(23, 59, 0).unwrap().and_local_timezone(ET).unwrap().to_utc();
    let names: Vec<String> = syms.into_iter().map(|(s, _)| s).collect();
    let done_key = format!("penny_fetched {from} {to}");
    let resume: usize = store.meta_get(&done_key)?.and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut total = 0;
    for (i, chunk) in names.chunks(CHUNK).enumerate().skip(resume) {
        let map = client.bars_adjusted(chunk, "1Day", start, end, "sip", "split")?;
        let rows: Vec<(String, NaiveDate, Ohlcv)> = map
            .into_iter()
            .flat_map(|(s, list)| {
                list.into_iter().map(move |b| {
                    (s.clone(), b.ts.date_naive(), Ohlcv { open: b.open, high: b.high, low: b.low, close: b.close, volume: b.volume })
                })
            })
            .collect();
        total += store.insert_day_bars(DayTable::SplitAdj, &rows)?;
        store.meta_set(&done_key, &(i + 1).to_string())?;
        if i % 10 == 9 {
            say(format!("  {}/{} symbols, {total} bars", ((i + 1) * CHUNK).min(names.len()), names.len()));
        }
    }
    say(format!("stored {total} daily bars"));
    Ok(())
}

/// One stock on one day, with what was known before the open and what happened after.
#[derive(Clone, Debug)]
pub struct Day {
    pub day: NaiveDate,
    pub symbol: String,
    pub prev_close: f64,
    /// Previous day's close-to-close return.
    pub prev_ret: f64,
    /// Average daily dollar volume over the 20 sessions before this day.
    pub dollar_volume: f64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
}

impl Day {
    pub fn gap(&self) -> f64 {
        self.open / self.prev_close - 1.0
    }
}

/// Days worth looking at: low price and a big gap or a big move the day before.
pub fn candidates(store: &Store, max_price: f64) -> Result<Vec<Day>> {
    let mut out = Vec::new();
    store.for_each_symbol(DayTable::SplitAdj, |sym, rows| {
        for i in 21..rows.len() {
            let (d, b) = &rows[i];
            let (pd, p) = &rows[i - 1];
            let p2 = &rows[i - 2].1;
            // Skip suspensions/gaps in the data and obviously bad prints.
            if (*d - *pd).num_days() > 5 || p.close <= 0.0 || p2.close <= 0.0 || b.open <= 0.0 || b.low <= 0.0 {
                continue;
            }
            if p.close > max_price || p.close < 0.10 {
                continue;
            }
            let gap = b.open / p.close - 1.0;
            let prev_ret = p.close / p2.close - 1.0;
            if !(gap.abs() >= 0.10 || prev_ret.abs() >= 0.20) || gap > 10.0 || prev_ret > 10.0 {
                continue;
            }
            let dollar_volume = rows[i - 20..i].iter().map(|(_, x)| x.close * x.volume).sum::<f64>() / 20.0;
            out.push(Day {
                day: *d,
                symbol: sym.to_string(),
                prev_close: p.close,
                prev_ret,
                dollar_volume,
                open: b.open,
                high: b.high,
                low: b.low,
                close: b.close,
            });
        }
    })?;
    out.sort_by(|a, b| a.day.cmp(&b.day).then(a.symbol.cmp(&b.symbol)));
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Setup {
    /// Opens up at least this much from yesterday's close.
    GapUp(f64),
    GapDown(f64),
    /// Closed up at least this much yesterday.
    PrevUp(f64),
    PrevDown(f64),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Trade {
    /// Buy at the open, sell at the close; exit early at -stop.
    LongDay { stop: Option<f64> },
    /// Short at the open, cover at the close; exit early at +stop against us.
    ShortDay { stop: Option<f64> },
    /// Buy at yesterday's close, sell at this open (the setup must be known by yesterday's close).
    LongOvernight,
}

#[derive(Clone, Debug)]
pub struct Rule {
    pub setup: Setup,
    pub trade: Trade,
}

/// Extra loss beyond the stop: penny stocks jump through stops.
const STOP_SLIP: f64 = 0.03;
/// Round-trip cost: two cents of spread at entry and exit, plus 0.2% for slippage and fees.
pub fn cost(price: f64) -> f64 {
    0.02 / price + 0.002
}

impl Rule {
    pub fn name(&self) -> String {
        let setup = match self.setup {
            Setup::GapUp(g) => format!("gap up {:.0}%+", g * 100.0),
            Setup::GapDown(g) => format!("gap down {:.0}%+", g * 100.0),
            Setup::PrevUp(g) => format!("up {:.0}%+ yesterday", g * 100.0),
            Setup::PrevDown(g) => format!("down {:.0}%+ yesterday", g * 100.0),
        };
        let trade = match self.trade {
            Trade::LongDay { stop: None } => "buy open, sell close".to_string(),
            Trade::LongDay { stop: Some(s) } => format!("buy open, sell close, {:.0}% stop", s * 100.0),
            Trade::ShortDay { stop: None } => "short open, cover close".to_string(),
            Trade::ShortDay { stop: Some(s) } => format!("short open, cover close, {:.0}% stop", s * 100.0),
            Trade::LongOvernight => "buy yesterday's close, sell open".to_string(),
        };
        format!("{setup}: {trade}")
    }

    pub fn matches(&self, d: &Day) -> bool {
        match self.setup {
            Setup::GapUp(g) => d.gap() >= g,
            Setup::GapDown(g) => d.gap() <= -g,
            Setup::PrevUp(g) => d.prev_ret >= g,
            Setup::PrevDown(g) => d.prev_ret <= -g,
        }
    }

    /// How strongly the day matches, for picking the top few each day.
    pub fn strength(&self, d: &Day) -> f64 {
        match self.setup {
            Setup::GapUp(_) | Setup::GapDown(_) => d.gap().abs(),
            Setup::PrevUp(_) | Setup::PrevDown(_) => d.prev_ret.abs(),
        }
    }

    /// (gross return, net return) of one trade.
    pub fn trade_return(&self, d: &Day) -> (f64, f64) {
        match self.trade {
            Trade::LongDay { stop } => {
                let gross = match stop {
                    Some(s) if d.low <= d.open * (1.0 - s) => -s - STOP_SLIP,
                    _ => d.close / d.open - 1.0,
                };
                (gross, gross - cost(d.open))
            }
            Trade::ShortDay { stop } => {
                let gross = match stop {
                    Some(s) if d.high >= d.open * (1.0 + s) => -s - STOP_SLIP,
                    _ => 1.0 - d.close / d.open,
                };
                (gross, gross - cost(d.open))
            }
            Trade::LongOvernight => {
                let gross = d.gap();
                (gross, gross - cost(d.prev_close))
            }
        }
    }

    pub fn standard() -> Vec<Rule> {
        use Setup::*;
        use Trade::*;
        vec![
            Rule { setup: GapUp(0.20), trade: LongDay { stop: None } },
            Rule { setup: GapUp(0.20), trade: LongDay { stop: Some(0.10) } },
            Rule { setup: GapUp(0.20), trade: ShortDay { stop: None } },
            Rule { setup: GapUp(0.20), trade: ShortDay { stop: Some(0.20) } },
            Rule { setup: GapUp(0.50), trade: ShortDay { stop: Some(0.30) } },
            Rule { setup: PrevUp(0.30), trade: LongDay { stop: None } },
            Rule { setup: PrevUp(0.30), trade: ShortDay { stop: Some(0.20) } },
            Rule { setup: PrevUp(0.30), trade: LongOvernight },
            Rule { setup: PrevDown(0.30), trade: LongDay { stop: None } },
            Rule { setup: GapDown(0.20), trade: LongDay { stop: None } },
        ]
    }
}

pub struct Filter {
    pub max_price: f64,
    pub min_dollar_volume: f64,
    /// Positions per day, each 1/max_positions of equity.
    pub max_positions: usize,
}

pub struct Outcome {
    pub trades: Vec<(NaiveDate, f64, f64)>,
    /// Daily portfolio returns (net), one per day with at least one trade.
    pub daily: BTreeMap<NaiveDate, f64>,
}

pub fn run(rule: &Rule, days: &[Day], f: &Filter) -> Outcome {
    let mut by_day: BTreeMap<NaiveDate, Vec<&Day>> = BTreeMap::new();
    for d in days {
        if d.prev_close <= f.max_price && d.dollar_volume >= f.min_dollar_volume && rule.matches(d) {
            by_day.entry(d.day).or_default().push(d);
        }
    }
    let mut trades = Vec::new();
    let mut daily = BTreeMap::new();
    for (day, mut list) in by_day {
        list.sort_by(|a, b| rule.strength(b).total_cmp(&rule.strength(a)));
        let mut sum = 0.0;
        for d in list.iter().take(f.max_positions) {
            let (g, n) = rule.trade_return(d);
            trades.push((day, g, n));
            sum += n.max(-1.0);
        }
        daily.insert(day, sum / f.max_positions as f64);
    }
    Outcome { trades, daily }
}

fn mean(x: &[f64]) -> f64 {
    if x.is_empty() { f64::NAN } else { x.iter().sum::<f64>() / x.len() as f64 }
}

fn median(x: &[f64]) -> f64 {
    let mut v = x.to_vec();
    v.sort_by(f64::total_cmp);
    if v.is_empty() { f64::NAN } else { v[v.len() / 2] }
}

pub fn report(days: &[Day], f: &Filter, sessions: &[NaiveDate]) -> Result<String> {
    let mut s = String::new();
    let (first, last) = (sessions[0], *sessions.last().unwrap());
    let years = (last - first).num_days() as f64 / 365.25;
    writeln!(
        s,
        "{first} .. {last}: stocks under ${:.0} with 20-day average dollar volume >= ${:.0}k, top {} per day, each 1/{} of the account.",
        f.max_price,
        f.min_dollar_volume / 1e3,
        f.max_positions,
        f.max_positions
    )?;
    writeln!(s, "Cost per round trip: 2 cents of spread + 0.2% (2.2% at $1, 0.9% at $3). Stops lose an extra {:.0}%.\n", STOP_SLIP * 100.0)?;
    writeln!(
        s,
        "{:<58} {:>6} {:>7} {:>7} {:>7} {:>7} {:>8} {:>9} {:>8}",
        "rule", "trades", "win %", "gross", "net", "median", "net w/o", "account", "max dd"
    )?;
    writeln!(s, "{:<58} {:>6} {:>7} {:>7} {:>7} {:>7} {:>8} {:>9} {:>8}", "", "", "(net)", "avg", "avg", "net", "top 1%", "per year", "")?;
    let mut yearly_rows = Vec::new();
    for rule in Rule::standard() {
        let o = run(&rule, days, f);
        let gross: Vec<f64> = o.trades.iter().map(|t| t.1).collect();
        let net: Vec<f64> = o.trades.iter().map(|t| t.2).collect();
        let mut sorted = net.clone();
        sorted.sort_by(f64::total_cmp);
        let trimmed = &sorted[..sorted.len() - sorted.len() / 100];
        let (mut eq, mut peak, mut dd) = (1.0f64, 1.0f64, 0.0f64);
        let mut by_year: BTreeMap<i32, f64> = BTreeMap::new();
        for (day, r) in &o.daily {
            eq *= 1.0 + r;
            peak = peak.max(eq);
            dd = dd.max(1.0 - eq / peak);
            *by_year.entry(day.year()).or_insert(1.0) *= 1.0 + r;
        }
        let cagr = eq.max(0.0).powf(1.0 / years) - 1.0;
        writeln!(
            s,
            "{:<58} {:>6} {:>6.0}% {:>+6.1}% {:>+6.1}% {:>+6.1}% {:>+7.1}% {:>+8.0}% {:>7.0}%",
            rule.name(),
            net.len(),
            net.iter().filter(|x| **x > 0.0).count() as f64 / net.len().max(1) as f64 * 100.0,
            mean(&gross) * 100.0,
            mean(&net) * 100.0,
            median(&net) * 100.0,
            mean(trimmed) * 100.0,
            cagr * 100.0,
            dd * 100.0
        )?;
        yearly_rows.push((rule.name(), by_year));
    }
    writeln!(s, "\nAccount return by year:")?;
    let all_years: Vec<i32> = (first.year()..=last.year()).collect();
    write!(s, "{:<58}", "rule")?;
    for y in &all_years {
        write!(s, " {y:>8}")?;
    }
    writeln!(s)?;
    for (name, by_year) in yearly_rows {
        write!(s, "{name:<58}")?;
        for y in &all_years {
            match by_year.get(y) {
                Some(g) => write!(s, " {:>+7.0}%", (g - 1.0) * 100.0)?,
                None => write!(s, " {:>8}", "-")?,
            }
        }
        writeln!(s)?;
    }
    Ok(s)
}

/// Trading days present in the table (any symbol), for the report's date range.
pub fn sessions(days: &[Day]) -> Vec<NaiveDate> {
    let mut v: Vec<NaiveDate> = days.iter().map(|d| d.day).collect();
    v.dedup();
    v
}

pub fn default_from() -> NaiveDate {
    chrono::Utc::now().date_naive() - Duration::days(365 * 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(open: f64, high: f64, low: f64, close: f64) -> Day {
        Day {
            day: NaiveDate::from_ymd_opt(2024, 1, 2).unwrap(),
            symbol: "X".into(),
            prev_close: 1.0,
            prev_ret: 0.0,
            dollar_volume: 1e6,
            open,
            high,
            low,
            close,
        }
    }

    #[test]
    fn short_stop_is_taken_before_the_close() {
        let r = Rule { setup: Setup::GapUp(0.2), trade: Trade::ShortDay { stop: Some(0.2) } };
        let d = day(2.0, 2.5, 1.0, 1.0); // squeezed to +25% before collapsing
        let (g, n) = r.trade_return(&d);
        assert!((g + 0.23).abs() < 1e-12);
        assert!((n - (g - cost(2.0))).abs() < 1e-12);
        let calm = day(2.0, 2.1, 1.0, 1.0);
        assert!((r.trade_return(&calm).0 - 0.5).abs() < 1e-12);
    }

    #[test]
    fn overnight_trade_earns_the_gap() {
        let r = Rule { setup: Setup::PrevUp(0.3), trade: Trade::LongOvernight };
        assert!((r.trade_return(&day(1.2, 1.3, 1.1, 1.25)).0 - 0.2).abs() < 1e-12);
    }
}

/// Minute-level test of the intraday gap fade on penny stocks.
pub mod fade {
    use std::collections::{BTreeMap, BTreeSet, HashMap};

    use anyhow::Result;
    use chrono::{Duration, NaiveDate};

    use super::Day;
    use crate::backtest::MarketData;
    use crate::broker::alpaca::AlpacaClient;
    use crate::history::DaySummary;
    use crate::models::{et_at, session_close, session_open};
    use crate::store::{DayTable, Store};

    /// The biggest gappers each day: (day, symbols by gap size, largest first).
    pub fn gappers(days: &[Day], min_gap: f64, max_price: f64, min_dollar_volume: f64, per_day: usize) -> BTreeMap<NaiveDate, Vec<String>> {
        let mut by_day: BTreeMap<NaiveDate, Vec<&Day>> = BTreeMap::new();
        for d in days {
            if d.gap() >= min_gap && d.prev_close <= max_price && d.dollar_volume >= min_dollar_volume {
                by_day.entry(d.day).or_default().push(d);
            }
        }
        by_day
            .into_iter()
            .map(|(day, mut v)| {
                v.sort_by(|a, b| b.gap().total_cmp(&a.gap()));
                (day, v.into_iter().take(per_day).map(|d| d.symbol.clone()).collect())
            })
            .collect()
    }

    /// Download split-adjusted minute bars for each gapper on its gap day (resumable).
    pub fn fetch_minutes(store: &mut Store, client: &AlpacaClient, picks: &BTreeMap<NaiveDate, Vec<String>>, say: &dyn Fn(String)) -> Result<()> {
        let todo: Vec<(&NaiveDate, &Vec<String>)> =
            picks.iter().filter(|(d, _)| store.meta_get(&format!("gap_minutes {d}")).ok().flatten().is_none()).collect();
        say(format!("minute bars: {} of {} gap days to download", todo.len(), picks.len()));
        for (k, (day, syms)) in todo.iter().enumerate() {
            let map = client.bars_adjusted(
                syms,
                "1Min",
                et_at(**day, session_open()).to_utc(),
                et_at(**day, session_close()).to_utc(),
                "sip",
                "split",
            )?;
            for (sym, bars) in map {
                store.insert_gap_minutes(&sym, &bars)?;
            }
            store.meta_set(&format!("gap_minutes {day}"), "1")?;
            if k % 100 == 99 {
                say(format!("  {}/{} days", k + 1, todo.len()));
            }
        }
        Ok(())
    }

    /// Minute bars for the gap days plus each stock's daily history (split-adjusted).
    pub fn load_market(store: &Store, picks: &BTreeMap<NaiveDate, Vec<String>>) -> Result<MarketData> {
        let symbols: BTreeSet<&String> = picks.values().flatten().collect();
        let mut wanted: HashMap<&String, BTreeSet<NaiveDate>> = HashMap::new();
        for (d, syms) in picks {
            for s in syms {
                wanted.entry(s).or_default().insert(*d);
            }
        }
        let mut bars = BTreeMap::new();
        for s in &symbols {
            let days = &wanted[s];
            let list: Vec<_> = store.load_gap_minutes(s)?.into_iter().filter(|b| days.contains(&b.day())).collect();
            if !list.is_empty() {
                bars.insert((*s).clone(), list);
            }
        }
        let mut md = MarketData::new(bars, vec![], vec![]);
        for s in symbols {
            let first = wanted[s].iter().next().copied().unwrap_or_default() - Duration::days(45);
            let hist: Vec<DaySummary> = store
                .load_day_bars(DayTable::SplitAdj, s)?
                .into_iter()
                .filter(|(d, _)| *d >= first)
                .map(|(day, b)| DaySummary { day, open: b.open, high: b.high, low: b.low, close: b.close, volume: b.volume, open5: None, moves: None })
                .collect();
            md.daily.insert(s.clone(), hist);
        }
        Ok(md)
    }

    /// Run `spec` on each day's gappers through the real engine and simulated broker.
    pub fn run(
        md: &MarketData,
        picks: &BTreeMap<NaiveDate, Vec<String>>,
        spec: &crate::strategy::StrategySpec,
        cfg: &crate::backtest::SimConfig,
        keep: &dyn Fn(&str) -> bool,
    ) -> Result<crate::backtest::RunResult> {
        use crate::backtest::{feed_symbols, sim_engine, simulate_day, RunResult};
        let mut engine = sim_engine(cfg, cfg.cash);
        let mut curve = Vec::new();
        for (day, syms) in picks {
            let syms: Vec<String> = syms.iter().filter(|s| keep(s) && md.has_symbol(s)).cloned().collect();
            if syms.is_empty() {
                continue;
            }
            engine.assignments = syms.iter().map(|s| (s.clone(), spec.clone())).collect();
            simulate_day(&mut engine, md, *day, &feed_symbols(md, &syms), Some(&mut curve))?;
        }
        Ok(RunResult {
            name: spec.label(),
            start_cash: cfg.cash,
            end_equity: engine.broker.equity_now(),
            trades: std::mem::take(&mut engine.broker.trades),
            curve,
            picks: BTreeMap::new(),
        })
    }

    /// Alpaca's current borrow status for each symbol: (shortable, easy_to_borrow).
    /// Today's status only; history isn't available, and delisted stocks show as not shortable.
    pub fn borrow_status(store: &Store, client: &AlpacaClient, symbols: &BTreeSet<String>) -> Result<HashMap<String, (bool, bool)>> {
        let mut out = HashMap::new();
        for s in symbols {
            let key = format!("borrow {s}");
            let cached = store.meta_get(&key)?.and_then(|v| serde_json::from_str::<(bool, bool)>(&v).ok());
            let status = match cached {
                Some(c) => c,
                None => {
                    let a = client.asset(s)?.unwrap_or_default();
                    let c = (a["shortable"] == true, a["easy_to_borrow"] == true);
                    store.meta_set(&key, &serde_json::to_string(&c)?)?;
                    c
                }
            };
            out.insert(s.clone(), status);
        }
        Ok(out)
    }
}
