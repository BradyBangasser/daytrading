//! Live/paper trading loop. One thread runs the engine (deterministic, same code as the
//! backtests); source threads push events into a channel that it drains every minute.
use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::sleep;
use std::time::Duration as StdDuration;

use anyhow::Result;
use chrono::{DateTime, Duration, NaiveDate, Timelike, Utc};
use tracing::{error, info, warn};

use crate::backtest::{ScoredEvent, HISTORY_DAYS};
use crate::broker::alpaca::{AlpacaBroker, AlpacaClient};
use crate::broker::Broker;
use crate::config::Settings;
use crate::data::{self, data_symbols, Only};
use crate::engine::Engine;
use crate::learn::selector::{self, describe_filter, DayCache};
use crate::history::{DaySummary, Ohlcv};
use crate::models::{et_at, hm, session_close, session_open, Event, EtTime, ET};
use crate::screen;
use crate::sentiment::Pipeline;
use crate::sources::{alpaca_news, bluesky, http, truth_social};
use crate::store::Store;

pub fn check_account(client: &AlpacaClient) -> Result<f64> {
    let a = client.account()?;
    let equity: f64 = a["equity"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0.0);
    info!(
        "account {} | status {} | equity {} | buying power {} | multiplier {}",
        a["account_number"], a["status"], a["equity"], a["buying_power"], a["multiplier"]
    );
    if a["trading_blocked"] == true || a["account_blocked"] == true {
        anyhow::bail!("account is blocked from trading");
    }
    // FINRA retired the $25k pattern-day-trader rule on 2026-06-04; Alpaca now applies
    // intraday margin instead. Margin (and so shorting) still needs $2,000.
    if equity < 2_000.0 {
        warn!("equity under $2,000: no margin, so no short selling and 1x buying power");
    }
    Ok(equity)
}

fn spawn_pollers(settings: &Settings, tx: Sender<Event>) {
    let cfg = settings.sentiment.clone();
    if settings.sources.alpaca_news {
        alpaca_news::spawn(
            settings.secrets.alpaca_key.clone(),
            settings.secrets.alpaca_secret.clone(),
            cfg.lag(crate::models::SourceKind::AlpacaNews),
            tx.clone(),
        );
    }
    if settings.sources.truth_social {
        let (tx, lag) = (tx.clone(), cfg.lag(crate::models::SourceKind::TruthSocial));
        std::thread::spawn(move || {
            let web = http();
            loop {
                match truth_social::latest(&web, lag) {
                    Ok(ev) => {
                        if ev.into_iter().any(|e| tx.send(e).is_err()) {
                            return;
                        }
                    }
                    Err(e) => warn!("truth social poll failed: {e:#}"),
                }
                sleep(StdDuration::from_secs(60));
            }
        });
    }
    if settings.sources.bluesky && !settings.sources.bluesky_handles.is_empty() {
        let (tx, lag) = (tx, cfg.lag(crate::models::SourceKind::Bluesky));
        let handles = settings.sources.bluesky_handles.clone();
        std::thread::spawn(move || {
            let web = http();
            let mut since = Utc::now() - Duration::days(1);
            loop {
                let polled_at = Utc::now();
                for h in &handles {
                    match bluesky::posts(&web, h, since, lag) {
                        Ok(ev) => {
                            if ev.into_iter().any(|e| tx.send(e).is_err()) {
                                return;
                            }
                        }
                        Err(e) => warn!("bluesky {h} poll failed: {e:#}"),
                    }
                }
                since = polled_at - Duration::minutes(10);
                sleep(StdDuration::from_secs(60));
            }
        });
    }
}

struct Live {
    settings: Settings,
    client: AlpacaClient,
    store: Store,
    pipeline: Pipeline,
    engine: Engine<AlpacaBroker>,
    watch: HashSet<String>,
    seen: HashSet<String>,
    pending: Vec<ScoredEvent>,
    last_seen: HashMap<String, EtTime>,
    session: Option<NaiveDate>,
    mode: &'static str,
    /// Screener: liquid stocks and their recent history, loaded before the open.
    screen_hist: HashMap<String, Vec<DaySummary>>,
    screened_today: bool,
    /// Today's screened stocks (traded in addition to the configured symbols).
    extra: Vec<String>,
}

impl Live {
    fn accept(&mut self, ev: &Event, now: DateTime<Utc>) -> Result<()> {
        if !self.seen.insert(format!("{}:{}", ev.source.as_str(), ev.id)) {
            return Ok(());
        }
        self.store.insert_events(std::slice::from_ref(ev))?;
        if ev.available_at < now - Duration::hours(18) {
            return Ok(()); // old item re-sent by a poller: stored, but not news anymore
        }
        let impact = self.pipeline.impact(ev, &self.watch);
        if !impact.keys.is_empty() {
            let short: String = ev.text.chars().take(100).collect();
            info!("{} {:?}: {} | {}", ev.source.as_str(), impact.keys, impact.score.matched.join("; "), short);
        }
        if !impact.keys.is_empty() || impact.political {
            // Live: never earlier than when we actually received it.
            self.pending.push(ScoredEvent { at: ev.available_at.max(now.min(ev.available_at + Duration::hours(1))), impact });
        }
        Ok(())
    }

    /// Before the first bar of a session: refresh data, pick strategies, train the filter,
    /// and load overnight events.
    fn prepare_session(&mut self, today: NaiveDate) -> Result<()> {
        let s = &self.settings;
        let days_needed = ((s.selector.lookback_days.max(s.filter.lookback_days)) as f64 * 1.6) as i64 + 5;
        data::backfill(s, &mut self.store, Some(&self.client), days_needed, Only::all(s), false)?;

        let now = Utc::now();
        let md = data::load(s, &self.store, &self.pipeline, now - Duration::days(days_needed), now)?;
        let idx = md.days.partition_point(|d| *d < today);
        let sim = s.sim_config();
        let mut cache = DayCache::default();
        self.engine.assignments.clear();
        if !s.selector.enabled {
            let spec = s.strategy(&s.default_strategy).ok_or_else(|| anyhow::anyhow!("unknown default_strategy {}", s.default_strategy))?;
            info!("selector off: trading {} on {}", spec.label(), s.symbols.join(","));
            for sym in &s.symbols {
                self.engine.assignments.insert(sym.clone(), spec.clone());
            }
        }
        info!("strategy selection for {today}:");
        for sym in s.symbols.iter().filter(|_| s.selector.enabled) {
            let past = &md.days[idx.saturating_sub(s.selector.lookback_days)..idx];
            let c = selector::choose(sym, &s.candidates, past, &mut cache, &md, &sim, &s.selector)?;
            info!("  {}", c.describe());
            self.store.log_decision(today, &c)?;
            if let Some(spec) = c.spec {
                self.engine.assignments.insert(sym.clone(), spec);
            }
        }
        self.engine.filter = None;
        if s.filter.enabled {
            let window = &md.days[idx.saturating_sub(s.filter.lookback_days)..idx];
            for sym in &s.symbols {
                for (ci, spec) in s.candidates.iter().enumerate() {
                    for d in window {
                        cache.trades(ci, spec, sym, *d, &md, &sim)?;
                    }
                }
            }
            self.engine.filter = selector::train_filter(&cache, window, &s.filter);
            match &self.engine.filter {
                Some(f) => info!("trade filter:\n{}", describe_filter(f)),
                None => info!("trade filter: not enough history yet, trading unfiltered"),
            }
        }
        self.engine.congress_bias = md.congress_bias(today, &s.symbols);
        self.engine.history = data_symbols(s)
            .into_iter()
            .map(|sym| {
                let h = md.history(&sym, today, HISTORY_DAYS).to_vec();
                (sym, h)
            })
            .collect();

        self.extra.clear();
        self.screened_today = false;
        self.screen_hist.clear();
        if s.screen.enabled {
            let cfg = s.screen.clone();
            let core = data_symbols(s);
            let pad = cfg.lookback as i64 * 2 + 10;
            let say = |m: String| info!("{m}");
            if let Err(e) = screen::backfill(&mut self.store, &self.client, &cfg, &core, pad, &say) {
                warn!("screener data refresh failed: {e:#}");
            }
            let liquid: HashSet<String> =
                self.store.liquid_symbols(today, cfg.lookback, cfg.min_avg_volume, cfg.min_price)?.into_iter().collect();
            let yesterday = today - Duration::days(1);
            self.screen_hist = self
                .store
                .load_screen(yesterday - Duration::days(pad), yesterday, pad)?
                .into_iter()
                .filter(|(sym, _)| liquid.contains(sym) && !core.contains(sym))
                .map(|(sym, mut v)| {
                    v.retain(|d| d.day < today);
                    let keep = v.len().saturating_sub(HISTORY_DAYS);
                    (sym, v.split_off(keep))
                })
                .collect();
            info!("screener: {} liquid stocks ready for the 9:35 scan", self.screen_hist.len());
        }

        // Overnight and pre-market events count toward today's sentiment.
        let prev_close = md.days[..idx].last().map_or(now - Duration::hours(18), |d| et_at(*d, session_close()).to_utc());
        for e in self.store.load_events(prev_close, now + Duration::hours(1))? {
            self.accept(&e, e.available_at)?;
        }
        self.last_seen.clear();
        Ok(())
    }

    /// Rank liquid stocks by their 9:30-9:35 volume and start trading the top bullish ones.
    fn run_screen(&mut self, today: NaiveDate) -> Result<()> {
        let cfg = self.settings.screen.clone();
        let symbols: Vec<String> = self.screen_hist.keys().cloned().collect();
        let mut data: HashMap<String, Vec<DaySummary>> = HashMap::new();
        for chunk in symbols.chunks(200) {
            let bars = self.client.bars_tf(chunk, "5Min", et_at(today, session_open()).to_utc(), et_at(today, hm(9, 31)).to_utc(), self.client.feed())?;
            for (sym, list) in bars {
                let Some(b) = list.iter().find(|b| b.ts.time() == session_open()) else { continue };
                let mut h = self.screen_hist[&sym].clone();
                let open5 = Ohlcv { open: b.open, high: b.high, low: b.low, close: b.close, volume: b.volume };
                h.push(DaySummary { day: today, open: b.open, high: b.high, low: b.low, close: b.close, volume: b.volume, open5: Some(open5), moves: None });
                data.insert(sym, h);
            }
        }
        let picks = screen::rank(today, &data, &cfg);
        info!("screener: {} stocks with opening bars; top relative volume:", data.len());
        for p in &picks {
            let what = match (p.bullish(), cfg.tradable(p)) {
                (true, _) => "up -> watching for a breakout above the range",
                (false, true) => "down -> watching for a break below the range (short)",
                (false, false) => "down -> skipped (long only)",
            };
            info!("  {:<6} {:>5.1}x  {what}", p.symbol, p.rvol);
            if cfg.tradable(p) && !self.engine.assignments.contains_key(&p.symbol) {
                self.engine.assignments.insert(p.symbol.clone(), cfg.strategy.clone());
                self.engine.history.insert(p.symbol.clone(), self.screen_hist[&p.symbol].clone());
                self.extra.push(p.symbol.clone());
            }
        }
        Ok(())
    }

    fn tick(&mut self, rx: &Receiver<Event>) -> Result<Option<StdDuration>> {
        let now = Utc::now();
        while let Ok(ev) = rx.try_recv() {
            self.accept(&ev, now)?;
        }
        let clock = self.client.clock()?;
        if !clock.is_open {
            let wait = (clock.next_open - now).num_seconds().clamp(30, 60);
            if now.second() < 2 && now.minute().is_multiple_of(30) {
                info!("market closed; next open {}", clock.next_open.with_timezone(&ET));
            }
            return Ok(Some(StdDuration::from_secs(wait as u64)));
        }
        let today = now.with_timezone(&ET).date_naive();
        if self.session != Some(today) {
            self.prepare_session(today)?;
            self.session = Some(today);
        }
        let close_by = (clock.next_close - Duration::minutes(5)).with_timezone(&ET).time();
        self.engine.flatten_at = self.settings.flatten_time()?.min(close_by);

        if self.settings.screen.enabled && !self.screened_today && now.with_timezone(&ET).time() >= hm(9, 35) + Duration::seconds(20) {
            self.screened_today = true;
            if let Err(e) = self.run_screen(today) {
                warn!("screener failed today: {e:#}");
            }
        }

        let mut feed = data_symbols(&self.settings);
        feed.extend(self.extra.iter().cloned());
        let open = et_at(today, session_open());
        let start = feed.iter().map(|s| self.last_seen.get(s).map_or(open, |t| *t + Duration::minutes(1))).min().unwrap_or(open);
        let halted = crate::manager::is_halted(&self.store)?;
        if halted && now.second() < 5 && now.minute().is_multiple_of(15) {
            warn!("trading halted (`daytrader resume` to re-enable): no new entries");
        }
        let bars = self.client.bars(&feed, start.to_utc(), now)?;
        let mut merged: Vec<_> = bars.iter().flat_map(|(s, list)| list.iter().map(move |b| (s.clone(), b.clone()))).collect();
        merged.sort_by(|a, b| a.1.ts.cmp(&b.1.ts).then_with(|| a.0.cmp(&b.0)));
        self.pending.sort_by_key(|e| e.at);
        for (sym, bar) in merged {
            if bar.end_utc() > now || self.last_seen.get(&sym).is_some_and(|t| bar.ts <= *t) {
                continue; // incomplete or already processed
            }
            let ready = self.pending.partition_point(|e| e.at <= bar.end_utc());
            for e in self.pending.drain(..ready) {
                self.engine.on_event(&e.impact, e.at);
            }
            // Stale bars (startup catch-up) only warm up indicators.
            // Kill switch (`daytrader halt`): keep processing bars, place no new orders.
            self.engine.trading_enabled = now - bar.end_utc() < Duration::seconds(90) && !halted;
            self.engine.on_bar(&sym, &bar)?;
            self.last_seen.insert(sym, bar.ts);
        }
        if now.with_timezone(&ET).time() >= self.engine.flatten_at && !self.engine.broker.open_symbols()?.is_empty() {
            self.engine.flatten_all("end of day")?;
        }
        for sig in std::mem::take(&mut self.engine.signals) {
            self.store.log_signal(&sig, self.mode)?;
        }
        Ok(None)
    }
}

pub fn run(settings: Settings, live: bool) -> Result<()> {
    let client = AlpacaClient::new(&settings.secrets.alpaca_key, &settings.secrets.alpaca_secret, live, &settings.data_feed)?;
    info!(
        "starting {} trading | symbols {} | candidates {}",
        if live { "LIVE (REAL MONEY)" } else { "PAPER" },
        settings.symbols.join(","),
        settings.candidates.len()
    );
    check_account(&client)?;
    let swing_held = settings.manager.held_symbols();
    if let Some(s) = settings.symbols.iter().find(|s| swing_held.contains(s)) {
        anyhow::bail!("{s} is both a day-trading symbol and a [manager] holding; remove it from one of them");
    }
    if client.positions()?.iter().any(|p| p["symbol"].as_str().is_some_and(|s| swing_held.iter().any(|h| h == s))) {
        warn!(
            "the account holds the slow strategy's {}: the day trader leaves it alone, sizes from whole-account equity, and its daily-loss stop ignores that fund's moves",
            swing_held.join("/")
        );
    }
    let store = Store::open(&settings.database)?;
    let pipeline = Pipeline::load(&settings.config_dir, settings.sentiment.clone())?;
    let watch = data_symbols(&settings).into_iter().collect();
    let mut engine = Engine::new(AlpacaBroker { client: client.clone(), ignore: swing_held.clone(), excluded_cache: None }, settings.risk.clone(), settings.flatten_time()?, settings.sentiment.book());
    engine.record_signals = true;
    let (tx, rx) = mpsc::channel();
    spawn_pollers(&settings, tx);
    let mut bot = Live {
        settings,
        client,
        store,
        pipeline,
        engine,
        watch,
        seen: HashSet::new(),
        pending: Vec::new(),
        last_seen: HashMap::new(),
        session: None,
        mode: if live { "live" } else { "paper" },
        screen_hist: HashMap::new(),
        screened_today: false,
        extra: Vec::new(),
    };
    loop {
        let wait = match bot.tick(&rx) {
            Ok(Some(w)) => w,
            Ok(None) => {
                let now = Utc::now();
                StdDuration::from_millis((63_000 - (now.second() as u64 * 1000 + now.timestamp_subsec_millis() as u64)).max(1000))
            }
            Err(e) => {
                error!("loop error: {e:#}");
                StdDuration::from_secs(30)
            }
        };
        sleep(wait);
    }
}
