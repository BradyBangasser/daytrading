//! SQLite storage: cached bars, events (news/posts), congressional trades, and logs of
//! live signals and strategy-selection decisions.
use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use rusqlite::{params, Connection, OptionalExtension};

use crate::engine::SignalRecord;

/// (id, unix time, kind, title, body, priority)
pub type NotificationRow = (i64, i64, String, String, String, u8);
use crate::learn::selector::Choice;
use crate::history::{DaySummary, Ohlcv};
use crate::models::{Bar, CongressTrade, Event, SourceKind, ET};

/// Which minute bars: `Signal` = the configured real-time feed the strategies see (IEX on
/// the free plan); `Exec` = consolidated SIP bars, used by backtests for fills and stops,
/// since real orders trade against the whole market.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarTable {
    Signal,
    Exec,
}

impl BarTable {
    fn name(self) -> &'static str {
        match self {
            BarTable::Signal => "bars",
            BarTable::Exec => "sip_bars",
        }
    }
}

pub struct Store {
    conn: Connection,
}

#[derive(Clone, Copy, Debug)]
pub enum DayTable {
    /// Whole-session OHLCV per symbol per day.
    Daily,
    /// The 9:30-9:35 bar per symbol per day.
    Open5,
    /// Whole-session OHLCV adjusted for splits and dividends (slow strategies).
    Adjusted,
    /// Whole-session OHLCV for every stock, adjusted for splits only (penny-stock study).
    SplitAdj,
}

impl DayTable {
    fn name(self) -> &'static str {
        match self {
            DayTable::Daily => "daily_bars",
            DayTable::Open5 => "open_bars",
            DayTable::Adjusted => "adj_daily_bars",
            DayTable::SplitAdj => "split_daily_bars",
        }
    }
}

fn utc(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap_or_default()
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA busy_timeout=30000;
             CREATE TABLE IF NOT EXISTS bars (
                symbol TEXT NOT NULL, ts INTEGER NOT NULL,
                open REAL, high REAL, low REAL, close REAL, volume REAL,
                PRIMARY KEY (symbol, ts));
             CREATE TABLE IF NOT EXISTS sip_bars (
                symbol TEXT NOT NULL, ts INTEGER NOT NULL,
                open REAL, high REAL, low REAL, close REAL, volume REAL,
                PRIMARY KEY (symbol, ts));
             CREATE TABLE IF NOT EXISTS events (
                source TEXT NOT NULL, id TEXT NOT NULL, author TEXT, text TEXT, symbols TEXT,
                published_at INTEGER NOT NULL, available_at INTEGER NOT NULL, url TEXT,
                PRIMARY KEY (source, id));
             CREATE INDEX IF NOT EXISTS events_available ON events(available_at);
             CREATE TABLE IF NOT EXISTS congress_trades (
                id TEXT PRIMARY KEY, member TEXT, symbol TEXT, is_buy INTEGER,
                amount_low REAL, amount_high REAL, transaction_date TEXT, disclosure_date TEXT);
             CREATE TABLE IF NOT EXISTS signals (
                ts TEXT, symbol TEXT, strategy TEXT, reason TEXT, features TEXT,
                win_probability REAL, taken INTEGER, qty INTEGER, mode TEXT);
             CREATE TABLE IF NOT EXISTS decisions (
                day TEXT, symbol TEXT, strategy TEXT, score REAL, trades INTEGER, mean_r REAL, ranking TEXT,
                PRIMARY KEY (day, symbol));
             CREATE TABLE IF NOT EXISTS daily_bars (
                symbol TEXT NOT NULL, day TEXT NOT NULL,
                open REAL, high REAL, low REAL, close REAL, volume REAL,
                PRIMARY KEY (symbol, day));
             CREATE INDEX IF NOT EXISTS daily_bars_day ON daily_bars(day);
             CREATE TABLE IF NOT EXISTS open_bars (
                symbol TEXT NOT NULL, day TEXT NOT NULL,
                open REAL, high REAL, low REAL, close REAL, volume REAL,
                PRIMARY KEY (symbol, day));
             CREATE INDEX IF NOT EXISTS open_bars_day ON open_bars(day);
             CREATE TABLE IF NOT EXISTS adj_daily_bars (
                symbol TEXT NOT NULL, day TEXT NOT NULL,
                open REAL, high REAL, low REAL, close REAL, volume REAL,
                PRIMARY KEY (symbol, day));
             CREATE TABLE IF NOT EXISTS split_daily_bars (
                symbol TEXT NOT NULL, day TEXT NOT NULL,
                open REAL, high REAL, low REAL, close REAL, volume REAL,
                PRIMARY KEY (symbol, day));
             CREATE TABLE IF NOT EXISTS gap_minute_bars (
                symbol TEXT NOT NULL, ts INTEGER NOT NULL,
                open REAL, high REAL, low REAL, close REAL, volume REAL,
                PRIMARY KEY (symbol, ts));
             CREATE TABLE IF NOT EXISTS screen_days (day TEXT PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS screen_minutes (symbol TEXT NOT NULL, day TEXT NOT NULL, PRIMARY KEY (symbol, day));
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE IF NOT EXISTS notifications (
                 id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, kind TEXT NOT NULL,
                 title TEXT NOT NULL, body TEXT NOT NULL, priority INTEGER NOT NULL, pushed INTEGER NOT NULL);",
        )?;
        Ok(Self { conn })
    }

    pub fn insert_bars(&mut self, symbol: &str, bars: &[Bar]) -> Result<usize> {
        self.insert_bars_in(BarTable::Signal, symbol, bars)
    }

    pub fn insert_bars_in(&mut self, table: BarTable, symbol: &str, bars: &[Bar]) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let mut n = 0;
        {
            let mut st = tx.prepare_cached(&format!("INSERT OR IGNORE INTO {} VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)", table.name()))?;
            for b in bars {
                n += st.execute(params![symbol, b.ts.timestamp(), b.open, b.high, b.low, b.close, b.volume])?;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    pub fn last_bar_time_in(&self, table: BarTable, symbol: &str) -> Result<Option<DateTime<Utc>>> {
        let t: Option<i64> = self.conn.query_row(&format!("SELECT MAX(ts) FROM {} WHERE symbol = ?1", table.name()), [symbol], |r| r.get(0))?;
        Ok(t.map(utc))
    }

    /// Trading days (US/Eastern) with at least one stored minute bar for `symbol`.
    pub fn bar_days(&self, symbol: &str) -> Result<std::collections::BTreeSet<NaiveDate>> {
        self.bar_days_in(BarTable::Signal, symbol)
    }

    pub fn bar_days_in(&self, table: BarTable, symbol: &str) -> Result<std::collections::BTreeSet<NaiveDate>> {
        let mut st = self.conn.prepare_cached(&format!("SELECT ts FROM {} WHERE symbol = ?1", table.name()))?;
        let rows = st.query_map([symbol], |r| r.get::<_, i64>(0))?;
        let mut out = std::collections::BTreeSet::new();
        for ts in rows {
            out.insert(utc(ts?).with_timezone(&ET).date_naive());
        }
        Ok(out)
    }

    pub fn first_bar_time_in(&self, table: BarTable, symbol: &str) -> Result<Option<DateTime<Utc>>> {
        let t: Option<i64> = self.conn.query_row(&format!("SELECT MIN(ts) FROM {} WHERE symbol = ?1", table.name()), [symbol], |r| r.get(0))?;
        Ok(t.map(utc))
    }

    pub fn load_bars(&self, symbol: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Bar>> {
        self.load_bars_in(BarTable::Signal, symbol, from, to)
    }

    pub fn load_bars_in(&self, table: BarTable, symbol: &str, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Bar>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT ts, open, high, low, close, volume FROM {} WHERE symbol = ?1 AND ts >= ?2 AND ts < ?3 ORDER BY ts",
            table.name()
        ))?;
        let rows = st.query_map(params![symbol, from.timestamp(), to.timestamp()], |r| {
            Ok(Bar {
                ts: utc(r.get(0)?).with_timezone(&ET),
                open: r.get(1)?,
                high: r.get(2)?,
                low: r.get(3)?,
                close: r.get(4)?,
                volume: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Split-adjusted minute bars of gapping stocks (penny study), kept apart from `bars`.
    pub fn insert_gap_minutes(&mut self, symbol: &str, bars: &[Bar]) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let mut n = 0;
        {
            let mut st = tx.prepare_cached("INSERT OR IGNORE INTO gap_minute_bars VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")?;
            for b in bars {
                n += st.execute(params![symbol, b.ts.timestamp(), b.open, b.high, b.low, b.close, b.volume])?;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    pub fn load_gap_minutes(&self, symbol: &str) -> Result<Vec<Bar>> {
        let mut st = self.conn.prepare_cached(
            "SELECT ts, open, high, low, close, volume FROM gap_minute_bars WHERE symbol = ?1 ORDER BY ts",
        )?;
        let rows = st.query_map([symbol], |r| {
            Ok(Bar {
                ts: utc(r.get(0)?).with_timezone(&ET),
                open: r.get(1)?,
                high: r.get(2)?,
                low: r.get(3)?,
                close: r.get(4)?,
                volume: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn insert_events(&mut self, events: &[Event]) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let mut n = 0;
        {
            let mut st = tx.prepare_cached("INSERT OR IGNORE INTO events VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)")?;
            for e in events {
                n += st.execute(params![
                    e.source.as_str(),
                    e.id,
                    e.author,
                    e.text,
                    e.symbols.join(","),
                    e.published_at.timestamp(),
                    e.available_at.timestamp(),
                    e.url
                ])?;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    pub fn last_event_time(&self, source: SourceKind) -> Result<Option<DateTime<Utc>>> {
        let t: Option<i64> =
            self.conn.query_row("SELECT MAX(published_at) FROM events WHERE source = ?1", [source.as_str()], |r| r.get(0))?;
        Ok(t.map(utc))
    }

    pub fn first_event_time(&self, source: SourceKind) -> Result<Option<DateTime<Utc>>> {
        let t: Option<i64> =
            self.conn.query_row("SELECT MIN(published_at) FROM events WHERE source = ?1", [source.as_str()], |r| r.get(0))?;
        Ok(t.map(utc))
    }

    /// Events that became available in [from, to).
    pub fn load_events(&self, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<Vec<Event>> {
        let mut st = self.conn.prepare_cached(
            "SELECT source, id, author, text, symbols, published_at, available_at, url FROM events
             WHERE available_at >= ?1 AND available_at < ?2 ORDER BY available_at",
        )?;
        let rows = st.query_map(params![from.timestamp(), to.timestamp()], |r| {
            let source: String = r.get(0)?;
            let symbols: String = r.get(4)?;
            Ok((source, Event {
                source: SourceKind::AlpacaNews,
                id: r.get(1)?,
                author: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                text: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                symbols: symbols.split(',').filter(|s| !s.is_empty()).map(String::from).collect(),
                published_at: utc(r.get(5)?),
                available_at: utc(r.get(6)?),
                url: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
            }))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (source, mut ev) = row?;
            if let Some(kind) = SourceKind::parse(&source) {
                ev.source = kind;
                out.push(ev);
            }
        }
        Ok(out)
    }

    pub fn recent_events(&self, limit: usize) -> Result<Vec<Event>> {
        let to = Utc::now() + chrono::Duration::days(1);
        let from: Option<i64> = self
            .conn
            .query_row(
                "SELECT available_at FROM events ORDER BY available_at DESC LIMIT 1 OFFSET ?1",
                [limit.saturating_sub(1) as i64],
                |r| r.get(0),
            )
            .optional()?;
        self.load_events(utc(from.unwrap_or(0)), to)
    }

    pub fn insert_congress(&mut self, trades: &[CongressTrade]) -> Result<usize> {
        let tx = self.conn.transaction()?;
        let mut n = 0;
        {
            let mut st = tx.prepare_cached("INSERT OR IGNORE INTO congress_trades VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)")?;
            for t in trades {
                n += st.execute(params![
                    t.id,
                    t.member,
                    t.symbol,
                    t.is_buy,
                    t.amount_low,
                    t.amount_high,
                    t.transaction_date.to_string(),
                    t.disclosure_date.to_string()
                ])?;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    pub fn load_congress(&self, since: NaiveDate) -> Result<Vec<CongressTrade>> {
        let mut st = self.conn.prepare_cached(
            "SELECT id, member, symbol, is_buy, amount_low, amount_high, transaction_date, disclosure_date
             FROM congress_trades WHERE disclosure_date >= ?1",
        )?;
        let rows = st.query_map([since.to_string()], |r| {
            let td: String = r.get(6)?;
            let dd: String = r.get(7)?;
            Ok(CongressTrade {
                id: r.get(0)?,
                member: r.get(1)?,
                symbol: r.get(2)?,
                is_buy: r.get(3)?,
                amount_low: r.get(4)?,
                amount_high: r.get(5)?,
                transaction_date: td.parse().unwrap_or_default(),
                disclosure_date: dd.parse().unwrap_or_default(),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn log_signal(&self, s: &SignalRecord, mode: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO signals VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                s.ts.to_rfc3339(),
                s.symbol,
                s.strategy,
                s.reason,
                serde_json::to_string(&s.features)?,
                s.win_probability,
                s.taken,
                s.qty,
                mode
            ],
        )?;
        Ok(())
    }

    pub fn log_decision(&self, day: NaiveDate, c: &Choice) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO decisions VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                day.to_string(),
                c.symbol,
                c.spec.as_ref().map_or("no trade".to_string(), |s| s.label()),
                c.score,
                c.trades as i64,
                c.mean_r,
                serde_json::to_string(&c.ranking)?
            ],
        )?;
        Ok(())
    }

    // ---- stock screener data -----------------------------------------------------
    pub fn add_notification(&self, kind: &str, title: &str, body: &str, priority: u8, pushed: bool) -> Result<()> {
        self.conn.execute(
            "INSERT INTO notifications (ts, kind, title, body, priority, pushed) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![chrono::Utc::now().timestamp(), kind, title, body, priority, pushed as i64],
        )?;
        Ok(())
    }

    pub fn notified_since(&self, kind: &str, title: &str, ts: i64) -> Result<bool> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM notifications WHERE kind = ?1 AND title = ?2 AND ts >= ?3",
            rusqlite::params![kind, title, ts],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    /// Newest first: (id, unix time, kind, title, body, priority).
    pub fn recent_notifications(&self, n: usize) -> Result<Vec<NotificationRow>> {
        let mut st = self.conn.prepare("SELECT id, ts, kind, title, body, priority FROM notifications ORDER BY id DESC LIMIT ?1")?;
        let rows = st.query_map([n as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self.conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional()?)
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute("INSERT OR REPLACE INTO meta VALUES (?1, ?2)", params![key, value])?;
        Ok(())
    }

    /// Insert (symbol, day, ohlcv) rows into `daily_bars` or `open_bars`.
    pub fn insert_day_bars(&mut self, table: DayTable, rows: &[(String, NaiveDate, Ohlcv)]) -> Result<usize> {
        let sql = format!("INSERT OR REPLACE INTO {} VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)", table.name());
        let tx = self.conn.transaction()?;
        let mut n = 0;
        {
            let mut st = tx.prepare_cached(&sql)?;
            for (sym, day, b) in rows {
                n += st.execute(params![sym, day.to_string(), b.open, b.high, b.low, b.close, b.volume])?;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    /// One symbol's rows from a daily table, oldest first.
    pub fn load_day_bars(&self, table: DayTable, symbol: &str) -> Result<Vec<(NaiveDate, Ohlcv)>> {
        let sql = format!("SELECT day, open, high, low, close, volume FROM {} WHERE symbol = ?1 ORDER BY day", table.name());
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map([symbol], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Ohlcv { open: r.get(1)?, high: r.get(2)?, low: r.get(3)?, close: r.get(4)?, volume: r.get(5)? },
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (d, b) = row?;
            if let Ok(day) = d.parse() {
                out.push((day, b));
            }
        }
        Ok(out)
    }

    /// Calls `f(symbol, rows)` for each symbol in a daily table, rows oldest first,
    /// streaming so the whole table never sits in memory.
    pub fn for_each_symbol(&self, table: DayTable, mut f: impl FnMut(&str, &[(NaiveDate, Ohlcv)])) -> Result<()> {
        let sql = format!("SELECT symbol, day, open, high, low, close, volume FROM {} ORDER BY symbol, day", table.name());
        let mut st = self.conn.prepare(&sql)?;
        let mut rows = st.query([])?;
        let mut cur = String::new();
        let mut buf: Vec<(NaiveDate, Ohlcv)> = Vec::new();
        while let Some(r) = rows.next()? {
            let sym: String = r.get(0)?;
            if sym != cur {
                if !buf.is_empty() {
                    f(&cur, &buf);
                }
                buf.clear();
                cur = sym;
            }
            let day: String = r.get(1)?;
            if let Ok(d) = day.parse() {
                buf.push((d, Ohlcv { open: r.get(2)?, high: r.get(3)?, low: r.get(4)?, close: r.get(5)?, volume: r.get(6)? }));
            }
        }
        if !buf.is_empty() {
            f(&cur, &buf);
        }
        Ok(())
    }

    pub fn day_bar_range(&self, table: DayTable) -> Result<(Option<NaiveDate>, Option<NaiveDate>)> {
        let sql = format!("SELECT MIN(day), MAX(day) FROM {}", table.name());
        let (a, b): (Option<String>, Option<String>) = self.conn.query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let p = |x: Option<String>| x.and_then(|d| d.parse().ok());
        Ok((p(a), p(b)))
    }

    /// Days with daily bars stored (any symbol), sorted.
    pub fn daily_days(&self, from: NaiveDate, to: NaiveDate) -> Result<Vec<NaiveDate>> {
        let mut st = self.conn.prepare_cached("SELECT DISTINCT day FROM daily_bars WHERE day >= ?1 AND day <= ?2 ORDER BY day")?;
        let rows = st.query_map(params![from.to_string(), to.to_string()], |r| r.get::<_, String>(0))?;
        Ok(rows.filter_map(|r| r.ok()?.parse().ok()).collect())
    }

    /// Symbols whose average daily volume and close over the `lookback` sessions before
    /// `day` (from daily bars) meet the minimums.
    pub fn liquid_symbols(&self, day: NaiveDate, lookback: usize, min_avg_volume: f64, min_price: f64) -> Result<Vec<String>> {
        let days = self.daily_days(day - chrono::Duration::days(lookback as i64 * 2 + 10), day - chrono::Duration::days(1))?;
        let Some(first) = days.len().checked_sub(lookback).map(|i| days[i]) else { return Ok(vec![]) };
        let mut st = self.conn.prepare_cached(
            "SELECT symbol FROM daily_bars WHERE day >= ?1 AND day < ?2 GROUP BY symbol
             HAVING COUNT(*) >= ?3 AND AVG(volume) >= ?4 AND AVG(close) >= ?5 ORDER BY symbol",
        )?;
        let rows = st.query_map(
            params![first.to_string(), day.to_string(), (lookback * 2 / 3) as i64, min_avg_volume, min_price],
            |r| r.get::<_, String>(0),
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn screen_day_done(&self, day: NaiveDate) -> Result<bool> {
        Ok(self.conn.query_row("SELECT COUNT(*) FROM screen_days WHERE day = ?1", [day.to_string()], |r| r.get::<_, i64>(0))? > 0)
    }

    pub fn mark_screen_day(&self, day: NaiveDate) -> Result<()> {
        self.conn.execute("INSERT OR IGNORE INTO screen_days VALUES (?1)", [day.to_string()])?;
        Ok(())
    }

    pub fn screen_minutes_done(&self, symbol: &str, day: NaiveDate) -> Result<bool> {
        let q = "SELECT COUNT(*) FROM screen_minutes WHERE symbol = ?1 AND day = ?2";
        Ok(self.conn.query_row(q, params![symbol, day.to_string()], |r| r.get::<_, i64>(0))? > 0)
    }

    pub fn mark_screen_minutes(&self, symbol: &str, day: NaiveDate) -> Result<()> {
        self.conn.execute("INSERT OR IGNORE INTO screen_minutes VALUES (?1, ?2)", params![symbol, day.to_string()])?;
        Ok(())
    }

    /// Day summaries (daily OHLCV + the 9:30-9:35 bar) for every symbol with an opening
    /// bar in [from, to], covering [from - pad_days, to].
    pub fn load_screen(&self, from: NaiveDate, to: NaiveDate, pad_days: i64) -> Result<HashMap<String, Vec<DaySummary>>> {
        let start = from - chrono::Duration::days(pad_days);
        let mut out: HashMap<String, Vec<DaySummary>> = HashMap::new();
        let mut st = self.conn.prepare(
            "SELECT d.symbol, d.day, d.open, d.high, d.low, d.close, d.volume, o.open, o.high, o.low, o.close, o.volume
             FROM daily_bars d LEFT JOIN open_bars o ON o.symbol = d.symbol AND o.day = d.day
             WHERE d.day >= ?1 AND d.day <= ?3
               AND d.symbol IN (SELECT DISTINCT symbol FROM open_bars WHERE day >= ?2 AND day <= ?3)",
        )?;
        let rows = st.query_map(params![start.to_string(), from.to_string(), to.to_string()], |r| {
            let o5 = match r.get::<_, Option<f64>>(7)? {
                Some(open) => Some(Ohlcv { open, high: r.get(8)?, low: r.get(9)?, close: r.get(10)?, volume: r.get(11)? }),
                None => None,
            };
            Ok((
                r.get::<_, String>(0)?,
                DaySummary {
                    day: r.get::<_, String>(1)?.parse().unwrap_or_default(),
                    open: r.get(2)?,
                    high: r.get(3)?,
                    low: r.get(4)?,
                    close: r.get(5)?,
                    volume: r.get(6)?,
                    open5: o5,
                    moves: None,
                },
            ))
        })?;
        for row in rows {
            let (sym, d) = row?;
            out.entry(sym).or_default().push(d);
        }
        out.values_mut().for_each(|v| v.sort_by_key(|d| d.day));
        Ok(out)
    }

    /// Row counts per table, for the `status` command.
    pub fn summary(&self) -> Result<String> {
        let mut s = String::new();
        let mut st = self.conn.prepare(
            "SELECT b.symbol, COUNT(*), MIN(ts), MAX(ts) FROM bars b
             WHERE b.symbol NOT IN (SELECT symbol FROM screen_minutes) GROUP BY b.symbol",
        )?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?)))?;
        for row in rows {
            let (sym, n, a, b) = row?;
            s += &format!("  bars   {sym:<6} {n:>8}  {} .. {}\n", utc(a).date_naive(), utc(b).date_naive());
        }
        let count = |q: &str| -> Result<i64> { Ok(self.conn.query_row(q, [], |r| r.get(0))?) };
        let (d, o) = (count("SELECT COUNT(*) FROM daily_bars")?, count("SELECT COUNT(*) FROM open_bars")?);
        if d > 0 {
            let (a, b) = self.day_bar_range(DayTable::Daily)?;
            s += &format!(
                "  screener: {d} daily bars ({} .. {}), {o} opening bars, {} screened days, {} stock-days of minute bars\n",
                a.map_or("-".into(), |x| x.to_string()),
                b.map_or("-".into(), |x| x.to_string()),
                count("SELECT COUNT(*) FROM screen_days")?,
                count("SELECT COUNT(*) FROM screen_minutes")?
            );
        }
        let mut st = self.conn.prepare("SELECT source, COUNT(*), MIN(published_at), MAX(published_at) FROM events GROUP BY source")?;
        let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?)))?;
        for row in rows {
            let (src, n, a, b) = row?;
            s += &format!("  events {src:<13} {n:>8}  {} .. {}\n", utc(a).date_naive(), utc(b).date_naive());
        }
        let n: i64 = self.conn.query_row("SELECT COUNT(*) FROM congress_trades", [], |r| r.get(0))?;
        s += &format!("  congress trades {n}\n");
        Ok(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::test_util::bar_at;

    #[test]
    fn roundtrip_bars_and_events() {
        let dir = std::env::temp_dir().join(format!("daytrader-test-{}", std::process::id()));
        let mut s = Store::open(&dir.join("t.db")).unwrap();
        let b = bar_at(10, 0, 1.0, 2.0, 0.5, 1.5);
        assert_eq!(s.insert_bars("X", &[b.clone(), b.clone()]).unwrap(), 1);
        let got = s.load_bars("X", b.ts.to_utc(), b.end_utc()).unwrap();
        assert_eq!(got, vec![b.clone()]);
        let ev = Event {
            source: SourceKind::TruthSocial,
            id: "1".into(),
            author: "a".into(),
            text: "hello".into(),
            symbols: vec!["AAPL".into(), "MSFT".into()],
            published_at: b.ts.to_utc(),
            available_at: b.end_utc(),
            url: String::new(),
        };
        s.insert_events(std::slice::from_ref(&ev)).unwrap();
        let got = s.load_events(b.ts.to_utc(), b.end_utc() + chrono::Duration::seconds(1)).unwrap();
        assert_eq!(got[0].symbols, ev.symbols);
        assert_eq!(got[0].source, SourceKind::TruthSocial);
        std::fs::remove_dir_all(dir).ok();
    }
}
