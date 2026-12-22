//! Slow strategies: hold ETFs for weeks or months, judged against buy & hold SPY.
//!
//! Prices are daily bars adjusted for splits and dividends, so every return here
//! (SPY's included) counts dividends. A decision made at day i's close is traded
//! at day i+1's open: no strategy ever sees a price before it could have traded on it.
//!
//! Every rule uses its published default parameters. Nothing is tuned on this data,
//! so the whole test period is out-of-sample for the rule itself.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use anyhow::{bail, Result};
use chrono::{Datelike, NaiveDate};

use crate::broker::alpaca::AlpacaClient;
use crate::history::Ohlcv;
use crate::models::ET;
use crate::store::{DayTable, Store};

/// ETFs the slow strategies use. Inception dates all precede 2016 (Alpaca's history start).
pub const UNIVERSE: &[&str] = &[
    "SPY", "QQQ", "IWM", "EFA", "AGG", "IEF", "TLT", "GLD", "BIL", // core
    "SSO", "QLD", // 2x leveraged S&P 500 / Nasdaq-100
    "UPRO", "SPXL", // 3x leveraged S&P 500 (the manager's fund and its twin)
    "XLK", "XLF", "XLE", "XLV", "XLY", "XLP", "XLI", "XLU", "XLB", // sectors
    "VNQ", "DBC", // real estate, commodities (Faber's GTAA)
];

/// Faber (2007) "A Quantitative Approach to Tactical Asset Allocation": five asset classes.
pub const GTAA5: &[&str] = &["SPY", "EFA", "IEF", "DBC", "VNQ"];
/// A broader mix for trend + risk parity.
pub const MULTI8: &[&str] = &["SPY", "EFA", "IWM", "IEF", "TLT", "GLD", "DBC", "VNQ"];

/// Interest on borrowed money above T-bills, per year (margin loans).
pub const MARGIN_SPREAD: f64 = 0.025;
pub const CASH: &str = "BIL";
pub const BENCH: &str = "SPY";

/// Download adjusted daily bars for the universe (Alpaca SIP history starts in 2016).
pub fn fetch(store: &mut Store, client: &AlpacaClient, from: NaiveDate, to: NaiveDate) -> Result<usize> {
    let syms: Vec<String> = UNIVERSE.iter().map(|s| s.to_string()).collect();
    let start = from.and_hms_opt(0, 0, 0).unwrap().and_local_timezone(ET).unwrap().to_utc();
    // Free plan: no SIP data from the last 15 minutes.
    let end = to.and_hms_opt(23, 59, 0).unwrap().and_local_timezone(ET).unwrap().to_utc().min(chrono::Utc::now() - chrono::Duration::minutes(16));
    let map = client.bars_adjusted(&syms, "1Day", start, end, "sip", "all")?;
    let mut rows = Vec::new();
    for (sym, bars) in map {
        for b in bars {
            let o = Ohlcv { open: b.open, high: b.high, low: b.low, close: b.close, volume: b.volume };
            rows.push((sym.clone(), b.ts.date_naive(), o));
        }
    }
    store.insert_day_bars(DayTable::Adjusted, &rows)
}

/// Open and close per symbol, aligned to SPY's trading calendar. NaN = no bar.
pub struct Prices {
    pub days: Vec<NaiveDate>,
    open: HashMap<String, Vec<f64>>,
    close: HashMap<String, Vec<f64>>,
}

impl Prices {
    pub fn load(store: &Store) -> Result<Self> {
        let bench = store.load_day_bars(DayTable::Adjusted, BENCH)?;
        if bench.is_empty() {
            bail!("no adjusted daily bars: run `daytrader swing --fetch`");
        }
        let days: Vec<NaiveDate> = bench.iter().map(|(d, _)| *d).collect();
        let index: HashMap<NaiveDate, usize> = days.iter().enumerate().map(|(i, d)| (*d, i)).collect();
        let (mut open, mut close) = (HashMap::new(), HashMap::new());
        for sym in UNIVERSE {
            let mut o = vec![f64::NAN; days.len()];
            let mut c = vec![f64::NAN; days.len()];
            for (d, b) in store.load_day_bars(DayTable::Adjusted, sym)? {
                if let Some(&i) = index.get(&d) {
                    o[i] = b.open;
                    c[i] = b.close;
                }
            }
            open.insert(sym.to_string(), o);
            close.insert(sym.to_string(), c);
        }
        Ok(Self { days, open, close })
    }

    #[cfg(test)]
    pub fn from_closes(days: Vec<NaiveDate>, closes: &[(&str, Vec<f64>)]) -> Self {
        let mut open = HashMap::new();
        let mut close = HashMap::new();
        for (s, c) in closes {
            open.insert(s.to_string(), c.clone());
            close.insert(s.to_string(), c.clone());
        }
        Self { days, open, close }
    }

    pub fn close(&self, sym: &str, i: usize) -> f64 {
        self.close.get(sym).and_then(|v| v.get(i)).copied().unwrap_or(f64::NAN)
    }

    pub fn open(&self, sym: &str, i: usize) -> f64 {
        self.open.get(sym).and_then(|v| v.get(i)).copied().unwrap_or(f64::NAN)
    }

    /// Return from `back` days before i to i, both closes; NaN if either is missing.
    pub fn ret(&self, sym: &str, i: usize, back: usize) -> f64 {
        if i < back {
            return f64::NAN;
        }
        self.close(sym, i) / self.close(sym, i - back) - 1.0
    }

    /// Simple moving average of closes ending at i (inclusive).
    pub fn sma(&self, sym: &str, i: usize, n: usize) -> f64 {
        if i + 1 < n {
            return f64::NAN;
        }
        (i + 1 - n..=i).map(|j| self.close(sym, j)).sum::<f64>() / n as f64
    }

    /// True on the last trading day of a calendar month.
    pub fn month_end(&self, i: usize) -> bool {
        match self.days.get(i + 1) {
            Some(next) => next.month() != self.days[i].month(),
            None => true,
        }
    }
}

pub type Weights = BTreeMap<String, f64>;

fn all_in(sym: &str) -> Weights {
    BTreeMap::from([(sym.to_string(), 1.0)])
}

/// A slow strategy: at day i's close, optionally name new target weights.
#[derive(Clone, Debug)]
pub enum Rule {
    /// Hold one ETF forever.
    BuyHold { asset: &'static str },
    /// Hold `asset` while `signal` closes above its `sma`-day average, else cash.
    /// `monthly`: check only on the last trading day of each month (Faber 2007).
    Trend { asset: &'static str, signal: &'static str, sma: usize, monthly: bool },
    /// Antonacci's dual momentum (GEM): monthly, if SPY's 12-month return beats
    /// T-bills hold the stronger of SPY and EFA, otherwise bonds (AGG).
    DualMomentum { lookback: usize },
    /// Monthly: hold the `top` sector ETFs by 12-month return skipping the last month,
    /// equal weight; cash while SPY is below its 200-day average.
    SectorMomentum { top: usize, trend_filter: bool },
    /// Moreira & Muir (2017) volatility management: monthly, hold SPY exposure of
    /// target_vol / (SPY's realized volatility over `lookback` days), capped at `max_exposure`.
    /// Exposure above 1x uses SSO (2x), below 1x the rest sits in cash.
    /// `trend`: cash while SPY is below its 200-day average.
    VolTarget { target_vol: f64, lookback: usize, max_exposure: f64, trend: bool },
    /// Monthly: each asset gets an equal share while it closes above its `sma`-day average,
    /// otherwise its share sits in T-bills (Faber's GTAA). `leverage` > 1 borrows on margin.
    Gtaa { assets: &'static [&'static str], sma: usize, leverage: f64 },
    /// Monthly: assets above their 200-day average, weighted by 1/volatility (risk parity),
    /// then scaled so the portfolio's recent volatility hits `target_vol`, at most `max_lev`.
    TrendParity { assets: &'static [&'static str], target_vol: f64, max_lev: f64 },
}

/// A mix of SPY, SSO (2x) and cash with `exposure` times SPY's daily moves.
fn spy_exposure(exposure: f64) -> Weights {
    let e = exposure.clamp(0.0, 2.0);
    let mut w = BTreeMap::new();
    if e <= 1.0 {
        w.insert("SPY".to_string(), e);
        if e < 1.0 {
            w.insert(CASH.to_string(), 1.0 - e);
        }
    } else {
        w.insert("SSO".to_string(), e - 1.0);
        if e < 2.0 {
            w.insert("SPY".to_string(), 2.0 - e);
        }
    }
    w
}

impl Rule {
    pub fn name(&self) -> String {
        match self {
            Rule::BuyHold { asset } => format!("buy & hold {asset}"),
            Rule::Trend { asset, signal, sma, monthly } => {
                let when = if *monthly { "month-end" } else { "daily" };
                if asset == signal {
                    format!("{asset} > {sma}d avg ({when}), else cash")
                } else {
                    format!("{asset} while {signal} > {sma}d avg ({when})")
                }
            }
            Rule::DualMomentum { lookback } => format!("dual momentum SPY/EFA/AGG ({lookback}d)"),
            Rule::VolTarget { target_vol, max_exposure, trend, .. } => format!(
                "SPY vol target {:.0}% (max {max_exposure}x){}",
                target_vol * 100.0,
                if *trend { " + trend" } else { "" }
            ),
            Rule::Gtaa { assets, sma, leverage } => format!("GTAA {} assets, {sma}d trend, {leverage}x", assets.len()),
            Rule::TrendParity { assets, target_vol, max_lev } => {
                format!("trend + risk parity {} assets, {:.0}% vol (max {max_lev}x)", assets.len(), target_vol * 100.0)
            }
            Rule::SectorMomentum { top, trend_filter } => {
                format!("top {top} sectors by 12-1m momentum{}", if *trend_filter { " + SPY trend" } else { "" })
            }
        }
    }

    /// Days of history the rule needs before its first decision.
    pub fn warmup(&self) -> usize {
        match self {
            Rule::BuyHold { .. } => 0,
            Rule::Trend { sma, .. } => *sma,
            Rule::DualMomentum { lookback } => *lookback,
            Rule::SectorMomentum { .. } => 252,
            Rule::VolTarget { lookback, trend, .. } => if *trend { 200.max(*lookback) } else { *lookback },
            Rule::Gtaa { sma, .. } => *sma,
            Rule::TrendParity { .. } => 200,
        }
    }

    pub fn target(&self, p: &Prices, i: usize) -> Option<Weights> {
        match self {
            Rule::BuyHold { asset } => Some(all_in(asset)),
            Rule::Trend { asset, signal, sma, monthly } => {
                if *monthly && !p.month_end(i) {
                    return None;
                }
                let avg = p.sma(signal, i, *sma);
                if avg.is_nan() {
                    return None;
                }
                Some(all_in(if p.close(signal, i) > avg { asset } else { CASH }))
            }
            Rule::DualMomentum { lookback } => {
                if !p.month_end(i) {
                    return None;
                }
                let (spy, efa, bil) = (p.ret("SPY", i, *lookback), p.ret("EFA", i, *lookback), p.ret(CASH, i, *lookback));
                if spy.is_nan() || bil.is_nan() {
                    return None;
                }
                Some(all_in(if spy > bil { if efa > spy { "EFA" } else { "SPY" } } else { "AGG" }))
            }
            Rule::VolTarget { target_vol, lookback, max_exposure, trend } => {
                if !p.month_end(i) || i < *lookback {
                    return None;
                }
                if *trend && p.close(BENCH, i) <= p.sma(BENCH, i, 200) {
                    return Some(all_in(CASH));
                }
                let r: Vec<f64> = (i + 1 - lookback..=i).map(|j| p.close(BENCH, j) / p.close(BENCH, j - 1) - 1.0).collect();
                let m = r.iter().sum::<f64>() / r.len() as f64;
                let vol = (r.iter().map(|x| (x - m).powi(2)).sum::<f64>() / r.len() as f64).sqrt() * 252f64.sqrt();
                if !vol.is_finite() || vol <= 0.0 {
                    return None;
                }
                // Round to 10% steps so small wiggles don't trigger trades.
                let e = ((target_vol / vol).min(*max_exposure) * 10.0).round() / 10.0;
                Some(spy_exposure(e))
            }
            Rule::Gtaa { assets, sma, leverage } => {
                if !p.month_end(i) {
                    return None;
                }
                let mut w = Weights::new();
                let share = leverage / assets.len() as f64;
                let mut idle = 0.0;
                for a in *assets {
                    let avg = p.sma(a, i, *sma);
                    if avg.is_finite() && p.close(a, i) > avg {
                        w.insert(a.to_string(), share);
                    } else {
                        idle += share;
                    }
                }
                // Unused shares go to T-bills, but never borrow to hold T-bills.
                let invested: f64 = w.values().sum();
                let bills = idle.min((1.0 - invested).max(0.0));
                if bills > 0.0 {
                    w.insert(CASH.to_string(), bills);
                }
                Some(w)
            }
            Rule::TrendParity { assets, target_vol, max_lev } => {
                if !p.month_end(i) || i < 200 {
                    return None;
                }
                let n = 63;
                let rets = |a: &str| -> Vec<f64> { (i + 1 - n..=i).map(|j| p.close(a, j) / p.close(a, j - 1) - 1.0).collect() };
                let sd = |r: &[f64]| {
                    let m = r.iter().sum::<f64>() / r.len() as f64;
                    (r.iter().map(|x| (x - m).powi(2)).sum::<f64>() / r.len() as f64).sqrt() * 252f64.sqrt()
                };
                let up: Vec<(&str, Vec<f64>)> = assets
                    .iter()
                    .filter(|a| p.close(a, i) > p.sma(a, i, 200))
                    .map(|a| (*a, rets(a)))
                    .filter(|(_, r)| r.iter().all(|x| x.is_finite()) && sd(r) > 0.0)
                    .collect();
                if up.is_empty() {
                    return Some(all_in(CASH));
                }
                let inv: Vec<f64> = up.iter().map(|(_, r)| 1.0 / sd(r)).collect();
                let total: f64 = inv.iter().sum();
                let base: Vec<f64> = inv.iter().map(|x| x / total).collect();
                // Volatility of the combined portfolio, correlations included.
                let port: Vec<f64> = (0..n).map(|k| up.iter().zip(&base).map(|((_, r), w)| r[k] * w).sum()).collect();
                let scale = (target_vol / sd(&port)).min(*max_lev);
                let scale = (scale * 10.0).round() / 10.0; // 10% steps: fewer small trades
                let mut w: Weights = up.iter().zip(&base).map(|((a, _), b)| (a.to_string(), b * scale)).collect();
                if scale < 1.0 {
                    w.insert(CASH.to_string(), 1.0 - scale);
                }
                Some(w)
            }
            Rule::SectorMomentum { top, trend_filter } => {
                if !p.month_end(i) || i < 252 {
                    return None;
                }
                if *trend_filter && p.close(BENCH, i) <= p.sma(BENCH, i, 200) {
                    return Some(all_in(CASH));
                }
                let mut ranked: Vec<(&str, f64)> = UNIVERSE
                    .iter()
                    .filter(|s| s.starts_with("XL"))
                    .map(|s| (*s, p.close(s, i - 21) / p.close(s, i - 252) - 1.0))
                    .filter(|(_, r)| r.is_finite())
                    .collect();
                ranked.sort_by(|a, b| b.1.total_cmp(&a.1));
                let picks: Vec<&str> = ranked.iter().take(*top).map(|(s, _)| *s).collect();
                if picks.is_empty() {
                    return None;
                }
                let w = 1.0 / picks.len() as f64;
                Some(picks.iter().map(|s| (s.to_string(), w)).collect())
            }
        }
    }

    /// The rules compared in the report: published defaults only.
    pub fn standard() -> Vec<Rule> {
        vec![
            Rule::BuyHold { asset: "SPY" },
            Rule::BuyHold { asset: "QQQ" },
            Rule::Trend { asset: "SPY", signal: "SPY", sma: 200, monthly: true },
            Rule::Trend { asset: "SPY", signal: "SPY", sma: 200, monthly: false },
            Rule::Trend { asset: "SSO", signal: "SPY", sma: 200, monthly: false },
            Rule::Trend { asset: "UPRO", signal: "SPY", sma: 200, monthly: false },
            Rule::Trend { asset: "QLD", signal: "QQQ", sma: 200, monthly: false },
            Rule::DualMomentum { lookback: 252 },
            Rule::SectorMomentum { top: 3, trend_filter: false },
            Rule::SectorMomentum { top: 3, trend_filter: true },
            Rule::VolTarget { target_vol: 0.16, lookback: 21, max_exposure: 1.0, trend: false },
            Rule::VolTarget { target_vol: 0.16, lookback: 21, max_exposure: 1.5, trend: false },
            Rule::VolTarget { target_vol: 0.16, lookback: 21, max_exposure: 2.0, trend: false },
            Rule::VolTarget { target_vol: 0.16, lookback: 21, max_exposure: 1.5, trend: true },
            Rule::Gtaa { assets: GTAA5, sma: 200, leverage: 1.0 },
            Rule::Gtaa { assets: GTAA5, sma: 200, leverage: 2.0 },
            Rule::Gtaa { assets: MULTI8, sma: 200, leverage: 1.0 },
            Rule::TrendParity { assets: MULTI8, target_vol: 0.10, max_lev: 2.0 },
            Rule::TrendParity { assets: MULTI8, target_vol: 0.15, max_lev: 2.0 },
            Rule::TrendParity { assets: MULTI8, target_vol: 0.18, max_lev: 3.0 },
        ]
    }
}

pub struct SimCost {
    /// Cost per dollar traded (spread + slippage), in basis points.
    pub bps: f64,
}

pub struct SwingResult {
    pub name: String,
    pub days: Vec<NaiveDate>,
    pub equity: Vec<f64>,
    pub trades: usize,
    /// Fraction of days holding something other than cash.
    pub invested: f64,
}

/// Simulate `rule` over days[start..=end]. The first trade is at days[start]'s open,
/// decided at the previous close.
pub fn simulate(rule: &Rule, p: &Prices, start: usize, end: usize, cost: &SimCost) -> SwingResult {
    assert!(start >= 1 && start >= rule.warmup() && end < p.days.len());
    let mut cash = 1.0;
    let mut shares: BTreeMap<String, f64> = BTreeMap::new();
    let mut pending = rule.target(p, start - 1);
    let mut current: Option<Weights> = None;
    let (mut equity, mut trades, mut invested_days) = (Vec::new(), 0, 0);
    for i in start..=end {
        if let Some(target) = pending.take()
            && current.as_ref() != Some(&target)
            && target.keys().all(|s| p.open(s, i).is_finite())
        {
            // Sell everything not in the target (or over it), then buy, all at today's open.
            let value_at_open: f64 = cash + shares.iter().map(|(s, q)| q * p.open(s, i)).sum::<f64>();
            let mut new_shares = BTreeMap::new();
            let mut turnover = 0.0;
            for s in shares.keys().chain(target.keys()) {
                let px = p.open(s, i);
                let want = target.get(s).copied().unwrap_or(0.0) * value_at_open / px;
                let have = shares.get(s).copied().unwrap_or(0.0);
                if !new_shares.contains_key(s) {
                    turnover += (want - have).abs() * px;
                    if want > 0.0 {
                        new_shares.insert(s.clone(), want);
                    }
                }
            }
            let fee = turnover * cost.bps / 1e4;
            // Pay the fee out of the trade, so a fully invested account doesn't borrow for it.
            let keep = (value_at_open - fee) / value_at_open;
            new_shares.values_mut().for_each(|q| *q *= keep);
            cash = value_at_open - new_shares.iter().map(|(s, q)| q * p.open(s, i)).sum::<f64>() - fee;
            shares = new_shares;
            current = Some(target);
            trades += 1;
        }
        if cash < 0.0 && i > 0 {
            // Margin interest on borrowed money: T-bill return plus a spread.
            let bill = p.close(CASH, i) / p.close(CASH, i - 1) - 1.0;
            let rate = if bill.is_finite() { bill } else { 0.0 } + MARGIN_SPREAD / 252.0;
            cash *= 1.0 + rate;
        }
        let eq = cash + shares.iter().map(|(s, q)| q * p.close(s, i)).sum::<f64>();
        equity.push(eq);
        if shares.keys().any(|s| s != CASH) {
            invested_days += 1;
        }
        if i < end
            && let Some(t) = rule.target(p, i)
        {
            pending = Some(t);
        }
    }
    let n = end + 1 - start;
    SwingResult {
        name: rule.name(),
        days: p.days[start..=end].to_vec(),
        equity,
        trades,
        invested: invested_days as f64 / n as f64,
    }
}

impl SwingResult {
    pub fn total_return(&self) -> f64 {
        self.equity.last().copied().unwrap_or(1.0) - 1.0
    }

    pub fn cagr(&self) -> f64 {
        let years = (*self.days.last().unwrap() - self.days[0]).num_days() as f64 / 365.25;
        (1.0 + self.total_return()).powf(1.0 / years.max(1e-9)) - 1.0
    }

    fn daily_returns(&self) -> Vec<f64> {
        let mut prev = 1.0;
        self.equity
            .iter()
            .map(|e| {
                let r = e / prev - 1.0;
                prev = *e;
                r
            })
            .collect()
    }

    pub fn volatility(&self) -> f64 {
        let r = self.daily_returns();
        let m = r.iter().sum::<f64>() / r.len() as f64;
        (r.iter().map(|x| (x - m).powi(2)).sum::<f64>() / r.len() as f64).sqrt() * 252f64.sqrt()
    }

    /// Annualized Sharpe ratio of excess returns over `cash` (daily, T-bill ETF returns).
    pub fn sharpe(&self, cash: &[f64]) -> f64 {
        let r: Vec<f64> = self.daily_returns().iter().zip(cash).map(|(a, b)| a - b).collect();
        let m = r.iter().sum::<f64>() / r.len() as f64;
        let sd = (r.iter().map(|x| (x - m).powi(2)).sum::<f64>() / r.len() as f64).sqrt();
        if sd == 0.0 { 0.0 } else { m / sd * 252f64.sqrt() }
    }

    pub fn max_drawdown(&self) -> f64 {
        let (mut peak, mut dd) = (1.0f64, 0.0f64);
        for e in &self.equity {
            peak = peak.max(*e);
            dd = dd.max(1.0 - e / peak);
        }
        dd
    }

    /// Return per calendar year (partial first/last years included).
    pub fn yearly(&self) -> BTreeMap<i32, f64> {
        let mut out = BTreeMap::new();
        let mut start_eq = 1.0;
        for (k, d) in self.days.iter().enumerate() {
            let last_of_year = self.days.get(k + 1).is_none_or(|n| n.year() != d.year());
            if last_of_year {
                out.insert(d.year(), self.equity[k] / start_eq - 1.0);
                start_eq = self.equity[k];
            }
        }
        out
    }
}

/// Run every standard rule over [from, to] and format the comparison with SPY.
pub fn report(p: &Prices, from: NaiveDate, to: NaiveDate, cost: &SimCost) -> Result<String> {
    let rules = Rule::standard();
    let warm = rules.iter().map(Rule::warmup).max().unwrap_or(0) + 1;
    let first = p.days.iter().position(|d| *d >= from).unwrap_or(0).max(warm);
    let Some(last) = p.days.iter().rposition(|d| *d <= to) else { bail!("no data before {to}") };
    if first >= last {
        bail!("not enough history: need {warm} trading days before the test starts");
    }
    let bil: Vec<f64> = (first..=last).map(|i| p.close(CASH, i) / p.close(CASH, i - 1) - 1.0).collect();
    let results: Vec<SwingResult> = rules.iter().map(|r| simulate(r, p, first, last, cost)).collect();
    let bench = &results[0];
    let bench_years = bench.yearly();

    let mut s = String::new();
    writeln!(s, "{} .. {} ({} trading days), dividends included, cost {} bps per $ traded", p.days[first], p.days[last], last + 1 - first, cost.bps)?;
    writeln!(s, "Each rule uses published defaults; nothing was tuned on this data.\n")?;
    writeln!(s, "{:<44} {:>8} {:>7} {:>7} {:>7} {:>7} {:>6} {:>8} {:>9}", "rule", "total", "CAGR", "vol", "Sharpe", "max dd", "trades", "invested", "yrs > SPY")?;
    for r in &results {
        let beat = r.yearly().iter().filter(|(y, v)| bench_years.get(y).is_some_and(|b| *v > b)).count();
        writeln!(
            s,
            "{:<44} {:>+7.1}% {:>+6.1}% {:>6.1}% {:>7.2} {:>6.1}% {:>6} {:>7.0}% {:>5}/{}",
            r.name,
            r.total_return() * 100.0,
            r.cagr() * 100.0,
            r.volatility() * 100.0,
            r.sharpe(&bil),
            r.max_drawdown() * 100.0,
            r.trades,
            r.invested * 100.0,
            beat,
            bench_years.len()
        )?;
    }
    writeln!(s, "\nReturn by calendar year:")?;
    write!(s, "{:<44}", "rule")?;
    for y in bench_years.keys() {
        write!(s, " {y:>7}")?;
    }
    writeln!(s)?;
    for r in &results {
        write!(s, "{:<44}", r.name)?;
        for v in r.yearly().values() {
            write!(s, " {:>+6.1}%", v * 100.0)?;
        }
        writeln!(s)?;
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn days(n: usize) -> Vec<NaiveDate> {
        let d0 = NaiveDate::from_ymd_opt(2020, 1, 1).unwrap();
        (0..n).map(|i| d0 + chrono::Duration::days(i as i64)).collect()
    }

    #[test]
    fn buy_hold_tracks_price_and_trades_next_open() {
        let p = Prices::from_closes(days(5), &[("SPY", vec![100.0, 100.0, 110.0, 121.0, 110.0])]);
        let r = simulate(&Rule::BuyHold { asset: "SPY" }, &p, 1, 4, &SimCost { bps: 0.0 });
        assert_eq!(r.trades, 1);
        assert!((r.total_return() - 0.10).abs() < 1e-12); // bought at 100, ends at 110
        assert!((r.max_drawdown() - (1.0 - 110.0 / 121.0)).abs() < 1e-12);
    }

    #[test]
    fn trend_goes_to_cash_below_average_without_lookahead() {
        // SPY rises then collapses; BIL flat. 3-day average, checked daily.
        let spy = vec![10.0, 11.0, 12.0, 13.0, 6.0, 5.0, 4.0];
        let p = Prices::from_closes(days(7), &[("SPY", spy), ("BIL", vec![1.0; 7])]);
        let rule = Rule::Trend { asset: "SPY", signal: "SPY", sma: 3, monthly: false };
        let r = simulate(&rule, &p, 3, 6, &SimCost { bps: 0.0 });
        // Day 3: bought at 13 (decided at day 2's close 12 > 11). Day 4: price 6 is
        // only known at the close, so the loss to 6 is taken; switch to cash at day 5's open.
        assert!((r.equity[1] - 6.0 / 13.0).abs() < 1e-12);
        assert!((r.equity[3] - r.equity[2]).abs() < 1e-12, "in cash after the switch");
        assert_eq!(r.trades, 2);
    }

    #[test]
    fn exposure_mix_matches_target() {
        for e in [0.0, 0.4, 1.0, 1.3, 2.0] {
            let w = spy_exposure(e);
            let total: f64 = w.values().sum();
            let lev = w.get("SPY").unwrap_or(&0.0) + 2.0 * w.get("SSO").unwrap_or(&0.0);
            assert!((total - 1.0).abs() < 1e-12 && (lev - e).abs() < 1e-12, "{e}: {w:?}");
        }
    }

    #[test]
    fn costs_reduce_equity() {
        let p = Prices::from_closes(days(3), &[("SPY", vec![100.0; 3])]);
        let r = simulate(&Rule::BuyHold { asset: "SPY" }, &p, 1, 2, &SimCost { bps: 10.0 });
        assert!((r.total_return() + 0.001).abs() < 1e-12);
    }
}

/// Long-history leverage study on Ken French's daily US market returns (1926 onward,
/// dividends included). Simulates a fund that resets to `lev` times the market every day,
/// as leveraged ETFs do, paying T-bills + a spread on borrowed money plus a yearly fee.
pub mod leverage {
    use std::fmt::Write as _;
    use std::path::Path;

    use anyhow::{Context, Result};
    use chrono::{Datelike, NaiveDate};

    /// Borrowing cost above T-bills on the leveraged part, per year.
    const BORROW_SPREAD: f64 = 0.005;
    /// Fund expense per year: an index fund at 1x, a leveraged ETF above 1x.
    fn fee(lev: f64) -> f64 {
        if lev > 1.0 { 0.009 } else { 0.0009 }
    }
    /// Cost of a trend-filter switch, per dollar of exposure.
    const SWITCH_COST: f64 = 0.0005;

    pub struct Day {
        pub date: NaiveDate,
        pub market: f64,
        pub rf: f64,
    }

    /// Parse F-F_Research_Data_Factors_daily.csv (percent returns: Mkt-RF, SMB, HML, RF).
    pub fn load(path: &Path) -> Result<Vec<Day>> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let mut out = Vec::new();
        for line in text.lines() {
            let f: Vec<&str> = line.split(',').map(str::trim).collect();
            if f.len() < 5 || f[0].len() != 8 {
                continue;
            }
            let (Ok(date), Ok(mrf), Ok(rf)) = (NaiveDate::parse_from_str(f[0], "%Y%m%d"), f[1].parse::<f64>(), f[4].parse::<f64>()) else {
                continue;
            };
            out.push(Day { date, market: (mrf + rf) / 100.0, rf: rf / 100.0 });
        }
        Ok(out)
    }

    /// Daily returns of `lev` times the market, optionally only while the market's
    /// total-return index is above its 200-day average (signal at the close, applied next day).
    pub fn returns(days: &[Day], lev: f64, trend: bool) -> Vec<f64> {
        let mut index = Vec::with_capacity(days.len());
        let mut level = 1.0;
        let mut out = Vec::with_capacity(days.len());
        let mut was_in = true;
        for (i, d) in days.iter().enumerate() {
            let want_in = !trend || i < 200 || {
                let avg = index[i - 200..i].iter().sum::<f64>() / 200.0;
                index[i - 1] > avg
            };
            let mut r = if want_in {
                lev * d.market - (lev - 1.0) * (d.rf + BORROW_SPREAD / 252.0) - fee(lev) / 252.0
            } else {
                d.rf
            };
            if want_in != was_in {
                r -= SWITCH_COST * lev;
            }
            was_in = want_in;
            r = r.max(-1.0);
            out.push(r);
            level *= 1.0 + d.market;
            index.push(level);
        }
        out
    }

    struct Stats {
        cagr: f64,
        max_dd: f64,
        worst_year: (i32, f64),
        underwater_years: f64,
    }

    fn stats(days: &[Day], r: &[f64]) -> Stats {
        let (mut eq, mut peak, mut dd) = (1.0f64, 1.0f64, 0.0f64);
        let (mut peak_day, mut longest) = (days[0].date, 0i64);
        let mut year_start = 1.0;
        let mut worst = (days[0].date.year(), f64::INFINITY);
        for (k, (d, x)) in days.iter().zip(r).enumerate() {
            eq *= 1.0 + x;
            if eq >= peak {
                peak = eq;
                peak_day = d.date;
            } else {
                longest = longest.max((d.date - peak_day).num_days());
            }
            dd = dd.max(1.0 - eq / peak);
            if days.get(k + 1).is_none_or(|n| n.date.year() != d.date.year()) {
                let y = eq / year_start - 1.0;
                if y < worst.1 {
                    worst = (d.date.year(), y);
                }
                year_start = eq;
            }
        }
        let years = (days.last().unwrap().date - days[0].date).num_days() as f64 / 365.25;
        Stats { cagr: eq.max(0.0).powf(1.0 / years) - 1.0, max_dd: dd, worst_year: worst, underwater_years: longest as f64 / 365.25 }
    }

    /// Share of rolling `years`-year windows (stepped monthly) in which `r` beat `bench`.
    fn rolling_beat(days: &[Day], r: &[f64], bench: &[f64], years: i32) -> f64 {
        let mut log_r = vec![0.0];
        let mut log_b = vec![0.0];
        for (a, b) in r.iter().zip(bench) {
            log_r.push(log_r.last().unwrap() + (1.0 + a).max(1e-12).ln());
            log_b.push(log_b.last().unwrap() + (1.0 + b).ln());
        }
        let (mut wins, mut total) = (0, 0);
        let mut j = 0;
        for i in 0..days.len() {
            if i > 0 && days[i].date.month() == days[i - 1].date.month() {
                continue;
            }
            let end = days[i].date.with_year(days[i].date.year() + years).unwrap_or(days[i].date);
            while j < days.len() && days[j].date < end {
                j += 1;
            }
            if j >= days.len() {
                break;
            }
            total += 1;
            if log_r[j] - log_r[i] > log_b[j] - log_b[i] {
                wins += 1;
            }
        }
        if total == 0 { f64::NAN } else { wins as f64 / total as f64 }
    }

    pub fn report(days: &[Day]) -> Result<String> {
        let mut s = String::new();
        let (first, last) = (days[0].date, days.last().unwrap().date);
        writeln!(s, "US stock market, {first} .. {last} (Ken French data, dividends included).")?;
        writeln!(
            s,
            "Leveraged rows reset daily like a leveraged ETF and pay T-bills + {:.1}% on borrowed money and a {:.1}% yearly fee.\n",
            BORROW_SPREAD * 100.0,
            fee(2.0) * 100.0
        )?;
        let bench = returns(days, 1.0, false);
        let periods = [(1926, 2026), (1926, 1949), (1950, 1979), (1980, 1999), (2000, 2026)];
        write!(s, "{:<22} {:>7} {:>7} {:>12} {:>10} {:>10} {:>10}", "strategy", "CAGR", "max dd", "worst year", "underwater", "beats 1x", "beats 1x")?;
        writeln!(s, "  CAGR by period")?;
        write!(s, "{:<22} {:>7} {:>7} {:>12} {:>10} {:>10} {:>10}", "", "", "", "", "(years)", "10y wins", "20y wins")?;
        for (a, b) in &periods[1..] {
            write!(s, " {:>9}", format!("{a}-{}", b % 100))?;
        }
        writeln!(s)?;
        for trend in [false, true] {
            for lev in [1.0, 1.25, 1.5, 2.0, 3.0] {
                let r = returns(days, lev, trend);
                let st = stats(days, &r);
                let name = format!("{lev}x market{}", if trend { " + 200d trend" } else { "" });
                write!(
                    s,
                    "{:<22} {:>+6.1}% {:>6.1}% {:>5} {:>+5.0}% {:>10.1} {:>9.0}% {:>9.0}%",
                    name,
                    st.cagr * 100.0,
                    st.max_dd * 100.0,
                    st.worst_year.0,
                    st.worst_year.1 * 100.0,
                    st.underwater_years,
                    rolling_beat(days, &r, &bench, 10) * 100.0,
                    rolling_beat(days, &r, &bench, 20) * 100.0,
                )?;
                for (a, b) in &periods[1..] {
                    let idx: Vec<usize> = (0..days.len()).filter(|&i| (*a..=*b).contains(&days[i].date.year())).collect();
                    if idx.is_empty() {
                        write!(s, " {:>9}", "-")?;
                        continue;
                    }
                    let sub = &days[idx[0]..=*idx.last().unwrap()];
                    let st = stats(sub, &r[idx[0]..=*idx.last().unwrap()]);
                    write!(s, " {:>+8.1}%", st.cagr * 100.0)?;
                }
                writeln!(s)?;
            }
        }
        Ok(s)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn leverage_resets_daily_and_charges_costs() {
            let d0 = NaiveDate::from_ymd_opt(2000, 1, 3).unwrap();
            let days: Vec<Day> = (0..3).map(|i| Day { date: d0 + chrono::Duration::days(i), market: 0.01, rf: 0.0 }).collect();
            let r = returns(&days, 2.0, false);
            let expected = 0.02 - BORROW_SPREAD / 252.0 - 0.009 / 252.0;
            assert!(r.iter().all(|x| (x - expected).abs() < 1e-12));
            let crash = vec![Day { date: d0, market: -0.6, rf: 0.0 }];
            assert_eq!(returns(&crash, 2.0, false)[0], -1.0, "a fund can't lose more than everything");
        }
    }
}

