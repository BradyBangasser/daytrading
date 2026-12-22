//! Projections: thousands of simulated futures for the manager's strategy, built by replaying
//! real market history in random blocks (a block bootstrap).
//!
//! Each path starts from today's real prices, so it starts in today's trend state, and then
//! runs the same rule the manager runs: hold the 3x fund while SPY is above its 200-day
//! average, cash otherwise, and the crypto sleeve on its own trend rule. Blocks of 20
//! consecutive trading days keep streaks, calm spells and crashes together (and keep stocks
//! and crypto moving together as they really did). Buy-and-hold SPY runs on the same draws.
//!
//! Stocks are sampled from all of SPY's history (2016 on). Crypto history is shorter (late
//! 2020 on): where a sampled day has both, they move together as they really did; before
//! crypto's history starts, crypto days come from a separately drawn block of crypto history.
//!
//! What it leaves out: taxes, the tax-loss harvesting swaps, and any future unlike the
//! sampled history. Treat the spread of outcomes as the answer, not the middle line.

use std::collections::VecDeque;

use anyhow::{bail, Result};
use chrono::{Datelike, Duration, NaiveDate, Utc, Weekday};
use serde::{Deserialize, Serialize};

use crate::broker::alpaca::AlpacaClient;
use crate::manager::ManagerConfig;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectionConfig {
    /// Simulated futures per run.
    pub paths: usize,
    /// Trading days per sampled block.
    pub block: usize,
    /// History to sample from (SPY minute-free daily data on Alpaca starts in 2016).
    pub history_start: String,
    /// Daily leverage of the fund (UPRO: 3).
    pub leverage: f64,
    /// The fund's yearly expense ratio.
    pub fund_fee: f64,
    /// Yearly interest on cash, and the rate the fund pays to borrow its leverage.
    pub cash_rate: f64,
    /// Cost of each switch in or out (spread and slippage), as a fraction of the amount traded.
    pub switch_cost: f64,
    /// Rebalance the crypto sleeve back to its target every this many trading days.
    pub rebalance_days: usize,
    /// Independent batches of `paths` for the variant comparison (shows how stable the numbers are).
    pub runs: usize,
    /// Risk limit for the leverage advice: the 1-in-10 bad year may lose at most this much.
    pub risk_limit: f64,
    /// Let the risk check switch the manager between 3x, 2x and 1x (never above `leverage`).
    pub auto_leverage: bool,
    /// Step back up only after the advice has been higher on this many daily checks in a row
    /// (stepping down is immediate), so the fund doesn't flip back and forth near the limit.
    pub confirm_days: u32,
}

impl Default for ProjectionConfig {
    fn default() -> Self {
        Self { paths: 2000, block: 20, history_start: "2016-01-01".into(), leverage: 3.0, fund_fee: 0.0091, cash_rate: 0.035, switch_cost: 0.0005, rebalance_days: 21, runs: 5, risk_limit: 0.30, auto_leverage: true, confirm_days: 5 }
    }
}

/// One way to run the sleeve, for comparisons on the same random draws.
#[derive(Clone, Debug)]
pub struct Variant {
    pub name: String,
    /// Daily leverage of the stock fund (1 = SPY itself).
    pub leverage: f64,
    /// Share of the account in the crypto trend sleeve.
    pub crypto: f64,
    /// Follow the 200-day rule (false = always hold).
    pub trend: bool,
    /// Share of the stock sleeve invested while in the market.
    pub alloc: f64,
}

impl Variant {
    /// The strategy as configured in settings.toml.
    pub fn current(m: &ManagerConfig, p: &ProjectionConfig) -> Self {
        let crypto = if m.crypto.enabled { m.crypto.allocation } else { 0.0 };
        Self { name: format!("{:.0}x + trend{}", p.leverage, crypto_label(crypto)), leverage: p.leverage, crypto, trend: true, alloc: m.allocation }
    }

    /// The configured strategy plus the alternatives worth weighing against it.
    pub fn standard(m: &ManagerConfig, p: &ProjectionConfig) -> Vec<Self> {
        let cur = Self::current(m, p);
        let mut v = vec![cur.clone()];
        let mut push = |x: Variant| {
            if !v.iter().any(|y| y.name == x.name) {
                v.push(x);
            }
        };
        for lev in [3.0, 2.0, 1.0] {
            push(Self { name: format!("{lev:.0}x + trend{}", crypto_label(cur.crypto)), leverage: lev, ..cur.clone() });
        }
        if cur.crypto > 0.0 {
            push(Self { name: format!("{:.0}x + trend, no crypto", cur.leverage), crypto: 0.0, ..cur.clone() });
        }
        push(Self { name: "Buy & hold SPY".into(), leverage: 1.0, crypto: 0.0, trend: false, alloc: 1.0 });
        v
    }

    fn fee(&self, p: &ProjectionConfig) -> f64 {
        if self.leverage > 1.0 { p.fund_fee } else { 0.0009 }
    }
}

fn crypto_label(c: f64) -> String {
    if c > 0.0 { format!(", crypto {:.0}%", c * 100.0) } else { String::new() }
}

pub const LEVERAGE_KEY: &str = "active_leverage";
pub const STREAK_KEY: &str = "leverage_up_streak";

/// The leverage the manager trades now: `leverage` unless the risk check has stepped it down.
pub fn active_leverage(store: &crate::store::Store, p: &ProjectionConfig) -> f64 {
    if !p.auto_leverage {
        return p.leverage;
    }
    store.meta_get(LEVERAGE_KEY).ok().flatten().and_then(|s| s.parse::<f64>().ok()).map(|l| l.min(p.leverage)).unwrap_or(p.leverage)
}

/// One daily step of the automatic leverage: down to the advice at once, up one confirmed
/// step at a time. Returns (new leverage, new streak of higher advice).
pub fn next_leverage(active: f64, advised: Option<f64>, cap: f64, streak: u32, confirm: u32) -> (f64, u32) {
    // No level within the limit: the lowest one.
    let target = advised.unwrap_or(1.0).min(cap).max(1.0);
    if target < active - 1e-9 {
        (target, 0)
    } else if target > active + 1e-9 {
        if streak + 1 >= confirm.max(1) { (target, 0) } else { (active, streak + 1) }
    } else {
        (active, 0)
    }
}

/// Price history aligned to SPY's trading days.
pub struct History {
    pub dates: Vec<NaiveDate>,
    pub spy: Vec<f64>,
    /// One series per crypto symbol: its close on each SPY day (None before its data starts).
    pub crypto: Vec<Vec<Option<f64>>>,
    pub crypto_names: Vec<String>,
}

/// Download the history: SPY (split- and dividend-adjusted) and the crypto pairs.
pub fn load(client: &AlpacaClient, m: &ManagerConfig, p: &ProjectionConfig) -> Result<History> {
    let start = NaiveDate::parse_from_str(&p.history_start, "%Y-%m-%d").unwrap_or(NaiveDate::from_ymd_opt(2016, 1, 1).unwrap_or_default());
    let start = start.and_hms_opt(0, 0, 0).unwrap_or_default().and_utc();
    let end = Utc::now() - Duration::minutes(16);
    let bars = client.bars_adjusted(std::slice::from_ref(&m.signal), "1Day", start, end, "sip", "all")?;
    let list = bars.get(&m.signal).cloned().unwrap_or_default();
    let dates: Vec<NaiveDate> = list.iter().map(|b| b.ts.date_naive()).collect();
    let spy: Vec<f64> = list.iter().map(|b| b.close).collect();
    let mut crypto = vec![];
    let mut crypto_names = vec![];
    if m.crypto.enabled && m.crypto.allocation > 0.0 && !m.crypto.symbols.is_empty() {
        let cb = client.crypto_daily(&m.crypto.symbols, start, Utc::now())?;
        for s in &m.crypto.symbols {
            let series: Vec<(NaiveDate, f64)> = cb.get(s).map(|b| b.iter().map(|x| (x.ts.date_naive(), x.close)).collect()).unwrap_or_default();
            crypto.push(align_on(&dates, &series));
            crypto_names.push(s.clone());
        }
    }
    Ok(History { dates, spy, crypto, crypto_names })
}

/// The value on each date, or None where the series has no bar that day.
fn align_on(dates: &[NaiveDate], series: &[(NaiveDate, f64)]) -> Vec<Option<f64>> {
    let map: std::collections::HashMap<NaiveDate, f64> = series.iter().copied().collect();
    dates.iter().map(|d| map.get(d).copied()).collect()
}

/// One horizon's summary across all paths. Amounts are account values; `p` and `spy` hold the
/// 5th, 10th, 25th, 50th, 75th, 90th and 95th percentiles.
#[derive(Clone, Debug)]
pub struct Horizon {
    pub days: usize,
    pub p: [f64; 7],
    pub spy: [f64; 7],
    pub p_loss: f64,
    pub p_beat_spy: f64,
    /// Share of paths that fell 20% or more below their peak at some point.
    pub p_drop20: f64,
    pub median_worst_drop: f64,
    /// Average share of days holding the fund (stock sleeve).
    pub invested: f64,
}

#[derive(Clone, Debug)]
pub struct Projection {
    pub start: f64,
    /// Future trading days (weekdays) the path covers.
    pub dates: Vec<NaiveDate>,
    /// Percentiles (as in `Horizon::p`) of the account value on each future day.
    pub bands: Vec<[f64; 7]>,
    pub spy_median: Vec<f64>,
    pub horizons: Vec<Horizon>,
    pub paths: usize,
    pub sample_from: NaiveDate,
    pub sample_days: usize,
    /// First day of crypto history (crypto days before it are drawn from its own history).
    pub crypto_from: Option<NaiveDate>,
    /// Trend state today, as each path starts: SPY, then each crypto pair.
    pub start_up: Vec<(String, bool)>,
}

pub const PCTS: [f64; 7] = [0.05, 0.10, 0.25, 0.50, 0.75, 0.90, 0.95];

/// SplitMix64: small, fast and good enough for resampling; seeded so a run can be repeated.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// A moving average over a fixed window that can be extended one price at a time.
struct Window {
    v: VecDeque<f64>,
    n: usize,
    sum: f64,
}
impl Window {
    fn new(seed: &[f64], n: usize) -> Self {
        let tail = &seed[seed.len().saturating_sub(n)..];
        Self { v: tail.iter().copied().collect(), n, sum: tail.iter().sum() }
    }
    fn push(&mut self, x: f64) {
        self.v.push_back(x);
        self.sum += x;
        if self.v.len() > self.n {
            self.sum -= self.v.pop_front().unwrap_or(0.0);
        }
    }
    /// Above the average (false until the window is full).
    fn above(&self, x: f64) -> bool {
        self.v.len() == self.n && x > self.sum / self.n as f64
    }
}

fn percentile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let pos = q * (sorted.len() - 1) as f64;
    let (i, f) = (pos.floor() as usize, pos.fract());
    if i + 1 < sorted.len() { sorted[i] * (1.0 - f) + sorted[i + 1] * f } else { sorted[i] }
}

fn pcts(v: &mut [f64]) -> [f64; 7] {
    v.sort_by(f64::total_cmp);
    PCTS.map(|q| percentile(v, q))
}

/// The next `n` weekdays after `from` (market holidays aren't skipped: close enough for a chart).
pub fn future_days(from: NaiveDate, n: usize) -> Vec<NaiveDate> {
    let mut out = Vec::with_capacity(n);
    let mut d = from;
    while out.len() < n {
        d += Duration::days(1);
        if !matches!(d.weekday(), Weekday::Sat | Weekday::Sun) {
            out.push(d);
        }
    }
    out
}

/// Run the configured strategy. `horizons` are trading-day counts to summarize (e.g. 126 and
/// 252); paths run to the longest one.
pub fn project(h: &History, m: &ManagerConfig, p: &ProjectionConfig, start: f64, horizons: &[usize], seed: u64) -> Result<Projection> {
    simulate(h, m, p, &Variant::current(m, p), start, horizons, seed)
}

/// Run one variant. Every variant given the same seed sees exactly the same random history,
/// so differences between them come from the rules, not the luck of the draw.
pub fn simulate(h: &History, m: &ManagerConfig, p: &ProjectionConfig, v: &Variant, start: f64, horizons: &[usize], seed: u64) -> Result<Projection> {
    let days = horizons.iter().copied().max().unwrap_or(252);
    let block = p.block.max(1);
    let k = h.crypto.len();
    // Stocks: every day of history. Crypto: the days it has data (joint with stocks there).
    let pool: Vec<usize> = (1..h.spy.len()).collect();
    let joint = |i: usize| k > 0 && h.crypto.iter().all(|c| c[i].is_some() && c[i - 1].is_some());
    let cpool: Vec<usize> = pool.iter().copied().filter(|&i| joint(i)).collect();
    if pool.len() < block * 10 {
        bail!("not enough history to sample from ({} days)", pool.len());
    }
    let crypto_on = k > 0 && v.crypto > 0.0;
    if crypto_on && cpool.len() < block * 10 {
        bail!("not enough crypto history to sample from ({} days)", cpool.len());
    }
    let ret = |i: usize| h.spy[i] / h.spy[i - 1] - 1.0;
    let cret = |c: usize, i: usize| h.crypto[c][i].unwrap_or(1.0) / h.crypto[c][i - 1].unwrap_or(1.0) - 1.0;

    let cash_d = p.cash_rate / 252.0;
    let fee_d = v.fee(p) / 252.0;
    let lev = v.leverage;
    let ca = if crypto_on { v.crypto.clamp(0.0, 1.0) } else { 0.0 };
    let kk = if crypto_on { k } else { 0 };
    // The crypto average is over calendar days; stock days are ~252/365 as many.
    let crypto_n = ((m.crypto.sma as f64) * 252.0 / 365.0).round().max(1.0) as usize;
    let spy_hist: &[f64] = &h.spy;
    let crypto_hist: Vec<Vec<f64>> = h.crypto.iter().map(|c| c.iter().flatten().copied().collect()).collect();

    let paths = p.paths.max(1);
    let mut values = vec![0.0f64; paths * days];
    let mut spy_values = vec![0.0f64; paths * days];
    let mut worst_at: Vec<Vec<f64>> = vec![vec![0.0; paths]; horizons.len()];
    let mut invested_at: Vec<Vec<f64>> = vec![vec![0.0; paths]; horizons.len()];
    let mut rng = Rng(seed ^ 0x5DEE_CE66_D1CE_4E5B);

    let up0 = !v.trend || Window::new(spy_hist, m.sma).above(*spy_hist.last().unwrap_or(&0.0));
    let cup0: Vec<bool> = crypto_hist.iter().map(|c| Window::new(c, crypto_n).above(*c.last().unwrap_or(&0.0))).collect();

    for path in 0..paths {
        let mut win = Window::new(spy_hist, m.sma);
        let mut price = *spy_hist.last().unwrap_or(&1.0);
        let mut up = up0;
        let mut cwin: Vec<Window> = crypto_hist.iter().map(|c| Window::new(c, crypto_n)).collect();
        let mut cprice: Vec<f64> = crypto_hist.iter().map(|c| *c.last().unwrap_or(&1.0)).collect();
        let mut cup = cup0.clone();
        let mut stock = start * (1.0 - ca);
        let mut coins: Vec<f64> = vec![start * ca / kk.max(1) as f64; kk];
        let mut bench = start;
        let (mut peak, mut worst) = (start, 0.0f64);
        let mut up_days = 0usize;
        let (mut at, mut cat) = (0usize, 0usize);
        for t in 0..days {
            if t % block == 0 {
                // Both draws happen for every variant, so all variants share the same history.
                at = rng.below(pool.len() - block + 1);
                cat = if cpool.len() > block { rng.below(cpool.len() - block + 1) } else { 0 };
            }
            let i = pool[at + t % block];
            // Crypto moves with stocks on days that have both; otherwise from its own block.
            let ci = if joint(i) || cpool.is_empty() { i } else { cpool[cat + t % block] };
            let r = ret(i);
            // Stock sleeve: the fund (leverage minus its borrowing and fees) or cash.
            let fund = lev * r - (lev - 1.0).max(0.0) * cash_d - fee_d;
            stock *= 1.0 + if up { v.alloc * fund + (1.0 - v.alloc) * cash_d } else { cash_d };
            if up {
                up_days += 1;
            }
            for c in 0..kk {
                coins[c] *= 1.0 + if cup[c] { cret(c, ci) } else { cash_d };
            }
            bench *= 1.0 + r;
            // Close: update prices and averages; a change of trend trades at this close.
            price *= 1.0 + r;
            win.push(price);
            if v.trend {
                let now_up = win.above(price);
                if now_up != up {
                    stock -= stock * v.alloc * p.switch_cost;
                    up = now_up;
                }
            }
            for c in 0..kk {
                cprice[c] *= 1.0 + cret(c, ci);
                cwin[c].push(cprice[c]);
                let u = cwin[c].above(cprice[c]);
                if u != cup[c] {
                    coins[c] -= coins[c] * p.switch_cost;
                    cup[c] = u;
                }
            }
            let mut total = stock + coins.iter().sum::<f64>();
            // Periodic rebalance of the crypto sleeve to its target share.
            if kk > 0 && p.rebalance_days > 0 && (t + 1) % p.rebalance_days == 0 {
                for c in coins.iter_mut() {
                    *c = total * ca / kk as f64;
                }
                stock = total * (1.0 - ca);
                total = stock + coins.iter().sum::<f64>();
            }
            peak = peak.max(total);
            worst = worst.max(1.0 - total / peak);
            values[path * days + t] = total;
            spy_values[path * days + t] = bench;
            for (hi, hz) in horizons.iter().enumerate() {
                if t + 1 == *hz {
                    worst_at[hi][path] = worst;
                    invested_at[hi][path] = up_days as f64 / (*hz).max(1) as f64;
                }
            }
        }
    }

    let mut bands = Vec::with_capacity(days);
    let mut spy_median = Vec::with_capacity(days);
    let mut col = vec![0.0; paths];
    let mut scol = vec![0.0; paths];
    for t in 0..days {
        for path in 0..paths {
            col[path] = values[path * days + t];
            scol[path] = spy_values[path * days + t];
        }
        bands.push(pcts(&mut col));
        scol.sort_by(f64::total_cmp);
        spy_median.push(percentile(&scol, 0.5));
    }
    let mut out_h = vec![];
    for (hi, &hz) in horizons.iter().enumerate() {
        let t = hz.clamp(1, days) - 1;
        let ends: Vec<f64> = (0..paths).map(|i| values[i * days + t]).collect();
        let sends: Vec<f64> = (0..paths).map(|i| spy_values[i * days + t]).collect();
        let frac = |f: &dyn Fn(usize) -> bool| (0..paths).filter(|i| f(*i)).count() as f64 / paths as f64;
        let mut w = worst_at[hi].clone();
        w.sort_by(f64::total_cmp);
        out_h.push(Horizon {
            days: hz,
            p: pcts(&mut ends.clone()),
            spy: pcts(&mut sends.clone()),
            p_loss: frac(&|i| ends[i] < start),
            p_beat_spy: frac(&|i| ends[i] > sends[i]),
            p_drop20: frac(&|i| worst_at[hi][i] >= 0.20),
            median_worst_drop: percentile(&w, 0.5),
            invested: invested_at[hi].iter().sum::<f64>() / paths as f64,
        });
    }
    let today = *h.dates.last().unwrap_or(&Utc::now().date_naive());
    let mut start_up = vec![(m.signal.clone(), Window::new(spy_hist, m.sma).above(*spy_hist.last().unwrap_or(&0.0)))];
    start_up.extend(h.crypto_names.iter().cloned().zip(cup0));
    Ok(Projection {
        start,
        dates: future_days(today, days),
        bands,
        spy_median,
        horizons: out_h,
        paths,
        sample_from: h.dates.first().copied().unwrap_or(today),
        sample_days: pool.len(),
        crypto_from: cpool.first().map(|&i| h.dates[i - 1]),
        start_up,
    })
}

/// A number across independent runs: the average and the lowest and highest run.
#[derive(Clone, Copy, Debug, Default)]
pub struct Spread {
    pub mean: f64,
    pub lo: f64,
    pub hi: f64,
}

impl Spread {
    fn of(v: &[f64]) -> Self {
        let n = v.len().max(1) as f64;
        Self { mean: v.iter().sum::<f64>() / n, lo: v.iter().copied().fold(f64::INFINITY, f64::min), hi: v.iter().copied().fold(f64::NEG_INFINITY, f64::max) }
    }
}

/// One variant at one horizon, summarized across runs. Returns are fractions (0.1 = +10%).
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    pub median: Spread,
    pub bad: Spread,
    pub good: Spread,
    pub p_loss: Spread,
    pub p_beat_spy: Spread,
    pub p_drop20: Spread,
}

#[derive(Clone, Debug)]
pub struct Compared {
    pub variant: Variant,
    /// One per horizon, in the order asked for.
    pub outcomes: Vec<Outcome>,
}

#[derive(Clone, Debug)]
pub struct Comparison {
    pub horizons: Vec<usize>,
    pub runs: usize,
    pub paths: usize,
    pub rows: Vec<Compared>,
    /// The leverage advice under `risk_limit` (see `advise`).
    pub advice: Advice,
}

#[derive(Clone, Debug)]
pub struct Advice {
    /// Highest leverage whose 1-in-10 bad year stays within the limit (None: none does).
    pub leverage: Option<f64>,
    /// The leverage the comparison's current variant used.
    pub active: f64,
    pub limit: f64,
}

/// Run every variant `p.runs` times (independent seeds; all variants share each run's draws).
pub fn compare(h: &History, m: &ManagerConfig, p: &ProjectionConfig, variants: &[Variant], start: f64, horizons: &[usize], seed: u64) -> Result<Comparison> {
    let runs = p.runs.max(1);
    let mut rows = vec![];
    for v in variants {
        let mut per: Vec<Vec<Horizon>> = vec![];
        for r in 0..runs {
            per.push(simulate(h, m, p, v, start, horizons, seed.wrapping_add(r as u64 * 0x9E37))?.horizons);
        }
        let outcomes = (0..horizons.len())
            .map(|hi| {
                let col = |f: &dyn Fn(&Horizon) -> f64| Spread::of(&per.iter().map(|x| f(&x[hi])).collect::<Vec<_>>());
                Outcome {
                    median: col(&|x| x.p[3] / start - 1.0),
                    bad: col(&|x| x.p[1] / start - 1.0),
                    good: col(&|x| x.p[5] / start - 1.0),
                    p_loss: col(&|x| x.p_loss),
                    p_beat_spy: col(&|x| x.p_beat_spy),
                    p_drop20: col(&|x| x.p_drop20),
                }
            })
            .collect();
        rows.push(Compared { variant: v.clone(), outcomes });
    }
    let year = horizons.iter().position(|&d| d == 252).unwrap_or(horizons.len().saturating_sub(1));
    let advice = advise(&rows, year, Variant::current(m, p).crypto, p);
    Ok(Comparison { horizons: horizons.to_vec(), runs, paths: p.paths.max(1), rows, advice })
}

/// The highest-leverage trend variant (with the configured crypto share) whose average
/// 1-in-10 bad year loses no more than `risk_limit`. Advice only: the manager doesn't act on it.
fn advise(rows: &[Compared], year: usize, crypto: f64, p: &ProjectionConfig) -> Advice {
    let leverage = rows
        .iter()
        .filter(|r| r.variant.trend && (r.variant.crypto - crypto).abs() < 1e-9)
        .filter(|r| r.outcomes.get(year).is_some_and(|o| o.bad.mean >= -p.risk_limit))
        .map(|r| r.variant.leverage)
        .fold(None, |a: Option<f64>, l| Some(a.map_or(l, |a| a.max(l))));
    Advice { leverage, active: p.leverage, limit: p.risk_limit }
}

/// Plain-text table for `daytrader project --compare`.
pub fn compare_report(c: &Comparison) -> String {
    let mut s = format!("{} variants x {} runs x {} paths, same random history for every variant.\n", c.rows.len(), c.runs, c.paths);
    for (hi, d) in c.horizons.iter().enumerate() {
        s += &format!("\nAfter {d} trading days (average of runs, [lowest..highest run]):\n");
        s += &format!("  {:<30} {:>20} {:>20} {:>20} {:>9} {:>10} {:>12}\n", "", "bad (1 in 10)", "typical", "good (1 in 10)", "loss", "beats SPY", "falls 20%+");
        for r in &c.rows {
            let o = &r.outcomes[hi];
            let f = |x: Spread| format!("{:+.0}% [{:+.0}..{:+.0}]", x.mean * 100.0, x.lo * 100.0, x.hi * 100.0);
            s += &format!(
                "  {:<30} {:>20} {:>20} {:>20} {:>8.0}% {:>9.0}% {:>11.0}%\n",
                r.variant.name,
                f(o.bad),
                f(o.median),
                f(o.good),
                o.p_loss.mean * 100.0,
                o.p_beat_spy.mean * 100.0,
                o.p_drop20.mean * 100.0
            );
        }
    }
    let a = &c.advice;
    s += &match a.leverage {
        Some(l) => format!("\nRisk limit: a 1-in-10 bad year losing at most {:.0}%. Highest leverage within it: {l:.0}x (now: {:.0}x).\n", a.limit * 100.0, a.active),
        None => format!("\nRisk limit: a 1-in-10 bad year losing at most {:.0}%. No trend variant stays within it.\n", a.limit * 100.0),
    };
    s
}

/// Plain-text report for `daytrader project`.
pub fn report(pr: &Projection) -> String {
    let mut s = format!(
        "{} simulated futures from ${:.0}, stocks sampled from {} trading days since {}{}.\nStarting trend: {}\n",
        pr.paths,
        pr.start,
        pr.sample_days,
        pr.sample_from,
        pr.crypto_from.map(|d| format!(" (crypto from {d})")).unwrap_or_default(),
        pr.start_up.iter().map(|(s, u)| format!("{s} {}", if *u { "UP" } else { "DOWN" })).collect::<Vec<_>>().join(", ")
    );
    for h in &pr.horizons {
        let r = |v: f64| (v / pr.start - 1.0) * 100.0;
        s += &format!(
            "\nAfter {} trading days:\n  strategy   5%: {:+.0}%  10%: {:+.0}%  25%: {:+.0}%  median: {:+.0}%  75%: {:+.0}%  90%: {:+.0}%  95%: {:+.0}%\n  SPY        5%: {:+.0}%  10%: {:+.0}%  25%: {:+.0}%  median: {:+.0}%  75%: {:+.0}%  90%: {:+.0}%  95%: {:+.0}%\n  chance of a loss {:.0}% · beats SPY {:.0}% · falls 20%+ from a peak along the way {:.0}% · typical worst drop {:.0}% · in the fund {:.0}% of days\n",
            h.days,
            r(h.p[0]), r(h.p[1]), r(h.p[2]), r(h.p[3]), r(h.p[4]), r(h.p[5]), r(h.p[6]),
            r(h.spy[0]), r(h.spy[1]), r(h.spy[2]), r(h.spy[3]), r(h.spy[4]), r(h.spy[5]), r(h.spy[6]),
            h.p_loss * 100.0,
            h.p_beat_spy * 100.0,
            h.p_drop20 * 100.0,
            h.median_worst_drop * 100.0,
            h.invested * 100.0,
        );
    }
    s + "\nBuilt from real history in 20-day blocks; leaves out taxes. Not a forecast: the range matters more than the middle.\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history(spy: Vec<f64>) -> History {
        let d0 = NaiveDate::from_ymd_opt(2020, 1, 1).unwrap();
        History { dates: (0..spy.len()).map(|i| d0 + Duration::days(i as i64)).collect(), spy, crypto: vec![], crypto_names: vec![] }
    }

    fn cfg() -> (ManagerConfig, ProjectionConfig) {
        let mut m = ManagerConfig { sma: 10, ..Default::default() };
        m.crypto.enabled = false;
        (m, ProjectionConfig { paths: 300, block: 5, switch_cost: 0.0, ..Default::default() })
    }

    #[test]
    fn steady_uptrend_compounds_with_leverage() {
        // +0.1% a day forever: every path is the same, always above the average.
        let spy: Vec<f64> = (0..400).map(|i| 100.0 * 1.001f64.powi(i)).collect();
        let (m, p) = cfg();
        let pr = project(&history(spy), &m, &p, 10_000.0, &[100], 7).unwrap();
        let h = &pr.horizons[0];
        let fund = 3.0 * 0.001 - 2.0 * p.cash_rate / 252.0 - p.fund_fee / 252.0;
        let day = m.allocation * fund + (1.0 - m.allocation) * p.cash_rate / 252.0;
        let expect = 10_000.0 * (1.0 + day).powi(100);
        assert!((h.p[3] - expect).abs() < 1e-6 * expect, "{} vs {expect}", h.p[3]);
        assert!((h.p[0] - h.p[6]).abs() < 1e-6, "no randomness in a constant series");
        assert_eq!(h.p_loss, 0.0);
        assert_eq!(h.p_beat_spy, 1.0);
        assert!((h.invested - 1.0).abs() < 1e-9);
    }

    #[test]
    fn downtrend_sits_in_cash() {
        let spy: Vec<f64> = (0..400).map(|i| 100.0 * 0.999f64.powi(i)).collect();
        let (m, p) = cfg();
        let pr = project(&history(spy), &m, &p, 10_000.0, &[50], 1).unwrap();
        let h = &pr.horizons[0];
        let cash = 10_000.0 * (1.0 + p.cash_rate / 252.0).powi(50);
        assert!((h.p[3] - cash).abs() < 1e-6, "earns only interest");
        assert!(!pr.start_up[0].1);
        assert_eq!(h.invested, 0.0);
        assert!(h.p_beat_spy == 1.0, "SPY fell, cash didn't");
    }

    #[test]
    fn random_history_gives_ordered_bands_and_is_repeatable() {
        let mut r = Rng(42);
        let mut px = 100.0;
        let spy: Vec<f64> = (0..1500)
            .map(|_| {
                px *= 1.0 + ((r.next() % 2001) as f64 / 1000.0 - 1.0) * 0.02 + 0.0004;
                px
            })
            .collect();
        let (m, p) = cfg();
        let h = history(spy);
        let a = project(&h, &m, &p, 10_000.0, &[126, 252], 9).unwrap();
        let b = project(&h, &m, &p, 10_000.0, &[126, 252], 9).unwrap();
        assert_eq!(a.horizons[1].p, b.horizons[1].p, "same seed, same answer");
        for band in &a.bands {
            assert!(band.windows(2).all(|w| w[0] <= w[1]), "percentiles ordered");
        }
        assert_eq!(a.dates.len(), 252);
        assert!(a.horizons[1].p[6] - a.horizons[1].p[0] > a.horizons[0].p[6] - a.horizons[0].p[0], "a longer horizon spreads wider");
    }

    #[test]
    fn variants_share_draws_and_leverage_widens_the_range() {
        let mut r = Rng(5);
        let mut px = 100.0;
        let spy: Vec<f64> = (0..1500)
            .map(|_| {
                px *= 1.0 + ((r.next() % 2001) as f64 / 1000.0 - 1.0) * 0.02 + 0.0004;
                px
            })
            .collect();
        let (m, mut p) = cfg();
        p.runs = 3;
        p.risk_limit = 0.10;
        let h = history(spy);
        let vs = Variant::standard(&m, &p);
        assert_eq!(vs[0].name, "3x + trend");
        assert!(vs.iter().any(|v| v.name == "Buy & hold SPY"));
        let c = compare(&h, &m, &p, &vs, 10_000.0, &[252], 3).unwrap();
        let get = |n: &str| c.rows.iter().find(|r| r.variant.name == n).unwrap().outcomes[0].clone();
        let (x3, x1) = (get("3x + trend"), get("1x + trend"));
        assert!(x3.good.mean - x3.bad.mean > x1.good.mean - x1.bad.mean, "3x spreads wider than 1x");
        // Buy & hold on the same draws is exactly the SPY benchmark: never beats it.
        assert_eq!(get("Buy & hold SPY").p_beat_spy.mean, 0.0);
        // Advice picks the highest leverage within the limit, or none.
        if let Some(l) = c.advice.leverage {
            let row = c.rows.iter().find(|r| r.variant.trend && r.variant.leverage == l).unwrap();
            assert!(row.outcomes[0].bad.mean >= -0.10);
        }
    }

    #[test]
    fn stocks_sample_all_history_while_crypto_is_shorter() {
        let n = 800;
        let spy: Vec<f64> = (0..n).map(|i| 100.0 * 1.0005f64.powi(i)).collect();
        let mut h = history(spy);
        // Crypto only for the last 300 days.
        h.crypto = vec![(0..n).map(|i| (i >= 500).then(|| 50.0 * 1.001f64.powi(i))).collect()];
        h.crypto_names = vec!["BTC/USD".into()];
        let (mut m, p) = cfg();
        m.crypto.enabled = true;
        m.crypto.allocation = 0.15;
        let pr = project(&h, &m, &p, 10_000.0, &[100], 1).unwrap();
        assert_eq!(pr.sample_days, n as usize - 1, "every stock day is in the pool");
        assert_eq!(pr.crypto_from, Some(h.dates[500]));
    }

    #[test]
    fn leverage_steps_down_at_once_and_up_only_when_confirmed() {
        // Down immediately.
        assert_eq!(next_leverage(3.0, Some(2.0), 3.0, 4, 5), (2.0, 0));
        assert_eq!(next_leverage(3.0, None, 3.0, 0, 5), (1.0, 0), "nothing within the limit: 1x");
        // Up only after 5 checks in a row.
        let (mut lev, mut streak) = (2.0, 0);
        for day in 1..=5 {
            (lev, streak) = next_leverage(lev, Some(3.0), 3.0, streak, 5);
            assert_eq!(lev, if day < 5 { 2.0 } else { 3.0 }, "day {day}");
        }
        // A check that agrees with the current level resets the count.
        assert_eq!(next_leverage(2.0, Some(2.0), 3.0, 3, 5), (2.0, 0));
        // Never above the configured leverage.
        assert_eq!(next_leverage(2.0, Some(3.0), 2.0, 9, 5), (2.0, 0));
    }

    #[test]
    fn too_little_history_is_an_error() {
        let (m, p) = cfg();
        assert!(project(&history(vec![100.0; 20]), &m, &p, 1.0, &[10], 1).is_err());
    }

    #[test]
    fn future_days_skip_weekends() {
        let fri = NaiveDate::from_ymd_opt(2026, 12, 11).unwrap();
        let d = future_days(fri, 3);
        assert_eq!(d, vec![NaiveDate::from_ymd_opt(2026, 12, 14).unwrap(), NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(), NaiveDate::from_ymd_opt(2026, 12, 16).unwrap()]);
    }
}
