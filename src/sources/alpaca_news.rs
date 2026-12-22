//! Real-time Benzinga news through Alpaca's websocket. Runs on its own thread and
//! reconnects with backoff; history comes from `AlpacaClient::news`.
use std::sync::mpsc::Sender;
use std::time::Duration as StdDuration;

use anyhow::{bail, Result};
use serde_json::{json, Value};
use tracing::{info, warn};
use tungstenite::Message;

use crate::broker::alpaca::{news_event, NEWS_STREAM_URL};
use crate::models::Event;

fn run_once(key: &str, secret: &str, lag: chrono::Duration, tx: &Sender<Event>) -> Result<()> {
    let (mut ws, _) = tungstenite::connect(NEWS_STREAM_URL)?;
    ws.send(Message::Text(json!({"action": "auth", "key": key, "secret": secret}).to_string().into()))?;
    let mut subscribed = false;
    loop {
        let msg = ws.read()?;
        let text = match msg {
            Message::Text(t) => t.to_string(),
            Message::Ping(p) => {
                ws.send(Message::Pong(p))?;
                continue;
            }
            Message::Close(_) => bail!("news stream closed"),
            _ => continue,
        };
        let items: Vec<Value> = serde_json::from_str(&text).unwrap_or_default();
        for item in items {
            match item["T"].as_str() {
                Some("success") if item["msg"] == "authenticated" && !subscribed => {
                    ws.send(Message::Text(json!({"action": "subscribe", "news": ["*"]}).to_string().into()))?;
                    subscribed = true;
                    info!("news stream: authenticated and subscribed");
                }
                Some("error") => bail!("news stream error: {item}"),
                Some("n") => {
                    if let Some(ev) = news_event(&item, lag)
                        && tx.send(ev).is_err()
                    {
                        return Ok(()); // engine is gone
                    }
                }
                _ => {}
            }
        }
    }
}

pub fn spawn(key: String, secret: String, lag: chrono::Duration, tx: Sender<Event>) {
    std::thread::spawn(move || {
        let mut backoff = 5;
        loop {
            match run_once(&key, &secret, lag, &tx) {
                Ok(()) => return,
                Err(e) => warn!("news stream disconnected: {e}; reconnecting in {backoff}s"),
            }
            std::thread::sleep(StdDuration::from_secs(backoff));
            backoff = (backoff * 2).min(300);
        }
    });
}
