//! Donald Trump's Truth Social posts via the unofficial archive at trumpstruth.org
//! (not affiliated with Truth Social). Its RSS feed returns up to 100 posts per request
//! and supports `start_date`/`end_date` (inclusive), so history is fetched a day at a time.
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, NaiveDate};
use reqwest::blocking::Client;

use super::strip_html;
use crate::models::{Event, SourceKind};

pub const FEED_URL: &str = "https://www.trumpstruth.org/feed";

fn tag<'a>(item: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = item.find(&open)? + open.len();
    let end = start + item[start..].find(&close)?;
    let inner = item[start..end].trim();
    Some(inner.strip_prefix("<![CDATA[").and_then(|s| s.strip_suffix("]]>")).unwrap_or(inner))
}

/// Parses the archive's RSS. `lag` is added to publish times to get availability.
pub fn parse_feed(xml: &str, lag: Duration) -> Vec<Event> {
    let mut out = Vec::new();
    for chunk in xml.split("<item>").skip(1) {
        let item = chunk.split("</item>").next().unwrap_or("");
        let Some(published) = tag(item, "pubDate").and_then(|d| DateTime::parse_from_rfc2822(d).ok()) else {
            continue;
        };
        let text = tag(item, "description").map(strip_html).filter(|t| !t.is_empty())
            .or_else(|| tag(item, "title").map(strip_html))
            .unwrap_or_default();
        let id = tag(item, "truth:originalId").or_else(|| tag(item, "guid")).unwrap_or("").to_string();
        if id.is_empty() || text.is_empty() {
            continue;
        }
        out.push(Event {
            source: SourceKind::TruthSocial,
            id,
            author: tag(item, "dc:creator").unwrap_or("Donald J. Trump").to_string(),
            text,
            symbols: vec![],
            published_at: published.to_utc(),
            available_at: published.to_utc() + lag,
            url: tag(item, "truth:originalUrl").or_else(|| tag(item, "link")).unwrap_or("").to_string(),
        });
    }
    out
}

/// Latest posts (live polling).
pub fn latest(http: &Client, lag: Duration) -> Result<Vec<Event>> {
    let xml = http.get(FEED_URL).send()?.error_for_status()?.text()?;
    Ok(parse_feed(&xml, lag))
}

fn fetch_day(http: &Client, d: NaiveDate) -> Result<String> {
    let q = [("start_date", d.to_string()), ("end_date", d.to_string())];
    let mut wait = 5;
    loop {
        let resp = http.get(FEED_URL).query(&q).send()?;
        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS && wait <= 80 {
            let retry_after = resp.headers().get("retry-after").and_then(|v| v.to_str().ok()?.parse().ok()).unwrap_or(wait);
            tracing::info!("truth social archive rate limit; waiting {retry_after}s");
            std::thread::sleep(std::time::Duration::from_secs(retry_after));
            wait *= 2;
            continue;
        }
        return Ok(resp.error_for_status()?.text()?);
    }
}

/// All posts between two dates (inclusive), one request per day. On a persistent error,
/// returns what was fetched so far (and logs a warning) so progress isn't lost.
pub fn history(http: &Client, from: NaiveDate, to: NaiveDate, lag: Duration) -> Vec<Event> {
    let mut out = Vec::new();
    let mut d = from;
    while d <= to {
        match fetch_day(http, d).with_context(|| format!("truth social archive for {d}")) {
            Ok(xml) => {
                let day = parse_feed(&xml, lag);
                if day.len() >= 100 {
                    tracing::warn!("truth social {d}: 100 posts (the feed's cap); some may be missing");
                }
                out.extend(day);
            }
            Err(e) => {
                tracing::warn!("{e:#}; stopping here, run backfill again later to continue");
                break;
            }
        }
        d += Duration::days(1);
        std::thread::sleep(std::time::Duration::from_millis(1500)); // be polite to a free archive
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_archive_items() {
        let xml = r#"<rss><channel><item>
            <title><![CDATA[Tariffs on China!]]></title>
            <link>https://www.trumpstruth.org/statuses/1</link>
            <description><![CDATA[<p>Tariffs on China &amp; more!</p>]]></description>
            <dc:creator>Donald J. Trump</dc:creator>
            <guid>https://www.trumpstruth.org/statuses/1</guid>
            <pubDate>Sat, 12 Dec 2026 19:26:02 +0000</pubDate>
            <truth:originalUrl>https://truthsocial.com/@realDonaldTrump/117</truth:originalUrl>
            <truth:originalId>117</truth:originalId>
        </item></channel></rss>"#;
        let ev = parse_feed(xml, Duration::minutes(3));
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].id, "117");
        assert_eq!(ev[0].text, "Tariffs on China & more!");
        assert_eq!((ev[0].available_at - ev[0].published_at).num_minutes(), 3);
    }
}
