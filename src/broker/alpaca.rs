//! Alpaca REST client (blocking) and a Broker on top of it.
//! Docs: https://docs.alpaca.markets/reference
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration as StdDuration, Instant};

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::{info, warn};

use super::{Broker, EntryOrder, Side};
use crate::models::{Bar, Event, SourceKind, ET};

const PAPER_URL: &str = "https://paper-api.alpaca.markets";
const LIVE_URL: &str = "https://api.alpaca.markets";
const DATA_URL: &str = "https://data.alpaca.markets";
pub const NEWS_STREAM_URL: &str = "wss://stream.data.alpaca.markets/v1beta1/news";

#[derive(Debug, thiserror::Error)]
#[error("Alpaca HTTP {status}: {body}")]
pub struct AlpacaError {
    pub status: StatusCode,
    pub body: String,
}

/// Order prices: whole cents from $1 up, up to 4 decimals below $1 (exchange tick sizes).
fn price_str(p: f64) -> String {
    if p >= 1.0 { format!("{p:.2}") } else { format!("{p:.4}") }
}

pub fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn parse_time(v: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(v.as_str()?).ok().map(|t| t.to_utc())
}

#[derive(Debug, Deserialize)]
pub struct Clock {
    pub is_open: bool,
    pub next_open: DateTime<Utc>,
    pub next_close: DateTime<Utc>,
}

#[derive(Clone)]
pub struct AlpacaClient {
    http: Client,
    trading_url: &'static str,
    feed: String,
    /// When the last market-data request was sent (free plan: ~200 requests/minute).
    last_data_call: Arc<Mutex<Instant>>,
}

const DATA_CALL_SPACING: StdDuration = StdDuration::from_millis(320);

impl AlpacaClient {
    pub fn new(key: &str, secret: &str, live: bool, feed: &str) -> Result<Self> {
        let mut h = HeaderMap::new();
        h.insert("APCA-API-KEY-ID", HeaderValue::from_str(key)?);
        h.insert("APCA-API-SECRET-KEY", HeaderValue::from_str(secret)?);
        Ok(Self {
            http: Client::builder().default_headers(h).timeout(StdDuration::from_secs(20)).build()?,
            trading_url: if live { LIVE_URL } else { PAPER_URL },
            feed: feed.to_string(),
            last_data_call: Arc::new(Mutex::new(Instant::now() - DATA_CALL_SPACING)),
        })
    }

    /// Sends a request. Only GETs are retried: retrying an order could submit it twice.
    fn call(&self, build: impl Fn(&Client) -> RequestBuilder, retry: bool) -> Result<Option<Value>> {
        let attempts = if retry { 5 } else { 1 };
        let mut last_err = anyhow!("no attempt made");
        for attempt in 0..attempts {
            let mut limited = false;
            match build(&self.http).send() {
                Ok(resp) => {
                    let status = resp.status();
                    let body = resp.text().unwrap_or_default();
                    if status.is_success() {
                        return Ok(if body.trim().is_empty() { None } else { Some(serde_json::from_str(&body)?) });
                    }
                    let err = AlpacaError { status, body };
                    if retry && (status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()) {
                        limited = status == StatusCode::TOO_MANY_REQUESTS;
                        last_err = err.into();
                    } else {
                        return Err(err.into());
                    }
                }
                Err(e) => last_err = e.into(),
            }
            if attempt + 1 < attempts {
                sleep(if limited { StdDuration::from_secs(10 * (attempt as u64 + 1)) } else { StdDuration::from_secs(1 << attempt) });
            }
        }
        Err(last_err)
    }

    fn get(&self, url: &str, query: &[(&str, String)]) -> Result<Value> {
        if url.starts_with(DATA_URL) {
            let mut last = self.last_data_call.lock().unwrap_or_else(|e| e.into_inner());
            let wait = DATA_CALL_SPACING.saturating_sub(last.elapsed());
            if !wait.is_zero() {
                sleep(wait);
            }
            *last = Instant::now();
        }
        self.call(|c| c.get(url).query(query), true)?.ok_or_else(|| anyhow!("empty response from {url}"))
    }

    fn get_opt(&self, url: &str) -> Result<Option<Value>> {
        match self.call(|c| c.get(url), true) {
            Err(e) if e.downcast_ref::<AlpacaError>().is_some_and(|a| a.status == StatusCode::NOT_FOUND) => Ok(None),
            other => other,
        }
    }

    pub fn is_live(&self) -> bool {
        self.trading_url == LIVE_URL
    }

    // ---- trading API -------------------------------------------------------------
    pub fn account(&self) -> Result<Value> {
        self.get(&format!("{}/v2/account", self.trading_url), &[])
    }

    pub fn clock(&self) -> Result<Clock> {
        Ok(serde_json::from_value(self.get(&format!("{}/v2/clock", self.trading_url), &[])?)?)
    }

    pub fn positions(&self) -> Result<Vec<Value>> {
        Ok(serde_json::from_value(self.get(&format!("{}/v2/positions", self.trading_url), &[])?)?)
    }

    pub fn position(&self, symbol: &str) -> Result<Option<Value>> {
        self.get_opt(&format!("{}/v2/positions/{symbol}", self.trading_url))
    }

    /// Asset details: tradable, shortable, easy_to_borrow, fractionable, ...
    pub fn asset(&self, symbol: &str) -> Result<Option<Value>> {
        self.get_opt(&format!("{}/v2/assets/{symbol}", self.trading_url))
    }

    pub fn submit_order(&self, order: &Value) -> Result<Value> {
        let url = format!("{}/v2/orders", self.trading_url);
        self.call(|c| c.post(&url).json(order), false)?.ok_or_else(|| anyhow!("empty order response"))
    }

    pub fn order(&self, id: &str) -> Result<Value> {
        self.get(&format!("{}/v2/orders/{id}", self.trading_url), &[])
    }

    pub fn open_orders(&self, symbol: &str) -> Result<Vec<Value>> {
        let q = [("status", "open".to_string()), ("symbols", symbol.to_string()), ("nested", "false".to_string())];
        Ok(serde_json::from_value(self.get(&format!("{}/v2/orders", self.trading_url), &q)?)?)
    }

/// Latest trade price and the previous session's close, keyed by symbol (stocks on the
    /// configured feed). Symbols with no data are left out.
    pub fn stock_snapshots(&self, symbols: &[String]) -> Result<HashMap<String, (f64, f64)>> {
        if symbols.is_empty() {
            return Ok(HashMap::new());
        }
        let v = self.get(&format!("{DATA_URL}/v2/stocks/snapshots"), &[("symbols", symbols.join(",")), ("feed", self.feed.clone())])?;
        Ok(parse_snapshots(&v))
    }

    /// Same for crypto pairs (BTC/USD); "previous close" is the prior UTC day's close.
    pub fn crypto_snapshots(&self, symbols: &[String]) -> Result<HashMap<String, (f64, f64)>> {
        if symbols.is_empty() {
            return Ok(HashMap::new());
        }
        let v = self.get(&format!("{DATA_URL}/v1beta3/crypto/us/snapshots"), &[("symbols", symbols.join(","))])?;
        Ok(parse_snapshots(&v["snapshots"]))
    }

    /// Every open order, all symbols.
    pub fn all_open_orders(&self) -> Result<Vec<Value>> {
        let q = [("status", "open".to_string()), ("nested", "false".to_string()), ("limit", "200".to_string())];
        Ok(serde_json::from_value(self.get(&format!("{}/v2/orders", self.trading_url), &q)?)?)
    }

    pub fn cancel_order(&self, id: &str) -> Result<()> {
        let url = format!("{}/v2/orders/{id}", self.trading_url);
        match self.call(|c| c.delete(&url), false) {
            // 404/422: already filled or already canceled.
            Err(e) if e.downcast_ref::<AlpacaError>().is_some_and(|a| a.status == 404 || a.status == 422) => Ok(()),
            other => other.map(|_| ()),
        }
    }

    pub fn close_position(&self, symbol: &str) -> Result<()> {
        let url = format!("{}/v2/positions/{symbol}", self.trading_url);
        match self.call(|c| c.delete(&url), false) {
            Err(e) if e.downcast_ref::<AlpacaError>().is_some_and(|a| a.status == 404) => Ok(()),
            other => other.map(|_| ()),
        }
    }

    /// Account activities of the given types (e.g. "FILL", "DIV,INT"), oldest first, all pages.
    pub fn activities(&self, types: &str, after: Option<DateTime<Utc>>) -> Result<Vec<Value>> {
        let url = format!("{}/v2/account/activities", self.trading_url);
        let mut out: Vec<Value> = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut q = vec![("activity_types", types.to_string()), ("direction", "asc".to_string()), ("page_size", "100".to_string())];
            if let Some(a) = after {
                q.push(("after", a.to_rfc3339()));
            }
            if let Some(t) = &token {
                q.push(("page_token", t.clone()));
            }
            let page: Vec<Value> = serde_json::from_value(self.get(&url, &q)?)?;
            let n = page.len();
            token = page.last().and_then(|a| a["id"].as_str()).map(String::from);
            out.extend(page);
            if n < 100 || token.is_none() {
                return Ok(out);
            }
        }
    }

    /// Daily account value and cumulative profit (deposits and withdrawals excluded) for
    /// the last `period` (e.g. "1A" = one year).
    pub fn portfolio_history(&self, period: &str) -> Result<Value> {
        let q = [("period", period.to_string()), ("timeframe", "1D".to_string())];
        self.get(&format!("{}/v2/account/portfolio/history", self.trading_url), &q)
    }

    /// Daily crypto bars (UTC days), e.g. "BTC/USD". Includes the current, unfinished day.
    pub fn crypto_daily(&self, symbols: &[String], start: DateTime<Utc>, end: DateTime<Utc>) -> Result<HashMap<String, Vec<Bar>>> {
        let url = format!("{DATA_URL}/v1beta3/crypto/us/bars");
        let mut out: HashMap<String, Vec<Bar>> = HashMap::new();
        let mut token: Option<String> = None;
        loop {
            let mut q = vec![
                ("symbols", symbols.join(",")),
                ("timeframe", "1Day".to_string()),
                ("start", start.to_rfc3339()),
                ("end", end.to_rfc3339()),
                ("limit", "10000".to_string()),
            ];
            if let Some(t) = &token {
                q.push(("page_token", t.clone()));
            }
            let v = self.get(&url, &q)?;
            if let Some(map) = v["bars"].as_object() {
                for (sym, list) in map {
                    for b in list.as_array().into_iter().flatten() {
                        let ts = b["t"].as_str().and_then(|t| DateTime::parse_from_rfc3339(t).ok());
                        if let Some(ts) = ts {
                            out.entry(sym.clone()).or_default().push(Bar {
                                ts: ts.with_timezone(&ET),
                                open: b["o"].as_f64().unwrap_or(0.0),
                                high: b["h"].as_f64().unwrap_or(0.0),
                                low: b["l"].as_f64().unwrap_or(0.0),
                                close: b["c"].as_f64().unwrap_or(0.0),
                                volume: b["v"].as_f64().unwrap_or(0.0),
                            });
                        }
                    }
                }
            }
            token = v["next_page_token"].as_str().map(String::from);
            if token.is_none() {
                return Ok(out);
            }
        }
    }

    // ---- market data API ---------------------------------------------------------
    /// 1-minute bars from the configured feed, all pages.
    pub fn bars(&self, symbols: &[String], start: DateTime<Utc>, end: DateTime<Utc>) -> Result<HashMap<String, Vec<Bar>>> {
        self.bars_tf(symbols, "1Min", start, end, &self.feed.clone())
    }

    /// The configured real-time feed (iex or sip).
    pub fn feed(&self) -> &str {
        &self.feed
    }

    /// Bars of any timeframe ("1Min", "5Min", "1Day") from a given feed, all pages.
    pub fn bars_tf(&self, symbols: &[String], timeframe: &str, start: DateTime<Utc>, end: DateTime<Utc>, feed: &str) -> Result<HashMap<String, Vec<Bar>>> {
        self.bars_adjusted(symbols, timeframe, start, end, feed, "raw")
    }

    /// Bars with a price adjustment: "raw", "split", "dividend" or "all".
    /// "all" back-adjusts for splits and dividends, so returns include dividends.
    pub fn bars_adjusted(
        &self,
        symbols: &[String],
        timeframe: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        feed: &str,
        adjustment: &str,
    ) -> Result<HashMap<String, Vec<Bar>>> {
        let mut out: HashMap<String, Vec<Bar>> = symbols.iter().map(|s| (s.clone(), Vec::new())).collect();
        let mut token: Option<String> = None;
        loop {
            let mut q = vec![
                ("symbols", symbols.join(",")),
                ("timeframe", timeframe.into()),
                ("start", iso(start)),
                ("end", iso(end)),
                ("limit", "10000".into()),
                ("feed", feed.to_string()),
                ("adjustment", adjustment.to_string()),
            ];
            if let Some(t) = &token {
                q.push(("page_token", t.clone()));
            }
            let data = self.get(&format!("{DATA_URL}/v2/stocks/bars"), &q)?;
            if let Some(map) = data["bars"].as_object() {
                for (sym, rows) in map {
                    let list = out.entry(sym.clone()).or_default();
                    for r in rows.as_array().into_iter().flatten() {
                        let Some(ts) = parse_time(&r["t"]) else { continue };
                        list.push(Bar {
                            ts: ts.with_timezone(&ET),
                            open: r["o"].as_f64().unwrap_or(0.0),
                            high: r["h"].as_f64().unwrap_or(0.0),
                            low: r["l"].as_f64().unwrap_or(0.0),
                            close: r["c"].as_f64().unwrap_or(0.0),
                            volume: r["v"].as_f64().unwrap_or(0.0),
                        });
                    }
                }
            }
            token = data["next_page_token"].as_str().map(String::from);
            if token.is_none() {
                return Ok(out);
            }
        }
    }

    /// Every US-listed equity symbol (no OTC), including inactive (delisted) ones so
    /// backtests aren't limited to survivors. Returns (symbol, is_active).
    pub fn all_equity_symbols(&self) -> Result<Vec<(String, bool)>> {
        let mut out = Vec::new();
        for status in ["active", "inactive"] {
            let q = [("status", status.to_string()), ("asset_class", "us_equity".to_string())];
            let assets = self.get(&format!("{}/v2/assets", self.trading_url), &q)?;
            out.extend(
                assets
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|a| a["exchange"].as_str().is_some_and(|e| e != "OTC" && e != "CRYPTO"))
                    .filter_map(|a| a["symbol"].as_str().map(String::from))
                    .filter(|s| s.chars().all(|c| c.is_ascii_uppercase()))
                    .map(|s| (s, status == "active")),
            );
        }
        out.sort();
        out.dedup_by(|a, b| a.0 == b.0);
        Ok(out)
    }

    /// Historical news (Benzinga) for the given symbols, oldest first, all pages.
    pub fn news(&self, symbols: &[String], start: DateTime<Utc>, end: DateTime<Utc>, lag: chrono::Duration) -> Result<Vec<Event>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut q = vec![
                ("symbols", symbols.join(",")),
                ("start", iso(start)),
                ("end", iso(end)),
                ("limit", "50".into()),
                ("sort", "asc".into()),
                ("include_content", "false".into()),
            ];
            if let Some(t) = &token {
                q.push(("page_token", t.clone()));
            }
            let data = self.get(&format!("{DATA_URL}/v1beta1/news"), &q)?;
            out.extend(data["news"].as_array().into_iter().flatten().filter_map(|n| news_event(n, lag)));
            token = data["next_page_token"].as_str().map(String::from);
            if token.is_none() {
                return Ok(out);
            }
        }
    }
}

/// Converts one Alpaca news object (REST or stream) into an Event.
pub fn news_event(n: &Value, lag: chrono::Duration) -> Option<Event> {
    let published = parse_time(&n["created_at"])?;
    let headline = n["headline"].as_str().unwrap_or("");
    let summary = n["summary"].as_str().unwrap_or("");
    Some(Event {
        source: SourceKind::AlpacaNews,
        id: n["id"].to_string().trim_matches('"').to_string(),
        author: n["author"].as_str().unwrap_or("").to_string(),
        text: if summary.is_empty() { headline.to_string() } else { format!("{headline}. {summary}") },
        symbols: n["symbols"].as_array().into_iter().flatten().filter_map(|s| s.as_str().map(String::from)).collect(),
        published_at: published,
        available_at: published + lag,
        url: n["url"].as_str().unwrap_or("").to_string(),
    })
}

/// Broker backed by Alpaca. Entries are bracket orders, so the stop and target live on
/// Alpaca's servers and keep protecting the position if this process dies.
pub struct AlpacaBroker {
    pub client: AlpacaClient,
    /// Positions this broker must never see or close (the slow strategy's holdings).
    pub ignore: Vec<String>,
    /// Last excluded_value() reading, refreshed at most every 30 s to spare the API.
    pub excluded_cache: Option<(Instant, f64)>,
}

impl Broker for AlpacaBroker {
    fn on_bar(&mut self, _symbol: &str, _bar: &Bar) {}

    fn equity(&mut self) -> Result<f64> {
        let a = self.client.account()?;
        a["equity"].as_str().and_then(|s| s.parse().ok()).ok_or_else(|| anyhow!("no equity in account response"))
    }

    fn position_qty(&mut self, symbol: &str) -> Result<i64> {
        Ok(self.client.position(symbol)?.and_then(|p| p["qty"].as_str()?.parse::<f64>().ok()).map_or(0, |q| q as i64))
    }

    fn excluded_value(&mut self) -> Result<f64> {
        if self.ignore.is_empty() {
            return Ok(0.0);
        }
        if let Some((at, v)) = self.excluded_cache
            && at.elapsed() < StdDuration::from_secs(30)
        {
            return Ok(v);
        }
        let v: f64 = self
            .client
            .positions()?
            .iter()
            .filter(|p| p["symbol"].as_str().is_some_and(|s| self.ignore.iter().any(|i| i == s)))
            .filter_map(|p| p["market_value"].as_str()?.parse::<f64>().ok())
            .sum();
        self.excluded_cache = Some((Instant::now(), v));
        Ok(v)
    }

    fn open_symbols(&mut self) -> Result<Vec<String>> {
        Ok(self
            .client
            .positions()?
            .iter()
            .filter_map(|p| p["symbol"].as_str().map(String::from))
            .filter(|s| !self.ignore.contains(s))
            .collect())
    }

    fn enter(&mut self, o: EntryOrder) -> Result<()> {
        if o.side == Side::Short {
            // Only easy-to-borrow stocks: no locate or borrow fees, and Alpaca rejects the rest.
            let asset = self.client.asset(&o.symbol)?.unwrap_or_default();
            if asset["shortable"] != true || asset["easy_to_borrow"] != true {
                info!("{} isn't easy to borrow: short skipped", o.symbol);
                return Ok(());
            }
        }
        let side = if o.side == Side::Short { "sell" } else { "buy" };
        let (o_side_short, ref_price, symbol, qty) = (o.side == Side::Short, o.ref_price, o.symbol.clone(), o.qty);
        let mut order = json!({
            "symbol": o.symbol, "qty": o.qty.to_string(), "side": side,
            "type": "market", "time_in_force": "day",
        });
        match (o.stop, o.target) {
            (Some(stop), Some(target)) => {
                order["order_class"] = json!("bracket");
                order["stop_loss"] = json!({ "stop_price": price_str(stop) });
                order["take_profit"] = json!({ "limit_price": price_str(target) });
            }
            (Some(stop), None) => {
                order["order_class"] = json!("oto");
                order["stop_loss"] = json!({ "stop_price": price_str(stop) });
            }
            _ => bail!("refusing to send an entry without a stop"),
        }
        let res = self.client.submit_order(&order)?;
        let id = res["id"].as_str().unwrap_or_default().to_string();
        info!("submitted {order}");
        // Wait briefly for the fill so the next bar sees the position.
        let deadline = Instant::now() + StdDuration::from_secs(10);
        while Instant::now() < deadline {
            let o = self.client.order(&id)?;
            let status = o["status"].as_str().unwrap_or("");
            if status == "filled" {
                // Slippage against the price when the signal fired; positive = worse for us.
                let fill: f64 = o["filled_avg_price"].as_str().and_then(|p| p.parse().ok()).unwrap_or(0.0);
                let dir = if o_side_short { -1.0 } else { 1.0 };
                let bps = if ref_price > 0.0 { (fill - ref_price) / ref_price * 1e4 * dir } else { 0.0 };
                info!("FILL {symbol} {side} {qty} signal {ref_price:.4} filled {fill:.4} slippage {bps:+.1} bps");
                crate::notify::send(crate::notify::Kind::DayTrade, &format!("Day trade: {side} {qty} {symbol}"), &format!("filled at {fill:.2} (signal {ref_price:.2}, slippage {bps:+.1} bps)"));
                return Ok(());
            }
            if matches!(status, "canceled" | "rejected" | "expired") {
                info!("order {id} {status}");
                return Ok(());
            }
            sleep(StdDuration::from_millis(500));
        }
        warn!("order {id} not filled after 10s");
        Ok(())
    }

    fn close(&mut self, symbol: &str, reason: &str) -> Result<()> {
        // Bracket legs hold the shares: cancel them first and wait for the cancels.
        for o in self.client.open_orders(symbol)? {
            if let Some(id) = o["id"].as_str() {
                self.client.cancel_order(id)?;
            }
        }
        let deadline = Instant::now() + StdDuration::from_secs(10);
        while !self.client.open_orders(symbol)?.is_empty() && Instant::now() < deadline {
            sleep(StdDuration::from_millis(500));
        }
        self.client.close_position(symbol)?;
        info!("closed {symbol} ({reason})");
        Ok(())
    }
}

/// (last price, previous close) per symbol from a snapshots response. Prefers the latest
/// trade; falls back to today's daily bar.
fn parse_snapshots(v: &Value) -> HashMap<String, (f64, f64)> {
    let mut out = HashMap::new();
    if let Some(m) = v.as_object() {
        for (sym, snap) in m {
            let last = snap["latestTrade"]["p"].as_f64().or_else(|| snap["dailyBar"]["c"].as_f64());
            let prev = snap["prevDailyBar"]["c"].as_f64();
            if let (Some(l), Some(p)) = (last, prev)
                && p > 0.0
            {
                out.insert(sym.clone(), (l, p));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_news_object() {
        let n = json!({"id": 24843171, "headline": "Acme beats estimates", "summary": "", "author": "Benzinga",
            "created_at": "2026-12-07T15:00:00Z", "symbols": ["ACME"], "url": "https://x"});
        let e = news_event(&n, chrono::Duration::minutes(1)).unwrap();
        assert_eq!(e.id, "24843171");
        assert_eq!(e.text, "Acme beats estimates");
        assert_eq!((e.available_at - e.published_at).num_minutes(), 1);
    }
}

