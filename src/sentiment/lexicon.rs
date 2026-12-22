//! Keyword/phrase sentiment scoring from config/lexicon.toml.
use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::text::{tokenize, PhraseSet};
use super::{Score, Scorer};

#[derive(Deserialize)]
struct LexiconFile {
    #[serde(default)]
    negators: Vec<String>,
    #[serde(default)]
    intensifiers: HashMap<String, f64>,
    /// Texts containing any of these score 0 (boilerplate that keywords misread).
    #[serde(default)]
    ignore: Vec<String>,
    phrases: HashMap<String, f64>,
}

pub struct LexiconScorer {
    phrases: PhraseSet<f64>,
    negators: PhraseSet<()>,
    intensifiers: PhraseSet<f64>,
    ignore: PhraseSet<()>,
}

/// A negator this many tokens (or fewer) before a phrase flips it: "did not beat estimates".
const NEGATION_WINDOW: usize = 3;
/// An intensifier this close before a phrase scales it: "massive buyback".
const INTENSIFIER_WINDOW: usize = 2;

impl LexiconScorer {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::from_toml(&raw).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn from_toml(raw: &str) -> Result<Self> {
        let f: LexiconFile = toml::from_str(raw)?;
        Ok(Self {
            phrases: PhraseSet::new(f.phrases),
            negators: PhraseSet::new(f.negators.into_iter().map(|n| (n, ()))),
            intensifiers: PhraseSet::new(f.intensifiers),
            ignore: PhraseSet::new(f.ignore.into_iter().map(|p| (p, ()))),
        })
    }
}

impl Scorer for LexiconScorer {
    fn score(&self, text: &str) -> Score {
        let toks = tokenize(text);
        if let Some(m) = self.ignore.find(&toks).first() {
            return Score { value: 0.0, raw: 0.0, matched: vec![format!("ignored: \"{}\"", m.phrase)] };
        }
        let negs = self.negators.find(&toks);
        let ints = self.intensifiers.find(&toks);
        let mut raw = 0.0;
        let mut matched = Vec::new();
        for m in self.phrases.find(&toks) {
            let mut w = *m.payload;
            let mut label = m.phrase.to_string();
            if negs.iter().any(|n| n.end() <= m.start && m.start - n.end() < NEGATION_WINDOW) {
                w = -w;
                label = format!("NOT {label}");
            }
            for i in ints.iter().filter(|i| i.end() <= m.start && m.start - i.end() < INTENSIFIER_WINDOW) {
                w *= *i.payload;
                label = format!("{} {label}", i.phrase);
            }
            raw += w;
            matched.push(format!("{label} ({w:+.2})"));
        }
        Score { value: raw.tanh(), raw, matched }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scorer() -> LexiconScorer {
        LexiconScorer::from_toml(
            r#"
            negators = ["not", "no", "fails to"]
            ignore = ["total endorsement"]
            [intensifiers]
            massive = 1.5
            [phrases]
            "beats estimates" = 1.0
            "beat estimates" = 1.0
            "raises guidance" = 1.0
            "buyback" = 0.6
            "tariff*" = -0.6
            "lawsuit" = -0.6
            "#,
        )
        .unwrap()
    }

    #[test]
    fn positive_and_negative() {
        let s = scorer();
        assert!(s.score("Acme beats estimates and raises guidance").value > 0.9);
        assert!(s.score("New tariffs hit Acme; lawsuit filed").value < -0.8);
        assert_eq!(s.score("Acme holds annual meeting").value, 0.0);
    }

    #[test]
    fn negation_flips() {
        let s = scorer();
        let r = s.score("Acme fails to beat estimates");
        assert!(r.value < 0.0, "{r:?}");
        assert!(r.matched[0].starts_with("NOT"));
    }

    #[test]
    fn ignore_list_zeroes_boilerplate() {
        let r = scorer().score("He has my Complete and Total Endorsement! His opponent wants new tariffs");
        assert_eq!(r.value, 0.0);
        assert!(r.matched[0].starts_with("ignored"));
    }

    #[test]
    fn intensifier_scales() {
        let s = scorer();
        assert!((s.score("massive buyback").raw - 0.9).abs() < 1e-9);
    }
}
