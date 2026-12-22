//! Alerts. Every alert is recorded for the dashboard; with the `push` build feature
//! (`cargo build --features push`) they are also pushed through ntfy (https://ntfy.sh, or a
//! self-hosted ntfy server).
//!
//! Install the ntfy app on your phone and subscribe to the topic in `.env` (`NTFY_TOPIC`).
//! On the public ntfy.sh server anyone who knows a topic name can read it, so use a long
//! random topic, or protect it with an access token (`NTFY_TOKEN`) / a self-hosted server.
//!
//! Every alert is also saved in the database so the dashboard can show the history, even
//! when push isn't configured. Sending happens on a background thread and never blocks
//! trading.

use std::path::PathBuf;
use std::sync::OnceLock;
#[cfg(feature = "push")]
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tracing::info;
#[cfg(feature = "push")]
use tracing::warn;

use crate::config::Settings;
use crate::store::Store;

/// Which events push to the phone (all are recorded on the dashboard regardless).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifyConfig {
    pub orders: bool,
    pub fills: bool,
    pub trend_changes: bool,
    pub drawdown: bool,
    pub failures: bool,
    pub daily_summary: bool,
    pub day_trades: bool,
    pub service: bool,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self { orders: true, fills: true, trend_changes: true, drawdown: true, failures: true, daily_summary: true, day_trades: false, service: true }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Order,
    Fill,
    Trend,
    Drawdown,
    Failure,
    Summary,
    DayTrade,
    Service,
    Test,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Order => "order",
            Kind::Fill => "fill",
            Kind::Trend => "trend",
            Kind::Drawdown => "drawdown",
            Kind::Failure => "failure",
            Kind::Summary => "summary",
            Kind::DayTrade => "day-trade",
            Kind::Service => "service",
            Kind::Test => "test",
        }
    }
    /// ntfy priority 1-5 and emoji tags.
    fn style(self) -> (u8, &'static str) {
        match self {
            Kind::Order => (4, "chart_with_upwards_trend"),
            Kind::Fill => (3, "white_check_mark"),
            Kind::Trend => (4, "rotating_light"),
            Kind::Drawdown => (5, "warning"),
            Kind::Failure => (5, "x"),
            Kind::Summary => (2, "memo"),
            Kind::DayTrade => (3, "zap"),
            Kind::Service => (2, "gear"),
            Kind::Test => (3, "bell"),
        }
    }
    fn enabled(self, c: &NotifyConfig) -> bool {
        match self {
            Kind::Order => c.orders,
            Kind::Fill => c.fills,
            Kind::Trend => c.trend_changes,
            Kind::Drawdown => c.drawdown,
            Kind::Failure => c.failures,
            Kind::Summary => c.daily_summary,
            Kind::DayTrade => c.day_trades,
            Kind::Service => c.service,
            Kind::Test => true,
        }
    }
}

#[cfg_attr(not(feature = "push"), allow(dead_code))]
struct Notifier {
    url: String,
    topic: Option<String>,
    token: Option<String>,
    click: Option<String>,
    cfg: NotifyConfig,
    db: PathBuf,
    tag: String,
}

static NOTIFIER: OnceLock<Notifier> = OnceLock::new();

/// Call once at startup; until then `send` only logs.
pub fn init(settings: &Settings, live: bool) {
    let _ = NOTIFIER.set(Notifier {
        url: settings.secrets.ntfy_url.trim_end_matches('/').to_string(),
        topic: settings.secrets.ntfy_topic.clone().filter(|t| !t.is_empty()),
        token: settings.secrets.ntfy_token.clone().filter(|t| !t.is_empty()),
        click: Some(settings.server.public_url.clone()).filter(|u| !u.is_empty()),
        cfg: settings.notify.clone(),
        db: settings.database.clone(),
        tag: if live { "LIVE".into() } else { "paper".into() },
    });
}

/// Whether push notifications were compiled in (the `push` build feature).
pub const PUSH_BUILT: bool = cfg!(feature = "push");

pub fn push_configured() -> Option<String> {
    if !PUSH_BUILT {
        return None;
    }
    let n = NOTIFIER.get()?;
    let t = n.topic.as_ref()?;
    let masked: String = t.chars().take(4).collect::<String>() + "…";
    Some(format!("{}/{}", n.url, masked))
}

/// Like `send`, but at most once per US/Eastern day for the same kind and title.
pub fn send_daily(kind: Kind, title: &str, body: &str) {
    if let Some(n) = NOTIFIER.get()
        && let Ok(store) = Store::open(&n.db)
    {
        let now = chrono::Utc::now().with_timezone(&crate::models::ET);
        let midnight = now.date_naive().and_hms_opt(0, 0, 0).and_then(|t| t.and_local_timezone(crate::models::ET).single());
        if let Some(m) = midnight
            && store.notified_since(kind.name(), title, m.timestamp()).unwrap_or(false)
        {
            return;
        }
    }
    send(kind, title, body);
}

/// Record an alert and push it (if configured and enabled for this kind).
pub fn send(kind: Kind, title: &str, body: &str) {
    let Some(n) = NOTIFIER.get() else {
        info!("[{}] {title}: {body}", kind.name());
        return;
    };
    let (priority, tags) = kind.style();
    let push = PUSH_BUILT && n.topic.is_some() && kind.enabled(&n.cfg);
    if let Ok(store) = Store::open(&n.db) {
        let _ = store.add_notification(kind.name(), title, body, priority, push);
    }
    if push {
        #[cfg(feature = "push")]
        push_ntfy(n, kind, title, body, priority, tags);
    }
    #[cfg(not(feature = "push"))]
    let _ = tags;
}

#[cfg(feature = "push")]
fn push_ntfy(n: &Notifier, _kind: Kind, title: &str, body: &str, priority: u8, tags: &'static str) {
    let (url, token) = (n.url.clone(), n.token.clone());
    let msg = serde_json::json!({
        "topic": n.topic.clone().unwrap_or_default(),
        "title": format!("daytrader ({}) · {title}", n.tag),
        "message": body,
        "priority": priority,
        "tags": [tags],
        "markdown": true,
    });
    let mut msg = msg;
    if let Some(c) = &n.click {
        msg["click"] = serde_json::Value::String(c.clone());
    }
    std::thread::spawn(move || {
        let client = match reqwest::blocking::Client::builder().timeout(Duration::from_secs(15)).build() {
            Ok(c) => c,
            Err(e) => return warn!("push: {e}"),
        };
        for attempt in 0..3 {
            let mut req = client.post(&url).json(&msg);
            if let Some(t) = &token {
                req = req.bearer_auth(t);
            }
            match req.send() {
                Ok(r) if r.status().is_success() => return,
                Ok(r) => warn!("push failed: HTTP {}", r.status()),
                Err(e) => warn!("push failed: {e}"),
            }
            std::thread::sleep(Duration::from_secs(5 * (attempt + 1)));
        }
    });
}
