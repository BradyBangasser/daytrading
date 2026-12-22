//! Filling the local database from every source, and loading it for backtests.
use std::collections::{BTreeMap, HashSet};

use anyhow::Result;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use tracing::warn;

use crate::backtest::{MarketData, ScoredEvent};
use crate::broker::alpaca::AlpacaClient;
use crate::config::Settings;
use crate::models::{et_at, hm, in_session, SourceKind, ET};
use crate::screen;
use crate::sentiment::Pipeline;
use crate::sources::{bluesky, congress, http, truth_social};
use crate::store::{BarTable, Store};

/// Symbols to store/feed: the traded ones plus SPY for the market-trend feature.
pub fn data_symbols(settings: &Settings) -> Vec<String> {
    let mut v = settings.symbols.clone();
    if !v.iter().any(|s| s == "SPY") {
        v.push("SPY".into());
    }
    v
}

/// The parts of [start, end) not already covered by [first, last].
fn missing(first: Option<DateTime<Utc>>, last: Option<DateTime<Utc>>, start: DateTime<Utc>, end: DateTime<Utc>) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    match (first, last) {
        (Some(f), Some(l)) => {
            let mut v = Vec::new();
            if start < f {
                v.push((start, f));
            }
            if l + Duration::minutes(1) < end {
                v.push((l + Duration::minutes(1), end));
            }
            v
        }
        _ => vec![(start, end)],
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Only {
    pub bars: bool,
    pub news: bool,
    pub truth: bool,
    pub bluesky: bool,
    pub congress: bool,
    pub screen: bool,
    /// Consolidated (SIP) minute bars for backtest fills and stops. Only on request.
    pub sip: bool,
}

impl Only {
    pub fn all(s: &Settings) -> Self {
        Self {
            bars: true,
            news: s.sources.alpaca_news,
            truth: s.sources.truth_social,
            bluesky: s.sources.bluesky,
            congress: s.sources.congress,
            screen: s.screen.enabled,
            sip: false,
        }
    }
}

/// Ranges of [start, now] a source hasn't been fetched for yet.
fn event_gaps(store: &Store, source: SourceKind, start: DateTime<Utc>) -> Result<Vec<(DateTime<Utc>, DateTime<Utc>)>> {
    Ok(missing(store.first_event_time(source)?, store.last_event_time(source)?, start, Utc::now()))
}

/// Incremental: only fetches ranges not already stored.
pub fn backfill(settings: &Settings, store: &mut Store, client: Option<&AlpacaClient>, days: i64, only: Only, verbose: bool) -> Result<()> {
    let say = |m: String| if verbose { println!("{m}") } else { tracing::info!("{m}") };
    let end = Utc::now() - Duration::minutes(16); // free SIP data must be >15 min old
    let start = end - Duration::days(days);
    let symbols = data_symbols(settings);
    let cfg = &settings.sentiment;

    if let Some(client) = client {
        if only.bars {
            backfill_bars(store, client, &symbols, start, end, BarTable::Signal, client.feed(), &say)?;
        }
        if only.sip {
            backfill_bars(store, client, &symbols, start, end, BarTable::Exec, "sip", &say)?;
        }
        if only.news {
            let lag = cfg.lag(SourceKind::AlpacaNews);
            for (a, b) in event_gaps(store, SourceKind::AlpacaNews, start)? {
                let events = client.news(&symbols, a, b, lag)?;
                let n = store.insert_events(&events)?;
                say(format!("news   {} .. {}: +{n} articles", a.date_naive(), b.date_naive()));
            }
        }
        if only.screen {
            screen::backfill(store, client, &settings.screen, &symbols, days, &say)?;
        }
    } else if only.bars || only.news || only.screen {
        say("no Alpaca keys: skipping bars and news".into());
    }

    let web = http();
    if only.truth {
        let lag = cfg.lag(SourceKind::TruthSocial);
        for (a, b) in event_gaps(store, SourceKind::TruthSocial, start)? {
            let (a, b) = (a.date_naive(), b.date_naive());
            let ev = truth_social::history(&web, a, b, lag);
            say(format!("truth  {a} .. {b}: +{} posts", store.insert_events(&ev)?));
        }
    }
    if only.bluesky {
        let lag = cfg.lag(SourceKind::Bluesky);
        // The feed pages newest-first, so fetch back to the oldest missing point; duplicates are ignored.
        let since = event_gaps(store, SourceKind::Bluesky, start)?.first().map_or(Utc::now(), |g| g.0);
        for handle in &settings.sources.bluesky_handles {
            match bluesky::posts(&web, handle, since, lag) {
                Ok(ev) => say(format!("bsky   {handle}: +{} posts", store.insert_events(&ev)?)),
                Err(e) => warn!("bluesky {handle} failed: {e:#}"),
            }
        }
    }
    if only.congress {
        let mut total = 0;
        for s in &settings.symbols {
            match congress::trades_for(&web, s, settings.secrets.bargo_key.as_deref()) {
                Ok(t) => total += store.insert_congress(&t)?,
                Err(e) => {
                    warn!("congress trades for {s} failed (free tier: 30 requests/day without a key): {e:#}");
                    break;
                }
            }
        }
        say(format!("congress: +{total} disclosures"));
    }
    Ok(())
}

/// Minute bars for `symbols` into `table` from `feed`, fetching only ranges (and holes inside
/// stored ranges) not already stored.
#[allow(clippy::too_many_arguments)]
fn backfill_bars(
    store: &mut Store,
    client: &AlpacaClient,
    symbols: &[String],
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    table: BarTable,
    feed: &str,
    say: &dyn Fn(String),
) -> Result<()> {
    // Trading calendar from SPY's signal bars, to find holes inside a symbol's stored range
    // (e.g. a stock the screener saved only on the days it picked it).
    let calendar = store.bar_days("SPY")?;
    let label = if table == BarTable::Exec { "sip" } else { "bars" };
    for s in symbols {
        let (f, l) = (store.first_bar_time_in(table, s)?, store.last_bar_time_in(table, s)?);
        let mut ranges = missing(f, l, start, end);
        if let (Some(f), Some(l)) = (f, l)
            && (s != "SPY" || table == BarTable::Exec)
        {
            let have = store.bar_days_in(table, s)?;
            let (fd, ld) = (f.with_timezone(&ET).date_naive(), l.with_timezone(&ET).date_naive());
            let holes: Vec<NaiveDate> = calendar.range(fd..=ld).filter(|d| !have.contains(d)).copied().collect();
            let mut i = 0;
            while i < holes.len() {
                // Group days that are consecutive in the calendar into one request.
                let mut j = i;
                while j + 1 < holes.len() && calendar.range(holes[j]..=holes[j + 1]).count() == 2 {
                    j += 1;
                }
                ranges.push((et_at(holes[i], hm(0, 0)).to_utc(), et_at(holes[j], hm(23, 59)).to_utc()));
                i = j + 1;
            }
        }
        for (a, b) in ranges {
            let bars = client.bars_tf(std::slice::from_ref(s), "1Min", a, b, feed)?;
            let list: Vec<_> = bars.get(s).into_iter().flatten().filter(|b| in_session(&b.ts)).cloned().collect();
            let n = store.insert_bars_in(table, s, &list)?;
            say(format!("{label:<6} {s:<6} {} .. {}: +{n}", a.date_naive(), b.date_naive()));
        }
    }
    Ok(())
}

/// Load bars, scored events and congress trades for [from, to) into a backtestable form.
pub fn load(settings: &Settings, store: &Store, pipeline: &Pipeline, from: DateTime<Utc>, to: DateTime<Utc>) -> Result<MarketData> {
    let symbols = data_symbols(settings);
    let watch: HashSet<String> = symbols.iter().cloned().collect();
    let mut bars = BTreeMap::new();
    for s in &symbols {
        let list = store.load_bars(s, from, to)?;
        if !list.is_empty() {
            bars.insert(s.clone(), list);
        }
    }
    let events = store
        .load_events(from - Duration::days(4), to)?
        .iter()
        .map(|e| ScoredEvent { at: e.available_at, impact: pipeline.impact(e, &watch) })
        .filter(|e| !e.impact.keys.is_empty() || e.impact.political)
        .collect();
    let congress = store.load_congress((from - Duration::days(40)).date_naive())?;
    let mut md = MarketData::new(bars, events, congress);
    if settings.exec_sip {
        let mut missing = Vec::new();
        for s in &symbols {
            let list = store.load_bars_in(BarTable::Exec, s, from, to)?;
            if list.is_empty() {
                missing.push(s.clone());
            } else {
                md.set_exec(s, list);
            }
        }
        if !missing.is_empty() {
            warn!("no SIP bars for {}: fills and stops use signal bars (`backfill --only sip`)", missing.join(","));
        }
    }
    if settings.screen.enabled {
        let screened = screen::screen_days(store, &settings.screen, &md.days, &symbols)?;
        let mut per_symbol: BTreeMap<String, Vec<crate::models::Bar>> = BTreeMap::new();
        let mut exec: BTreeMap<String, Vec<crate::models::Bar>> = BTreeMap::new();
        let mut missing = 0;
        for (day, picks) in &screened.picks {
            for p in picks {
                let (a, b) = (et_at(*day, hm(0, 0)).to_utc(), et_at(*day, hm(23, 59)).to_utc());
                let list = store.load_bars(&p.symbol, a, b)?;
                if list.is_empty() {
                    missing += 1;
                }
                per_symbol.entry(p.symbol.clone()).or_default().extend(list);
                if settings.exec_sip {
                    exec.entry(p.symbol.clone()).or_default().extend(store.load_bars_in(BarTable::Exec, &p.symbol, a, b)?);
                }
            }
        }
        for (sym, list) in exec {
            if !list.is_empty() {
                md.set_exec(&sym, list);
            }
        }
        if missing > 0 {
            warn!("{missing} screened stock-days have no minute bars: run `daytrader backfill`");
        }
        let mut daily = screened.daily;
        for (sym, list) in per_symbol {
            md.add_screened(&sym, list, daily.remove(&sym).unwrap_or_default());
        }
        md.screen_picks = screened.picks;
    }
    Ok(md)
}
