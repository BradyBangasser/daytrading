//! Core data types shared by every module.
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc, Weekday};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

pub const ET: Tz = chrono_tz::America::New_York;
pub type EtTime = DateTime<Tz>;

pub fn hm(h: u32, m: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(h, m, 0).expect("valid time")
}
pub fn session_open() -> NaiveTime {
    hm(9, 30)
}
pub fn session_close() -> NaiveTime {
    hm(16, 0)
}

/// Regular-hours, weekday bar start time.
pub fn in_session(ts: &EtTime) -> bool {
    !matches!(ts.weekday(), Weekday::Sat | Weekday::Sun)
        && ts.time() >= session_open()
        && ts.time() < session_close()
}

/// `day` at `time`, US/Eastern.
pub fn et_at(day: NaiveDate, time: NaiveTime) -> EtTime {
    ET.from_local_datetime(&day.and_time(time)).earliest().expect("valid ET time")
}

/// One OHLCV bar. `ts` is the bar's START time in US/Eastern.
#[derive(Clone, Debug, PartialEq)]
pub struct Bar {
    pub ts: EtTime,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

impl Bar {
    /// When the bar completes (1-minute bars). Decisions are made at this instant.
    pub fn end(&self) -> EtTime {
        self.ts + Duration::minutes(1)
    }
    pub fn end_utc(&self) -> DateTime<Utc> {
        self.end().with_timezone(&Utc)
    }
    pub fn day(&self) -> NaiveDate {
        self.ts.date_naive()
    }
}

#[derive(Clone, Debug)]
pub struct Trade {
    pub symbol: String,
    /// Shares; negative for a short position.
    pub qty: i64,
    pub entry_ts: EtTime,
    pub entry_price: f64,
    pub exit_ts: EtTime,
    pub exit_price: f64,
    pub reason: String,
    pub strategy: String,
    /// Distance from entry to stop (always positive): the "1R" unit.
    pub risk_per_share: f64,
    /// Feature vector at entry (see learn::features), used to train the trade filter.
    pub features: Vec<f64>,
}

impl Trade {
    pub fn is_short(&self) -> bool {
        self.qty < 0
    }

    pub fn pnl(&self) -> f64 {
        (self.exit_price - self.entry_price) * self.qty as f64
    }
    /// Profit in units of initial risk. +2.0 means the trade made twice what it risked.
    pub fn r_multiple(&self) -> f64 {
        if self.risk_per_share > 0.0 {
            (self.exit_price - self.entry_price) * self.qty.signum() as f64 / self.risk_per_share
        } else {
            0.0
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    AlpacaNews,
    TruthSocial,
    Bluesky,
}

impl SourceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SourceKind::AlpacaNews => "alpaca_news",
            SourceKind::TruthSocial => "truth_social",
            SourceKind::Bluesky => "bluesky",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "alpaca_news" => Some(Self::AlpacaNews),
            "truth_social" => Some(Self::TruthSocial),
            "bluesky" => Some(Self::Bluesky),
            _ => None,
        }
    }
    pub fn is_political(&self) -> bool {
        matches!(self, SourceKind::TruthSocial | SourceKind::Bluesky)
    }
}

/// A piece of text from the outside world (news article, social post).
#[derive(Clone, Debug)]
pub struct Event {
    pub source: SourceKind,
    pub id: String,
    pub author: String,
    pub text: String,
    /// Tickers the source itself tagged (news). Posts have none; entities are matched from text.
    pub symbols: Vec<String>,
    pub published_at: DateTime<Utc>,
    /// When the bot could realistically have seen it: published_at + the source's lag.
    /// Backtests only reveal an event once a bar ends at or after this time.
    pub available_at: DateTime<Utc>,
    pub url: String,
}

/// A congressional stock trade disclosure (STOCK Act).
#[derive(Clone, Debug)]
pub struct CongressTrade {
    pub id: String,
    pub member: String,
    pub symbol: String,
    pub is_buy: bool,
    pub amount_low: f64,
    pub amount_high: f64,
    pub transaction_date: NaiveDate,
    /// The only date the bot may act on: trades are public only once disclosed.
    pub disclosure_date: NaiveDate,
}
