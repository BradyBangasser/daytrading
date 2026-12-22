//! Maps company names / nicknames / cashtags in free text to tickers, and detects
//! market-wide (macro, policy) topics. Loaded from config/entities.toml.
use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::text::PhraseSet;

#[derive(Deserialize)]
struct EntitiesFile {
    #[serde(default)]
    market: Vec<String>,
    #[serde(default)]
    tickers: BTreeMap<String, Vec<String>>,
}

pub struct EntityMap {
    tickers: PhraseSet<String>,
    market: PhraseSet<()>,
}

impl EntityMap {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::from_toml(&raw).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn from_toml(raw: &str) -> Result<Self> {
        let f: EntitiesFile = toml::from_str(raw)?;
        let pairs = f.tickers.into_iter().flat_map(|(sym, names)| names.into_iter().map(move |n| (n, sym.clone())));
        Ok(Self { tickers: PhraseSet::new(pairs), market: PhraseSet::new(f.market.into_iter().map(|m| (m, ()))) })
    }

    /// Tickers mentioned by name or cashtag ($NVDA).
    pub fn tickers(&self, tokens: &[String]) -> Vec<String> {
        let mut out: Vec<String> = self.tickers.find(tokens).into_iter().map(|m| m.payload.clone()).collect();
        for t in tokens {
            if let Some(sym) = t.strip_prefix('$')
                && (1..=5).contains(&sym.len())
                && sym.chars().all(|c| c.is_ascii_alphabetic())
            {
                out.push(sym.to_ascii_uppercase());
            }
        }
        out.sort();
        out.dedup();
        out
    }

    pub fn is_market(&self, tokens: &[String]) -> bool {
        !self.market.find(tokens).is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sentiment::text::tokenize;

    #[test]
    fn finds_names_cashtags_and_macro() {
        let e = EntityMap::from_toml(
            r#"
            market = ["tariff*", "federal reserve"]
            [tickers]
            AAPL = ["apple", "iphone"]
            NVDA = ["nvidia"]
            "#,
        )
        .unwrap();
        let toks = tokenize("Apple and $TSLA rally; Federal Reserve holds. iPhone sales up");
        assert_eq!(e.tickers(&toks), vec!["AAPL", "TSLA"]);
        assert!(e.is_market(&toks));
        assert!(!e.is_market(&tokenize("Nvidia ships new chip")));
    }
}
