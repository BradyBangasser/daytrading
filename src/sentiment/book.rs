//! Running sentiment state per symbol and for the market as a whole.
use std::collections::HashMap;

use chrono::{DateTime, Utc};

use crate::strategy::SymbolSentiment;

/// Key for market-wide sentiment (macro/political news not tied to one ticker).
pub const MARKET: &str = "_MARKET";

#[derive(Clone, Debug)]
struct Entry {
    recent: f64,
    day: f64,
    count: f64,
    updated: DateTime<Utc>,
    last_strong: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug)]
pub struct SentimentBook {
    half_life_min: f64,
    day_half_life_min: f64,
    strong: f64,
    entries: HashMap<String, Entry>,
    last_political: Option<DateTime<Utc>>,
}

fn decay(minutes: f64, half_life: f64) -> f64 {
    0.5f64.powf(minutes.max(0.0) / half_life)
}

fn minutes(a: DateTime<Utc>, b: DateTime<Utc>) -> f64 {
    (b - a).num_seconds() as f64 / 60.0
}

impl SentimentBook {
    pub fn new(half_life_min: f64, day_half_life_min: f64, strong: f64) -> Self {
        Self { half_life_min, day_half_life_min, strong, entries: HashMap::new(), last_political: None }
    }

    pub fn add(&mut self, key: &str, value: f64, at: DateTime<Utc>) {
        let (hl, dhl, strong) = (self.half_life_min, self.day_half_life_min, self.strong);
        let e = self.entries.entry(key.to_string()).or_insert(Entry {
            recent: 0.0,
            day: 0.0,
            count: 0.0,
            updated: at,
            last_strong: None,
        });
        if at >= e.updated {
            let dt = minutes(e.updated, at);
            e.recent = e.recent * decay(dt, hl) + value;
            e.day = e.day * decay(dt, dhl) + value;
            e.count = e.count * decay(dt, dhl) + 1.0;
            e.updated = at;
        } else {
            // Arrived out of order: it has already been decaying since `at`.
            let age = minutes(at, e.updated);
            e.recent += value * decay(age, hl);
            e.day += value * decay(age, dhl);
            e.count += decay(age, dhl);
        }
        if value.abs() >= strong {
            e.last_strong = Some(at);
        }
    }

    pub fn mark_political(&mut self, at: DateTime<Utc>) {
        self.last_political = Some(self.last_political.map_or(at, |p| p.max(at)));
    }

    pub fn minutes_since_political(&self, now: DateTime<Utc>) -> f64 {
        self.last_political.map_or(f64::INFINITY, |p| minutes(p, now))
    }

    pub fn get(&self, key: &str, now: DateTime<Utc>) -> SymbolSentiment {
        let Some(e) = self.entries.get(key) else { return SymbolSentiment::default() };
        let dt = minutes(e.updated, now);
        SymbolSentiment {
            recent: e.recent * decay(dt, self.half_life_min),
            day: e.day * decay(dt, self.day_half_life_min),
            count: e.count * decay(dt, self.day_half_life_min),
            minutes_since_strong: e.last_strong.map_or(f64::INFINITY, |t| minutes(t, now)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn decays_by_half_life() {
        let t0 = DateTime::parse_from_rfc3339("2026-12-07T15:00:00Z").unwrap().with_timezone(&Utc);
        let mut b = SentimentBook::new(60.0, 390.0, 0.5);
        b.add("AAPL", 1.0, t0);
        let s = b.get("AAPL", t0 + Duration::minutes(60));
        assert!((s.recent - 0.5).abs() < 1e-9);
        assert!((s.day - 0.5f64.powf(60.0 / 390.0)).abs() < 1e-9);
        assert_eq!(s.minutes_since_strong, 60.0);
        assert_eq!(b.get("MSFT", t0).recent, 0.0);
    }

    #[test]
    fn late_arrivals_are_decayed_by_age() {
        let t0 = DateTime::parse_from_rfc3339("2026-12-07T15:00:00Z").unwrap().with_timezone(&Utc);
        let mut b = SentimentBook::new(60.0, 390.0, 0.5);
        b.add("AAPL", 0.0, t0 + Duration::minutes(120));
        b.add("AAPL", 1.0, t0); // two hours old when it arrives
        assert!((b.get("AAPL", t0 + Duration::minutes(120)).recent - 0.25).abs() < 1e-9);
    }
}
