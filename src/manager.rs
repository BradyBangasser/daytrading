//! The account manager for the high-risk sleeve: a 3x S&P 500 fund while the S&P 500
//! is above its 200-day average (cash otherwise), an optional crypto trend sleeve, new
//! deposits invested on the next run, tax-loss harvesting between twin funds, a kill
//! switch, and a summary with estimated taxes and the result against SPY.
//!
//! Run `daytrader manage` once a day after 4:20pm ET. The stock decision uses the last
//! complete daily close and its orders fill at the next open, as in the backtests.
//! Crypto trades 24/7 and is decided on the last complete UTC day.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use anyhow::{bail, Result};
use chrono::{Datelike, Duration, NaiveDate, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::broker::alpaca::AlpacaClient;
use crate::models::ET;
use crate::store::Store;
use crate::notify::{self, Kind};
use crate::tax::{self, norm, Book, WASH_DAYS};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct CryptoConfig {
    pub enabled: bool,
    pub symbols: Vec<String>,
    pub sma: usize,
    /// Fraction of account equity for crypto in total, split evenly between symbols.
    pub allocation: f64,
}

impl Default for CryptoConfig {
    fn default() -> Self {
        Self { enabled: false, symbols: vec!["BTC/USD".into(), "ETH/USD".into()], sma: 200, allocation: 0.15 }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ManagerConfig {
    /// Trend signal: hold the fund while this closes above its `sma`-day average.
    pub signal: String,
    pub sma: usize,
    /// The 3x fund and its tax-loss-harvesting twin (same index, different issuer).
    pub funds: Vec<String>,
    /// The 2x and 1x pairs the risk check can step down to (`[projection] auto_leverage`).
    pub funds_2x: Vec<String>,
    pub funds_1x: Vec<String>,
    /// Funds of the other leverage levels: sold if held (set by `for_leverage`, not config).
    #[serde(skip)]
    pub retired: Vec<String>,
    /// Fraction of the non-crypto equity to invest while the trend is up.
    pub allocation: f64,
    /// Ignore top-ups smaller than this many dollars...
    pub min_trade: f64,
    /// ...or than this fraction of the target (so price drift doesn't cause trades).
    pub top_up: f64,
    pub harvest: bool,
    /// Harvest a loss only if it is at least this many dollars and this fraction of cost.
    pub harvest_min_loss: f64,
    pub harvest_min_pct: f64,
    pub short_term_rate: f64,
    pub long_term_rate: f64,
    /// Alert when the account is this far below its peak (cumulative profit basis).
    pub drawdown_alert: f64,
    pub crypto: CryptoConfig,
}

impl Default for ManagerConfig {
    fn default() -> Self {
        Self {
            signal: "SPY".into(),
            sma: 200,
            funds: vec!["UPRO".into(), "SPXL".into()],
            funds_2x: vec!["SSO".into(), "SPUU".into()],
            funds_1x: vec!["SPY".into(), "IVV".into()],
            retired: vec![],
            allocation: 0.98,
            min_trade: 100.0,
            top_up: 0.05,
            harvest: true,
            harvest_min_loss: 500.0,
            harvest_min_pct: 0.05,
            short_term_rate: 0.24,
            long_term_rate: 0.15,
            drawdown_alert: 0.25,
            crypto: CryptoConfig::default(),
        }
    }
}

impl ManagerConfig {
    /// Every symbol this manager may hold (normalized), so the day trader leaves them alone.
    pub fn held_symbols(&self) -> Vec<String> {
        let mut v: Vec<String> = self.all_funds().iter().map(|s| norm(s)).collect();
        if self.crypto.enabled {
            v.extend(self.crypto.symbols.iter().map(|s| norm(s)));
        }
        v
    }
}

impl ManagerConfig {
    /// Every fund at every leverage level, without repeats.
    pub fn all_funds(&self) -> Vec<String> {
        let mut v: Vec<String> = vec![];
        for f in self.funds.iter().chain(&self.funds_2x).chain(&self.funds_1x).chain(&self.retired) {
            if !v.contains(f) {
                v.push(f.clone());
            }
        }
        v
    }

    /// This config trading the fund pair for `leverage` (3, 2 or 1), with the other pairs
    /// marked for sale.
    pub fn for_leverage(&self, leverage: f64) -> ManagerConfig {
        let tier = if leverage >= 2.5 {
            &self.funds
        } else if leverage >= 1.5 {
            &self.funds_2x
        } else {
            &self.funds_1x
        };
        let tier = if tier.is_empty() { self.funds.clone() } else { tier.clone() };
        let mut c = self.clone();
        c.retired = self.all_funds().into_iter().filter(|f| !tier.contains(f)).collect();
        c.funds = tier;
        c
    }
}

/// True when the last close is above the average of the last `n` closes (oldest first).
pub fn above_average(closes: &[f64], n: usize) -> Option<(bool, f64, f64)> {
    if n == 0 || closes.len() < n {
        return None;
    }
    let last = *closes.last()?;
    let avg = closes[closes.len() - n..].iter().sum::<f64>() / n as f64;
    Some((last > avg, last, avg))
}

#[derive(Clone, Debug, Default)]
pub struct State {
    pub equity: f64,
    /// Held quantity per normalized symbol.
    pub qty: BTreeMap<String, f64>,
    /// Latest price per normalized symbol (funds and crypto).
    pub price: BTreeMap<String, f64>,
}

impl State {
    fn qty(&self, s: &str) -> f64 {
        self.qty.get(&norm(s)).copied().unwrap_or(0.0)
    }
    fn value(&self, s: &str) -> f64 {
        self.qty(s) * self.price.get(&norm(s)).copied().unwrap_or(0.0)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Order {
    SellAll { symbol: String },
    /// Whole shares, market order for the next open.
    Buy { symbol: String, qty: f64 },
    /// Dollar amount (crypto, fractional).
    BuyUsd { symbol: String, usd: f64 },
}

#[derive(Clone, Debug, Default)]
pub struct Plan {
    pub orders: Vec<Order>,
    pub notes: Vec<String>,
}

/// What to do now. `stock_up`: None when the stock decision can't be made (market open,
/// missing data). `crypto_up`: decision per crypto symbol (as configured).
pub fn plan(cfg: &ManagerConfig, st: &State, stock_up: Option<bool>, crypto_up: &BTreeMap<String, bool>, book: &Book, today: NaiveDate) -> Plan {
    let mut p = Plan::default();
    let enough = |gap: f64, target: f64| gap > cfg.min_trade.max(cfg.top_up * target);

    // Crypto first: its target is a fixed share of equity, the fund gets the rest.
    let mut crypto_target_total = 0.0;
    if cfg.crypto.enabled && !cfg.crypto.symbols.is_empty() {
        let each = cfg.crypto.allocation * st.equity / cfg.crypto.symbols.len() as f64;
        for s in &cfg.crypto.symbols {
            match crypto_up.get(s) {
                Some(true) => {
                    crypto_target_total += each;
                    let gap = each - st.value(s);
                    if enough(gap, each) {
                        p.orders.push(Order::BuyUsd { symbol: s.clone(), usd: (gap * 100.0).floor() / 100.0 });
                    }
                }
                Some(false) => {
                    if st.qty(s) > 0.0 {
                        p.orders.push(Order::SellAll { symbol: s.clone() });
                    }
                }
                None => {
                    crypto_target_total += st.value(s);
                    p.notes.push(format!("no decision for {s}: left as is"));
                }
            }
        }
    }

    let held: Vec<&String> = cfg.funds.iter().filter(|f| st.qty(f) > 0.0).collect();
    let Some(up) = stock_up else {
        p.notes.push("stock fund unchanged (no decision now)".into());
        return p;
    };
    // Leverage changed: sell the old level's fund (the new one is bought below if the trend is up).
    for f in cfg.retired.iter().filter(|f| st.qty(f) > 0.0) {
        p.notes.push(format!("leverage changed: selling {f}"));
        p.orders.push(Order::SellAll { symbol: f.clone() });
    }
    if !up {
        for f in held {
            p.orders.push(Order::SellAll { symbol: f.clone() });
        }
        return p;
    }
    let budget = cfg.allocation * (st.equity - crypto_target_total).max(0.0);
    // Holding more than one twin is never intended: keep the first, sell the others.
    for extra in held.iter().skip(1) {
        p.orders.push(Order::SellAll { symbol: (*extra).clone() });
    }
    let price = |s: &str| st.price.get(&norm(s)).copied().unwrap_or(0.0);
    if let Some(cur) = held.first().map(|s| s.to_string()) {
        // Tax-loss harvest: sell at a loss, buy the twin, never rebuy within 30 days.
        let (gain, cost) = book.unrealized(&cur, price(&cur));
        let twin = cfg.funds.iter().find(|f| **f != cur && !book.loss_sale_within(f, today, WASH_DAYS) && price(f) > 0.0);
        if cfg.harvest && gain < 0.0 && -gain >= cfg.harvest_min_loss.max(cfg.harvest_min_pct * cost) {
            if book.bought_within(&cur, today, WASH_DAYS) {
                p.notes.push(format!("{cur} is down ${:.0} but was bought within 30 days: not harvesting yet (wash sale)", -gain));
            } else if let Some(t) = twin {
                let qty = (budget.min(st.value(&cur)) / price(t)).floor();
                p.notes.push(format!("harvesting a ${:.0} loss: {cur} -> {t}", -gain));
                p.orders.push(Order::SellAll { symbol: cur.clone() });
                if qty >= 1.0 {
                    p.orders.push(Order::Buy { symbol: t.clone(), qty });
                }
                return p;
            }
        }
        let gap = budget - st.value(&cur);
        if enough(gap, budget) && price(&cur) > 0.0 {
            let qty = (gap / price(&cur)).floor();
            if qty >= 1.0 {
                p.notes.push(format!("investing ${:.0} of new cash", qty * price(&cur)));
                p.orders.push(Order::Buy { symbol: cur, qty });
            }
        }
        return p;
    }
    // Not invested: buy the first fund not blocked by a recent loss sale.
    match cfg.funds.iter().find(|f| !book.loss_sale_within(f, today, WASH_DAYS) && price(f) > 0.0) {
        Some(f) => {
            let qty = (budget / price(f)).floor();
            if qty >= 1.0 {
                p.orders.push(Order::Buy { symbol: f.clone(), qty });
            }
        }
        None => p.notes.push("every fund was sold at a loss within 30 days: staying in cash to avoid a wash sale".into()),
    }
    p
}

// ---- kill switch -----------------------------------------------------------------

const HALT_KEY: &str = "halted";

/// The halt reason, or None when trading is allowed (resuming stores an empty reason).
pub fn halted(store: &Store) -> Result<Option<String>> {
    Ok(store.meta_get(HALT_KEY)?.filter(|r| !r.is_empty()))
}

pub fn set_halt(store: &Store, reason: Option<&str>) -> Result<()> {
    match reason {
        Some(r) => store.meta_set(HALT_KEY, r),
        None => store.meta_set(HALT_KEY, "").map(|_| ()),
    }
}

pub fn is_halted(store: &Store) -> Result<bool> {
    Ok(halted(store)?.is_some())
}

// ---- running against Alpaca ----------------------------------------------------------

pub(crate) fn num(v: &Value) -> f64 {
    v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_f64()).unwrap_or(0.0)
}

/// Rebuild tax lots and income from the account's history.
pub fn load_book(client: &AlpacaClient) -> Result<Book> {
    let fills = tax::parse_fills(&client.activities("FILL", None)?);
    let mut book = Book::from_fills(&fills);
    for (d, a) in tax::parse_income(&client.activities("DIV,INT", None)?) {
        book.add_income(d, a);
    }
    Ok(book)
}

pub(crate) struct Signals {
    pub stock: Option<bool>,
    /// The trend itself, even when it can't be acted on yet (market open).
    pub stock_trend: Option<bool>,
    pub stock_note: String,
    pub crypto: BTreeMap<String, bool>,
    pub crypto_notes: Vec<String>,
}

pub(crate) fn signals(client: &AlpacaClient, cfg: &ManagerConfig, prices: &mut BTreeMap<String, f64>) -> Result<Signals> {
    let now = Utc::now();
    let mut out = Signals { stock: None, stock_trend: None, stock_note: String::new(), crypto: BTreeMap::new(), crypto_notes: vec![] };

    // Stocks: only with the market closed and today's daily bar final (4:20pm ET).
    let clock = client.clock()?;
    let bars = client.bars_adjusted(std::slice::from_ref(&cfg.signal), "1Day", now - Duration::days(cfg.sma as i64 * 2 + 30), now - Duration::minutes(16), "sip", "all")?;
    let closes: Vec<f64> = bars.get(&cfg.signal).map(|b| b.iter().map(|x| x.close).collect()).unwrap_or_default();
    let last_day = bars.get(&cfg.signal).and_then(|b| b.last()).map(|b| b.ts.date_naive());
    let now_et = now.with_timezone(&ET);
    let too_early = last_day == Some(now_et.date_naive()) && now_et.hour() * 60 + now_et.minute() < 16 * 60 + 20;
    match above_average(&closes, cfg.sma) {
        Some((up, last, avg)) => {
            out.stock_trend = Some(up);
            out.stock_note = format!(
                "{} {last:.2} vs {}-day average {avg:.2} ({:+.1}%): trend {}",
                cfg.signal,
                cfg.sma,
                (last / avg - 1.0) * 100.0,
                if up { "UP, hold the fund" } else { "DOWN, hold cash" }
            );
            if clock.is_open {
                out.stock_note += " [market open: stock orders wait for a run after 4:20pm ET]";
            } else if too_early {
                out.stock_note += " [today's bar isn't final until 4:20pm ET]";
            } else {
                out.stock = Some(up);
            }
        }
        None => out.stock_note = format!("not enough {} history", cfg.signal),
    }
    // Fund prices: unadjusted last close (what an order will pay).
    let raw = client.bars_tf(&cfg.funds, "1Day", now - Duration::days(10), now - Duration::minutes(16), "sip")?;
    for f in &cfg.funds {
        if let Some(b) = raw.get(f).and_then(|b| b.last()) {
            prices.insert(norm(f), b.close);
        }
    }

    if cfg.crypto.enabled && !cfg.crypto.symbols.is_empty() {
        let midnight = now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc();
        let bars = client.crypto_daily(&cfg.crypto.symbols, now - Duration::days(cfg.crypto.sma as i64 * 2 + 30), now)?;
        for s in &cfg.crypto.symbols {
            let list = bars.get(s).cloned().unwrap_or_default();
            if let Some(b) = list.last() {
                prices.insert(norm(s), b.close);
            }
            let done: Vec<f64> = list.iter().filter(|b| b.ts.to_utc() < midnight).map(|b| b.close).collect();
            match above_average(&done, cfg.crypto.sma) {
                Some((up, last, avg)) => {
                    out.crypto.insert(s.clone(), up);
                    out.crypto_notes.push(format!(
                        "{s} {last:.2} vs {}-day average {avg:.2} ({:+.1}%): {}",
                        cfg.crypto.sma,
                        (last / avg - 1.0) * 100.0,
                        if up { "UP" } else { "DOWN" }
                    ));
                }
                None => out.crypto_notes.push(format!("{s}: not enough history")),
            }
        }
    }
    Ok(out)
}

/// Decide and (unless `dry_run`) place orders, then print and save the summary.
pub fn manage(client: &AlpacaClient, store: &Store, cfg: &ManagerConfig, dry_run: bool) -> Result<String> {
    if let Some(r) = halted(store)? {
        bail!("trading is halted ({r}): run `daytrader resume` to allow orders again");
    }
    let managed: Vec<String> = cfg.held_symbols();
    let mut pending = Vec::new();
    for s in &managed {
        if !client.open_orders(s)?.is_empty() {
            pending.push(s.clone());
        }
    }
    let mut st = State { equity: num(&client.account()?["equity"]), ..Default::default() };
    for p in client.positions()? {
        if let Some(s) = p["symbol"].as_str() {
            st.qty.insert(norm(s), num(&p["qty"]));
            st.price.insert(norm(s), num(&p["current_price"]));
        }
    }
    let sig = signals(client, cfg, &mut st.price)?;
    let book = load_book(client)?;
    let today = Utc::now().with_timezone(&ET).date_naive();
    trend_alerts(store, cfg, &sig);

    let mut out = String::new();
    let _ = writeln!(out, "{}", sig.stock_note);
    for n in &sig.crypto_notes {
        let _ = writeln!(out, "{n}");
    }
    if !pending.is_empty() {
        let _ = writeln!(out, "orders still waiting to fill for {}: doing nothing until they do", pending.join(", "));
    } else {
        let p = plan(cfg, &st, sig.stock, &sig.crypto, &book, today);
        for n in &p.notes {
            let _ = writeln!(out, "note: {n}");
        }
        if p.orders.is_empty() {
            let _ = writeln!(out, "account matches the plan: no orders");
        }
        for o in &p.orders {
            let _ = writeln!(out, "{}order: {o:?}", if dry_run { "dry run, not sent: " } else { "" });
        }
        if !dry_run {
            execute(client, &p.orders)?;
            if !p.orders.is_empty() {
                let list: Vec<String> = p.orders.iter().map(describe).collect();
                notify::send(Kind::Order, &format!("{} order(s) placed", p.orders.len()), &list.join("\n"));
            }
        }
    }
    out += &report(client, cfg, &book)?;
    save_report(&out)?;
    Ok(out)
}

fn execute(client: &AlpacaClient, orders: &[Order]) -> Result<()> {
    // Sells first so their proceeds fund the buys at the same open.
    for o in orders {
        if let Order::SellAll { symbol } = o {
            client.close_position(&norm(symbol))?;
        }
    }
    for o in orders {
        let body = match o {
            Order::Buy { symbol, qty } => {
                json!({ "symbol": symbol, "qty": qty.to_string(), "side": "buy", "type": "market", "time_in_force": "day" })
            }
            Order::BuyUsd { symbol, usd } => {
                json!({ "symbol": symbol, "notional": format!("{usd:.2}"), "side": "buy", "type": "market", "time_in_force": "gtc" })
            }
            Order::SellAll { .. } => continue,
        };
        client.submit_order(&body)?;
    }
    Ok(())
}

/// Positions, taxes this year, the result against SPY, and alerts.
pub fn report(client: &AlpacaClient, cfg: &ManagerConfig, book: &Book) -> Result<String> {
    let mut out = String::new();
    let acct = client.account()?;
    let equity = num(&acct["equity"]);
    let today = Utc::now().with_timezone(&ET).date_naive();
    let _ = writeln!(out, "\n== {} account summary, {today} ==", if client.is_live() { "LIVE" } else { "PAPER" });
    let _ = writeln!(out, "equity ${equity:.2}, cash ${:.2}", num(&acct["cash"]));
    for p in client.positions()? {
        let s = p["symbol"].as_str().unwrap_or("?");
        let lt = book.days_to_long_term(s, today).map_or(String::new(), |d| {
            if d == 0 { ", oldest shares long-term".into() } else { format!(", {d} days until the oldest shares are long-term") }
        });
        let _ = writeln!(
            out,
            "  {s:<8} {:>12} @ {:>10.2} = ${:>10.2}  unrealized {:+.2}{lt}",
            p["qty"].as_str().unwrap_or("?"),
            num(&p["current_price"]),
            num(&p["market_value"]),
            num(&p["unrealized_pl"])
        );
    }
    let y = book.year(today.year());
    let _ = writeln!(
        out,
        "taxes {}: realized short-term {:+.2}, long-term {:+.2}, dividends+interest {:.2} -> estimated tax ${:.2} (at {:.0}%/{:.0}%; an estimate, not tax advice)",
        today.year(),
        y.short_term,
        y.long_term,
        y.income,
        y.estimate(cfg.short_term_rate, cfg.long_term_rate),
        cfg.short_term_rate * 100.0,
        cfg.long_term_rate * 100.0
    );
    match versus_spy(client) {
        Ok((ours, spy, dd, days)) => {
            let _ = writeln!(out, "last {days} days: account {ours:+.2}% vs SPY {spy:+.2}% (deposits excluded; SPY with dividends)");
            if dd >= cfg.drawdown_alert {
                let msg = format!("account is {:.0}% below its peak (alert at {:.0}%)", dd * 100.0, cfg.drawdown_alert * 100.0);
                let _ = writeln!(out, "ALERT: {msg}");
                notify::send_daily(Kind::Drawdown, "Drawdown alert", &msg);
            } else {
                let _ = writeln!(out, "drawdown from peak {:.1}% (alert at {:.0}%)", dd * 100.0, cfg.drawdown_alert * 100.0);
            }
        }
        Err(e) => {
            let _ = writeln!(out, "no performance history yet ({e})");
        }
    }
    Ok(out)
}

/// (account %, SPY %, drawdown, days) over the account's last year.
pub(crate) fn versus_spy(client: &AlpacaClient) -> Result<(f64, f64, f64, i64)> {
    let h = client.portfolio_history("1A")?;
    let ts: Vec<i64> = h["timestamp"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect();
    let pct: Vec<f64> = h["profit_loss_pct"].as_array().into_iter().flatten().map(|v| v.as_f64().unwrap_or(0.0)).collect();
    // Skip the days before the account had money in it.
    let eq: Vec<f64> = h["equity"].as_array().into_iter().flatten().map(|v| v.as_f64().unwrap_or(0.0)).collect();
    let first = eq.iter().position(|e| *e > 0.0).ok_or_else(|| anyhow::anyhow!("account history is empty"))?;
    if ts.len() < first + 2 || pct.len() != ts.len() {
        bail!("not enough history");
    }
    let (t0, t1) = (ts[first], *ts.last().unwrap_or(&ts[first]));
    let index: Vec<f64> = pct[first..].iter().map(|p| (1.0 + p) / (1.0 + pct[first])).collect();
    let ours = (index.last().copied().unwrap_or(1.0) - 1.0) * 100.0;
    let mut peak = f64::MIN;
    let mut dd: f64 = 0.0;
    for v in &index {
        peak = peak.max(*v);
        dd = dd.max(1.0 - v / peak);
    }
    let start = chrono::DateTime::from_timestamp(t0, 0).unwrap_or_default();
    let end = chrono::DateTime::from_timestamp(t1, 0).unwrap_or_default();
    let spy = client.bars_adjusted(&["SPY".to_string()], "1Day", start - Duration::days(5), Utc::now() - Duration::minutes(16), "sip", "all")?;
    let list = spy.get("SPY").cloned().unwrap_or_default();
    let base = list.iter().rev().find(|b| b.ts.to_utc() <= start).or(list.first()).map(|b| b.close).unwrap_or(0.0);
    let last = list.iter().rev().find(|b| b.ts.to_utc() <= end + Duration::days(1)).map(|b| b.close).unwrap_or(base);
    let spy_pct = if base > 0.0 { (last / base - 1.0) * 100.0 } else { 0.0 };
    Ok((ours, spy_pct, dd, (t1 - t0) / 86_400))
}

fn save_report(text: &str) -> Result<()> {
    std::fs::create_dir_all("reports")?;
    let now = Utc::now().with_timezone(&ET);
    std::fs::write(format!("reports/{}.txt", now.format("%Y-%m-%d_%H%M")), text)?;
    Ok(())
}

/// One line per order, for alerts.
pub fn describe(o: &Order) -> String {
    match o {
        Order::SellAll { symbol } => format!("SELL all {symbol}"),
        Order::Buy { symbol, qty } => format!("BUY {qty} {symbol} at the open"),
        Order::BuyUsd { symbol, usd } => format!("BUY ${usd:.2} of {symbol}"),
    }
}

/// Alert when a trend flips (stored per symbol, so each flip alerts once).
fn trend_alerts(store: &Store, cfg: &ManagerConfig, sig: &Signals) {
    let check = |sym: &str, up: bool, what: &str| {
        let key = format!("trend:{sym}");
        let prev = store.meta_get(&key).ok().flatten().filter(|s| !s.is_empty());
        let now = if up { "up" } else { "down" };
        if prev.as_deref() != Some(now) {
            let _ = store.meta_set(&key, now);
            if prev.is_some() {
                let title = format!("{sym} trend turned {}", if up { "UP" } else { "DOWN" });
                notify::send(Kind::Trend, &title, what);
            }
        }
    };
    if let Some(up) = sig.stock_trend {
        let fund = cfg.funds.first().map(String::as_str).unwrap_or("the fund");
        check(&cfg.signal, up, &if up { format!("{}\nThe manager will buy {fund} at the next open.", sig.stock_note) } else { format!("{}\nThe manager will sell {fund} at the next open.", sig.stock_note) });
    }
    for (sym, up) in &sig.crypto {
        let note = sig.crypto_notes.iter().find(|n| n.starts_with(sym.as_str())).cloned().unwrap_or_default();
        check(sym, *up, &format!("{note}\n{}", if *up { "Buying on the next run." } else { "Selling on the next run." }));
    }
}

/// Kill switch: stop all managed trading; with `flatten`, also sell everything it manages.
pub fn halt(client: &AlpacaClient, store: &Store, cfg: &ManagerConfig, flatten: bool) -> Result<String> {
    let when = Utc::now().with_timezone(&ET).format("%Y-%m-%d %H:%M ET");
    set_halt(store, Some(&format!("halted {when}")))?;
    notify::send(Kind::Service, "Trading halted", if flatten { "Halted and selling everything the manager holds." } else { "Halted: no new orders until resumed." });
    let mut out = "halted: `manage` and `run` will not place new orders until `daytrader resume`\n".to_string();
    if flatten {
        for s in cfg.held_symbols() {
            for o in client.open_orders(&s)? {
                if let Some(id) = o["id"].as_str() {
                    client.cancel_order(id)?;
                }
            }
            if client.position(&s)?.is_some() {
                client.close_position(&s)?;
                let _ = writeln!(out, "sell order sent for {s}");
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tax::Fill;
    use chrono::TimeZone;

    fn cfg() -> ManagerConfig {
        ManagerConfig { crypto: CryptoConfig { enabled: true, ..Default::default() }, ..Default::default() }
    }

    fn state(equity: f64, holdings: &[(&str, f64, f64)]) -> State {
        let mut st = State { equity, ..Default::default() };
        for (s, q, p) in holdings {
            st.qty.insert(norm(s), *q);
            st.price.insert(norm(s), *p);
        }
        for (s, p) in [("UPRO", 100.0), ("SPXL", 200.0), ("BTC/USD", 50_000.0), ("ETH/USD", 2_000.0)] {
            st.price.entry(norm(s)).or_insert(p);
        }
        st
    }

    fn day(m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, m, d).unwrap()
    }

    fn book(fills: &[(&str, bool, f64, f64, u32, u32)]) -> Book {
        Book::from_fills(
            &fills
                .iter()
                .map(|(s, b, q, p, m, d)| Fill { symbol: s.to_string(), buy: *b, qty: *q, price: *p, time: Utc.with_ymd_and_hms(2026, *m, *d, 15, 0, 0).unwrap() })
                .collect::<Vec<_>>(),
        )
    }

    #[test]
    fn stepping_down_sells_the_3x_fund_and_buys_the_2x() {
        let c = ManagerConfig::default().for_leverage(2.0);
        assert_eq!(c.funds, vec!["SSO".to_string(), "SPUU".to_string()]);
        assert!(c.retired.contains(&"UPRO".to_string()) && c.retired.contains(&"SPY".to_string()));
        let mut st = state(10_000.0, &[("UPRO", 98.0, 100.0)]);
        st.price.insert(norm("SSO"), 50.0);
        let p = plan(&c, &st, Some(true), &BTreeMap::new(), &Book::default(), day(6, 1));
        assert_eq!(p.orders[0], Order::SellAll { symbol: "UPRO".into() });
        assert_eq!(p.orders[1], Order::Buy { symbol: "SSO".into(), qty: 196.0 });
        // Trend down: the old fund is sold and nothing is bought.
        let p = plan(&c, &st, Some(false), &BTreeMap::new(), &Book::default(), day(6, 1));
        assert_eq!(p.orders, vec![Order::SellAll { symbol: "UPRO".into() }]);
        // No decision yet (market open): nothing moves.
        assert!(plan(&c, &st, None, &BTreeMap::new(), &Book::default(), day(6, 1)).orders.is_empty());
        // The day trader leaves every level's funds alone.
        assert!(ManagerConfig::default().held_symbols().contains(&"SSO".to_string()));
    }

    #[test]
    fn buys_fund_and_crypto_when_trends_are_up() {
        let up = BTreeMap::from([("BTC/USD".to_string(), true), ("ETH/USD".to_string(), false)]);
        let p = plan(&cfg(), &state(10_000.0, &[]), Some(true), &up, &Book::default(), day(6, 1));
        // BTC gets 7.5% of equity; ETH is down; the fund gets 98% of the remaining 92.5%.
        assert!(p.orders.contains(&Order::BuyUsd { symbol: "BTC/USD".into(), usd: 750.0 }));
        assert!(p.orders.contains(&Order::Buy { symbol: "UPRO".into(), qty: 90.0 }));
        assert_eq!(p.orders.len(), 2);
    }

    #[test]
    fn sells_on_down_trend_and_ignores_small_drift() {
        let none = BTreeMap::new();
        let st = state(10_000.0, &[("UPRO", 95.0, 100.0)]);
        let c = ManagerConfig::default();
        assert_eq!(plan(&c, &st, Some(false), &none, &Book::default(), day(6, 1)).orders, vec![Order::SellAll { symbol: "UPRO".into() }]);
        assert!(plan(&c, &st, Some(true), &none, &Book::default(), day(6, 1)).orders.is_empty(), "within 5% of target");
        assert!(plan(&c, &st, None, &none, &Book::default(), day(6, 1)).orders.is_empty(), "no decision: no trade");
        // A $3,000 deposit gets invested.
        let p = plan(&c, &state(13_000.0, &[("UPRO", 95.0, 100.0)]), Some(true), &none, &Book::default(), day(6, 1));
        assert_eq!(p.orders, vec![Order::Buy { symbol: "UPRO".into(), qty: 32.0 }]);
    }

    #[test]
    fn harvests_losses_into_the_twin_and_respects_wash_sales() {
        let none = BTreeMap::new();
        let c = ManagerConfig::default();
        // Bought 95 UPRO at 120 in March, now 100: a $1,900 loss.
        let b = book(&[("UPRO", true, 95.0, 120.0, 3, 2)]);
        let st = state(9_500.0, &[("UPRO", 95.0, 100.0)]);
        let p = plan(&c, &st, Some(true), &none, &b, day(6, 1));
        assert_eq!(p.orders, vec![Order::SellAll { symbol: "UPRO".into() }, Order::Buy { symbol: "SPXL".into(), qty: 46.0 }]); // 98% of $9,500 / $200
        // Bought within 30 days: no harvest.
        assert!(!plan(&c, &st, Some(true), &none, &b, day(3, 20)).orders.iter().any(|o| matches!(o, Order::SellAll { .. })));
        // After UPRO was sold at a loss, a fresh entry buys SPXL, not UPRO.
        let sold = book(&[("UPRO", true, 95.0, 120.0, 3, 2), ("UPRO", false, 95.0, 100.0, 5, 20)]);
        let p = plan(&c, &state(9_500.0, &[]), Some(true), &none, &sold, day(6, 1));
        assert_eq!(p.orders, vec![Order::Buy { symbol: "SPXL".into(), qty: 46.0 }]);
    }

    #[test]
    fn trend_test() {
        assert_eq!(above_average(&[1.0, 2.0, 3.0], 3).map(|x| x.0), Some(true));
        assert_eq!(above_average(&[3.0, 2.0, 1.0], 3).map(|x| x.0), Some(false));
        assert!(above_average(&[1.0], 3).is_none());
    }
}
