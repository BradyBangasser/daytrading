//! Outside data feeds. Each source can backfill history (for backtests) and poll or
//! stream new items (for live trading). All produce `Event`s except congress trades.
pub mod alpaca_news;
pub mod bluesky;
pub mod congress;
pub mod truth_social;

use std::time::Duration;

use reqwest::blocking::Client;

/// Plain HTTP client for public sources. Generic user agent: no personal details.
pub fn http() -> Client {
    Client::builder()
        .user_agent("daytrader-bot/0.1")
        .timeout(Duration::from_secs(20))
        .build()
        .expect("http client")
}

/// Strip HTML tags and decode the handful of entities that show up in feeds.
pub fn strip_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                out.push(' ');
            }
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let out = out
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#039;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ");
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}
