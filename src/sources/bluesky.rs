//! Bluesky posts from chosen accounts via the public AppView API (no login needed).
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use reqwest::blocking::Client;
use serde_json::Value;

use crate::models::{Event, SourceKind};

const FEED_URL: &str = "https://public.api.bsky.app/xrpc/app.bsky.feed.getAuthorFeed";

/// Posts by `handle` (no replies, no reposts), newest first, back to `since`.
pub fn posts(http: &Client, handle: &str, since: DateTime<Utc>, lag: Duration) -> Result<Vec<Event>> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut q = vec![("actor", handle.to_string()), ("limit", "100".into()), ("filter", "posts_no_replies".into())];
        if let Some(c) = &cursor {
            q.push(("cursor", c.clone()));
        }
        let page: Value = http.get(FEED_URL).query(&q).send()?.error_for_status()?.json()?;
        let items = page["feed"].as_array().cloned().unwrap_or_default();
        let mut reached_end = items.is_empty();
        for item in &items {
            if !item["reason"].is_null() {
                continue; // a repost of someone else
            }
            let post = &item["post"];
            let Some(created) = post["record"]["createdAt"].as_str().and_then(|s| DateTime::parse_from_rfc3339(s).ok()) else {
                continue;
            };
            let created = created.to_utc();
            if created < since {
                reached_end = true;
                continue;
            }
            out.push(Event {
                source: SourceKind::Bluesky,
                id: post["uri"].as_str().unwrap_or_default().to_string(),
                author: post["author"]["handle"].as_str().unwrap_or(handle).to_string(),
                text: post["record"]["text"].as_str().unwrap_or_default().to_string(),
                symbols: vec![],
                published_at: created,
                available_at: created + lag,
                url: String::new(),
            });
        }
        cursor = page["cursor"].as_str().map(String::from);
        if reached_end || cursor.is_none() {
            return Ok(out);
        }
    }
}
