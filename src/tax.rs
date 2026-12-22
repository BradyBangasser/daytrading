//! Tax lots rebuilt from the broker's fill history: first in, first out; short- vs
//! long-term gains; dividends and interest; wash-sale checks for loss harvesting.
//!
//! This is an estimate for planning, not tax advice: it ignores the wash-sale basis
//! adjustment itself (the manager avoids triggering one), the $3,000 yearly limit on
//! deducting net losses, crypto fees paid in coin, and state rules.

use std::collections::{BTreeMap, VecDeque};

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;

/// Days a position must be held for a long-term gain (more than one year).
pub const LONG_TERM_DAYS: i64 = 365;
/// The wash-sale window on either side of a loss sale.
pub const WASH_DAYS: i64 = 30;

/// "BTC/USD" and "BTCUSD" are the same holding.
pub fn norm(symbol: &str) -> String {
    symbol.replace('/', "")
}

#[derive(Clone, Debug)]
pub struct Fill {
    pub symbol: String,
    pub buy: bool,
    pub qty: f64,
    pub price: f64,
    pub time: DateTime<Utc>,
}

/// An open purchase (qty > 0) or short sale (qty < 0) not yet closed.
#[derive(Clone, Debug)]
pub struct Lot {
    pub qty: f64,
    pub price: f64,
    pub opened: NaiveDate,
}

#[derive(Clone, Debug)]
pub struct Realized {
    pub symbol: String,
    pub gain: f64,
    pub opened: NaiveDate,
    pub closed: NaiveDate,
}

impl Realized {
    pub fn long_term(&self) -> bool {
        (self.closed - self.opened).num_days() > LONG_TERM_DAYS
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct YearTotals {
    pub short_term: f64,
    pub long_term: f64,
    /// Dividends and interest (taxed as ordinary income here).
    pub income: f64,
}

impl YearTotals {
    /// Estimated tax: net capital gains (losses offset short-term first) plus income.
    /// A net capital loss gives no tax on gains (and, in reality, a carryforward).
    pub fn estimate(&self, short_rate: f64, long_rate: f64) -> f64 {
        let net = self.short_term + self.long_term;
        let gains_tax = if net <= 0.0 {
            0.0
        } else if self.short_term >= 0.0 && self.long_term >= 0.0 {
            self.short_term * short_rate + self.long_term * long_rate
        } else if self.short_term < 0.0 {
            net * long_rate // short-term losses offset long-term gains
        } else {
            net * short_rate // long-term losses offset short-term gains
        };
        gains_tax + self.income * short_rate
    }
}

#[derive(Clone, Debug, Default)]
pub struct Book {
    pub open: BTreeMap<String, VecDeque<Lot>>,
    pub realized: Vec<Realized>,
    pub income: Vec<(NaiveDate, f64)>,
    /// Last purchase date per symbol (for the wash-sale look-back).
    pub last_buy: BTreeMap<String, NaiveDate>,
}

impl Book {
    /// Apply fills oldest first, matching closes against the oldest open lots.
    pub fn from_fills(fills: &[Fill]) -> Self {
        let mut book = Book::default();
        let mut sorted: Vec<&Fill> = fills.iter().collect();
        sorted.sort_by_key(|f| f.time);
        for f in sorted {
            book.apply(f);
        }
        book
    }

    fn apply(&mut self, f: &Fill) {
        let sym = norm(&f.symbol);
        let day = f.time.date_naive();
        if f.buy {
            self.last_buy.insert(sym.clone(), day);
        }
        let sign = if f.buy { 1.0 } else { -1.0 };
        let lots = self.open.entry(sym.clone()).or_default();
        let mut left = f.qty;
        // Close opposite-signed lots first (a sale closes purchases, a buy covers shorts).
        while left > 1e-12 {
            let Some(front) = lots.front_mut() else { break };
            if front.qty * sign >= 0.0 {
                break;
            }
            let take = left.min(front.qty.abs());
            // Long lot sold: (sell - cost). Short lot covered: (short price - buy price).
            let gain = take * (f.price - front.price) * -sign;
            self.realized.push(Realized { symbol: sym.clone(), gain, opened: front.opened, closed: day });
            front.qty += take * sign;
            left -= take;
            if front.qty.abs() < 1e-12 {
                lots.pop_front();
            }
        }
        if left > 1e-12 {
            lots.push_back(Lot { qty: left * sign, price: f.price, opened: day });
        }
        if lots.is_empty() {
            self.open.remove(&sym);
        }
    }

    pub fn add_income(&mut self, day: NaiveDate, amount: f64) {
        self.income.push((day, amount));
    }

    pub fn year(&self, year: i32) -> YearTotals {
        use chrono::Datelike;
        let mut t = YearTotals::default();
        for r in self.realized.iter().filter(|r| r.closed.year() == year) {
            if r.long_term() {
                t.long_term += r.gain;
            } else {
                t.short_term += r.gain;
            }
        }
        t.income = self.income.iter().filter(|(d, _)| d.year() == year).map(|(_, a)| a).sum();
        t
    }

    /// Unrealized gain and cost basis of the open lots of `symbol` at `price`.
    pub fn unrealized(&self, symbol: &str, price: f64) -> (f64, f64) {
        self.open.get(&norm(symbol)).map_or((0.0, 0.0), |lots| {
            lots.iter().fold((0.0, 0.0), |(g, c), l| (g + l.qty * (price - l.price), c + (l.qty * l.price).abs()))
        })
    }

    /// Sold at a loss within the last `days`: buying it back now would be a wash sale.
    pub fn loss_sale_within(&self, symbol: &str, today: NaiveDate, days: i64) -> bool {
        let s = norm(symbol);
        self.realized.iter().any(|r| r.symbol == s && r.gain < 0.0 && (today - r.closed).num_days() <= days)
    }

    /// Bought within the last `days`: selling it at a loss now would be a wash sale.
    pub fn bought_within(&self, symbol: &str, today: NaiveDate, days: i64) -> bool {
        self.last_buy.get(&norm(symbol)).is_some_and(|d| (today - *d).num_days() <= days)
    }

    /// Days until the oldest open lot of `symbol` turns long-term (0 if already).
    pub fn days_to_long_term(&self, symbol: &str, today: NaiveDate) -> Option<i64> {
        let lot = self.open.get(&norm(symbol))?.front()?;
        Some((LONG_TERM_DAYS + 1 - (today - lot.opened).num_days()).max(0))
    }
}

fn num(v: &Value) -> Option<f64> {
    v.as_str().and_then(|s| s.parse().ok()).or_else(|| v.as_f64())
}

/// Fills from Alpaca's FILL activities (equities and crypto).
pub fn parse_fills(activities: &[Value]) -> Vec<Fill> {
    activities
        .iter()
        .filter_map(|a| {
            let side = a["side"].as_str()?;
            Some(Fill {
                symbol: a["symbol"].as_str()?.to_string(),
                buy: side.starts_with("buy"),
                qty: num(&a["qty"])?,
                price: num(&a["price"])?,
                time: DateTime::parse_from_rfc3339(a["transaction_time"].as_str()?).ok()?.with_timezone(&Utc),
            })
        })
        .collect()
}

/// Dividends and interest from Alpaca's DIV*/INT* activities: (date, net amount).
pub fn parse_income(activities: &[Value]) -> Vec<(NaiveDate, f64)> {
    activities
        .iter()
        .filter(|a| a["activity_type"].as_str().is_some_and(|t| t.starts_with("DIV") || t.starts_with("INT")))
        .filter_map(|a| Some((NaiveDate::parse_from_str(a["date"].as_str()?.get(..10)?, "%Y-%m-%d").ok()?, num(&a["net_amount"])?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn fill(sym: &str, buy: bool, qty: f64, price: f64, y: i32, m: u32, d: u32) -> Fill {
        Fill { symbol: sym.into(), buy, qty, price, time: Utc.with_ymd_and_hms(y, m, d, 15, 0, 0).unwrap() }
    }

    #[test]
    fn fifo_splits_short_and_long_term() {
        let book = Book::from_fills(&[
            fill("UPRO", true, 10.0, 50.0, 2024, 1, 2),
            fill("UPRO", true, 10.0, 60.0, 2025, 6, 2),
            fill("UPRO", false, 15.0, 70.0, 2025, 7, 1), // 10 long-term at +20, 5 short-term at +10
        ]);
        let y = book.year(2025);
        assert!((y.long_term - 200.0).abs() < 1e-9);
        assert!((y.short_term - 50.0).abs() < 1e-9);
        // 5 shares left at 60.
        let (g, c) = book.unrealized("UPRO", 64.0);
        assert!((g - 20.0).abs() < 1e-9 && (c - 300.0).abs() < 1e-9);
        assert!((y.estimate(0.24, 0.15) - (50.0 * 0.24 + 200.0 * 0.15)).abs() < 1e-9);
    }

    #[test]
    fn losses_offset_and_crypto_symbols_match() {
        let book = Book::from_fills(&[
            fill("BTC/USD", true, 0.1, 50_000.0, 2026, 1, 5),
            fill("BTCUSD", false, 0.1, 40_000.0, 2026, 3, 5), // -1000 short-term
            fill("SPY", true, 1.0, 400.0, 2024, 1, 2),
            fill("SPY", false, 1.0, 600.0, 2026, 3, 5), // +200 long-term
        ]);
        let y = book.year(2026);
        assert!((y.short_term + 1000.0).abs() < 1e-9 && (y.long_term - 200.0).abs() < 1e-9);
        assert_eq!(y.estimate(0.24, 0.15), 0.0, "net loss: no tax");
        assert!(book.open.is_empty());
    }

    #[test]
    fn shorts_are_covered_by_buys() {
        let book = Book::from_fills(&[fill("TSLA", false, 2.0, 300.0, 2026, 2, 2), fill("TSLA", true, 2.0, 280.0, 2026, 2, 2)]);
        assert!((book.year(2026).short_term - 40.0).abs() < 1e-9);
        assert!(book.open.is_empty());
    }

    #[test]
    fn wash_sale_windows() {
        let book = Book::from_fills(&[fill("UPRO", true, 10.0, 80.0, 2026, 3, 1), fill("UPRO", false, 10.0, 70.0, 2026, 4, 15)]);
        let d = |m, d| NaiveDate::from_ymd_opt(2026, m, d).unwrap();
        assert!(book.loss_sale_within("UPRO", d(5, 10), WASH_DAYS));
        assert!(!book.loss_sale_within("UPRO", d(5, 20), WASH_DAYS));
        assert!(book.bought_within("UPRO", d(3, 25), WASH_DAYS));
        assert!(!book.bought_within("UPRO", d(4, 15), WASH_DAYS));
    }

    #[test]
    fn parses_alpaca_activities() {
        let acts: Vec<Value> = serde_json::from_str(
            r#"[{"activity_type":"FILL","symbol":"UPRO","side":"buy","qty":"3","price":"95.5","transaction_time":"2026-12-14T14:30:01.5Z"},
                {"activity_type":"DIV","symbol":"UPRO","net_amount":"1.25","date":"2026-12-20"},
                {"activity_type":"INT","net_amount":"4.10","date":"2026-12-31"}]"#,
        )
        .unwrap();
        let f = parse_fills(&acts);
        assert_eq!(f.len(), 1);
        assert!(f[0].buy && (f[0].qty - 3.0).abs() < 1e-9);
        assert_eq!(parse_income(&acts).len(), 2);
    }
}
