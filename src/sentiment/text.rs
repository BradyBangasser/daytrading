//! Tokenizing and phrase matching shared by the lexicon and the entity map.

/// Lowercase word tokens. HTML tags are dropped, apostrophes removed ("don't" -> "dont"),
/// everything else that isn't a letter, digit, or '$' splits tokens.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if in_tag => {}
            '\'' | '\u{2019}' => {}
            c if c.is_alphanumeric() || c == '$' => cur.extend(c.to_lowercase()),
            _ => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
        }
        if in_tag && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

#[derive(Debug)]
pub struct Match<'a, T> {
    pub start: usize,
    pub len: usize,
    pub phrase: &'a str,
    pub payload: &'a T,
}

impl<T> Match<'_, T> {
    pub fn end(&self) -> usize {
        self.start + self.len
    }
}

/// A set of multi-word phrases matched longest-first without overlaps.
/// A pattern token ending in '*' matches by prefix ("tariff*" matches "tariffs").
pub struct PhraseSet<T> {
    items: Vec<(String, Vec<String>, T)>,
}

fn token_matches(pattern: &str, token: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => token.starts_with(prefix),
        None => pattern == token,
    }
}

impl<T> PhraseSet<T> {
    pub fn new(phrases: impl IntoIterator<Item = (String, T)>) -> Self {
        let mut items: Vec<(String, Vec<String>, T)> = phrases
            .into_iter()
            .map(|(p, t)| {
                let toks = p.split_whitespace().map(|w| w.to_lowercase().replace('\'', "")).collect();
                (p, toks, t)
            })
            .filter(|(_, toks, _): &(String, Vec<String>, T)| !toks.is_empty())
            .collect();
        // Longest first; ties broken alphabetically so results are deterministic.
        items.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
        Self { items }
    }

    pub fn find<'a>(&'a self, tokens: &[String]) -> Vec<Match<'a, T>> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < tokens.len() {
            let hit = self.items.iter().find(|(_, pat, _)| {
                i + pat.len() <= tokens.len() && pat.iter().zip(&tokens[i..]).all(|(p, t)| token_matches(p, t))
            });
            match hit {
                Some((phrase, pat, payload)) => {
                    out.push(Match { start: i, len: pat.len(), phrase, payload });
                    i += pat.len();
                }
                None => i += 1,
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_html_and_apostrophes() {
        assert_eq!(tokenize("<p>Apple's CEO <b>doesn't</b> sell $AAPL!</p>"), vec!["apples", "ceo", "doesnt", "sell", "$aapl"]);
    }

    #[test]
    fn longest_match_and_wildcards() {
        let set = PhraseSet::new([("raises guidance".to_string(), 2), ("raises".to_string(), 1), ("tariff*".to_string(), 3)]);
        let toks = tokenize("Company raises guidance despite new tariffs, raises prices");
        let m: Vec<_> = set.find(&toks).iter().map(|m| *m.payload).collect();
        assert_eq!(m, vec![2, 3, 1]);
    }
}
