//! Turning text events into per-symbol and market-wide sentiment impacts.
//!
//! The scorer is a trait so that the keyword `LexiconScorer` can later be swapped for (or
//! combined with) an LLM-based scorer: implement `Scorer` for it, construct it in
//! `Pipeline::load`, and everything downstream (engine, backtests, learning) is unchanged.
//! Because backtests re-score stored events at load time, a new scorer is automatically
//! evaluated on all historical data too.
pub mod book;
pub mod entities;
pub mod lexicon;
pub mod text;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::models::{Event, SourceKind};
pub use book::{SentimentBook, MARKET};
use entities::EntityMap;
use lexicon::LexiconScorer;

#[derive(Clone, Debug, Default)]
pub struct Score {
    /// Normalized to [-1, 1].
    pub value: f64,
    pub raw: f64,
    pub matched: Vec<String>,
}

pub trait Scorer: Send + Sync {
    fn score(&self, text: &str) -> Score;
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SentimentConfig {
    pub half_life_minutes: f64,
    pub day_half_life_minutes: f64,
    /// |score| at or above this counts as "strong" news.
    pub strong_threshold: f64,
    /// Multiplier per source, e.g. weight presidential posts more than a routine headline.
    pub source_weight: HashMap<String, f64>,
    /// How late the bot realistically sees each source, in minutes.
    pub lag_minutes: HashMap<String, i64>,
}

impl Default for SentimentConfig {
    fn default() -> Self {
        Self {
            half_life_minutes: 60.0,
            day_half_life_minutes: 390.0,
            strong_threshold: 0.5,
            source_weight: HashMap::from([
                ("alpaca_news".into(), 1.0),
                ("truth_social".into(), 1.5),
                ("bluesky".into(), 0.75),
            ]),
            lag_minutes: HashMap::from([("alpaca_news".into(), 0), ("truth_social".into(), 3), ("bluesky".into(), 1)]),
        }
    }
}

impl SentimentConfig {
    pub fn lag(&self, source: SourceKind) -> chrono::Duration {
        chrono::Duration::minutes(self.lag_minutes.get(source.as_str()).copied().unwrap_or(0))
    }
    pub fn book(&self) -> SentimentBook {
        SentimentBook::new(self.half_life_minutes, self.day_half_life_minutes, self.strong_threshold)
    }
}

/// What one event does to the sentiment book.
#[derive(Clone, Debug, Default)]
pub struct Impact {
    /// (symbol or MARKET, weighted score)
    pub keys: Vec<(String, f64)>,
    pub political: bool,
    pub score: Score,
    pub tickers: Vec<String>,
    pub market: bool,
}

pub struct Pipeline {
    scorer: Box<dyn Scorer>,
    entities: EntityMap,
    cfg: SentimentConfig,
}

impl Pipeline {
    pub fn load(config_dir: &Path, cfg: SentimentConfig) -> Result<Self> {
        Ok(Self {
            scorer: Box::new(LexiconScorer::load(&config_dir.join("lexicon.toml"))?),
            entities: EntityMap::load(&config_dir.join("entities.toml"))?,
            cfg,
        })
    }

    #[cfg(test)]
    pub fn new(scorer: Box<dyn Scorer>, entities: EntityMap, cfg: SentimentConfig) -> Self {
        Self { scorer, entities, cfg }
    }

    /// Score free text without an event (for the `sentiment` debug command).
    pub fn analyze(&self, text: &str) -> Impact {
        self.impact_for(text, &[], 1.0, false, None)
    }

    /// `watch`: only keep impacts on these symbols (empty = keep all).
    pub fn impact(&self, ev: &Event, watch: &HashSet<String>) -> Impact {
        let w = self.cfg.source_weight.get(ev.source.as_str()).copied().unwrap_or(1.0);
        self.impact_for(&ev.text, &ev.symbols, w, ev.source.is_political(), Some(watch))
    }

    fn impact_for(&self, text: &str, tagged: &[String], weight: f64, political: bool, watch: Option<&HashSet<String>>) -> Impact {
        let score = self.scorer.score(text);
        let tokens = text::tokenize(text);
        let mut tickers: Vec<String> = tagged.iter().cloned().chain(self.entities.tickers(&tokens)).collect();
        tickers.sort();
        tickers.dedup();
        let market = self.entities.is_market(&tokens);
        let mut keys = Vec::new();
        if score.value != 0.0 {
            // A story tagged with many tickers is usually a roundup: dilute it.
            let dilution = if tagged.len() > 3 { 0.5 } else { 1.0 };
            for t in &tickers {
                if watch.is_none_or(|w| w.is_empty() || w.contains(t)) {
                    keys.push((t.clone(), score.value * weight * dilution));
                }
            }
            if market {
                keys.push((MARKET.to_string(), score.value * weight));
            }
        }
        Impact { keys, political, score, tickers, market }
    }
}
