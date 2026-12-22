//! daytrader: an intraday trading bot for US stocks on Alpaca that combines technical
//! strategies with news and political-post sentiment, picks the strategy that has been
//! working per symbol, and learns which setups to skip.
mod backtest;
mod broker;
mod config;
mod data;
mod engine;
mod history;
mod indicators;
mod learn;
mod live;
mod manager;
mod models;
mod notify;
mod risk;
mod screen;
mod server;
mod sim;
mod sentiment;
mod sources;
mod store;
mod strategy;
mod penny;
mod swing;
mod synthetic;
mod tax;
mod ui;

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use chrono::{Duration, Utc};
use clap::{Parser, Subcommand};
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

use crate::backtest::{buy_and_hold, run_fixed, run_screened, MarketData, TABLE_HEADER};
use crate::broker::alpaca::AlpacaClient;
use crate::config::Settings;
use crate::data::{data_symbols, Only};
use crate::learn::selector::{self, describe_filter, walk_forward, DayCache};
use crate::sentiment::Pipeline;
use crate::store::Store;
use crate::strategy::STRATEGY_KINDS;

#[derive(Parser)]
#[command(name = "daytrader", about = "Intraday trading bot for Alpaca with news & political sentiment")]
struct Cli {
    /// Directory holding settings.toml, lexicon.toml, entities.toml.
    #[arg(long, default_value = "config", global = true)]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Check API keys and show the account and open positions.
    Account,
    /// Show what's in the local database.
    Status,
    /// Download bars, news, posts and congressional trades into the local database.
    Backfill {
        #[arg(long, default_value_t = 180)]
        days: i64,
        /// Comma-separated subset: bars,news,truth,bluesky,congress,screen,sip (sip = consolidated bars for backtest fills)
        #[arg(long)]
        only: Option<String>,
    },
    /// Simulate on stored (or synthetic) data.
    Backtest {
        /// Run one fixed strategy: vwap_ema | orb | news_momentum | noise_breakout | late_momentum | orb_sip (default from settings).
        #[arg(long)]
        strategy: Option<String>,
        /// Pick strategies day by day from trailing results and learn a trade filter,
        /// compared against every fixed strategy and buy & hold.
        #[arg(long)]
        walk_forward: bool,
        /// Calendar days of stored history (trading days with --synthetic).
        #[arg(long, default_value_t = 120)]
        days: i64,
        /// Random-walk data: tests the plumbing, says nothing about real performance.
        #[arg(long)]
        synthetic: bool,
        #[arg(long)]
        symbols: Option<String>,
        #[arg(long)]
        trades_out: Option<PathBuf>,
        /// Only the stocks-in-play screener's picks, traded with [screen] strategy.
        #[arg(long)]
        screened: bool,
    },
    /// Score text with the keyword lexicon, or show scores of recent stored events.
    Sentiment {
        text: Option<String>,
        #[arg(long)]
        recent: Option<usize>,
    },
    /// Show which strategy would be chosen for each symbol today, and why.
    Select,
    /// Slow strategies (hold weeks to months) against buy & hold SPY, on daily data since 2016.
    Swing {
        /// Download adjusted daily bars first.
        #[arg(long)]
        fetch: bool,
        /// First day of the test (earlier days are used only to warm up the rules).
        #[arg(long)]
        from: Option<chrono::NaiveDate>,
        #[arg(long)]
        to: Option<chrono::NaiveDate>,
        /// Trading cost per dollar traded, in basis points.
        #[arg(long, default_value_t = 5.0)]
        cost_bps: f64,
        /// Instead: study leverage on Ken French's daily US market returns since 1926
        /// (path to F-F_Research_Data_Factors_daily.csv).
        #[arg(long)]
        leverage_history: Option<PathBuf>,
    },
    /// Manage the high-risk sleeve ([manager]): 3x S&P fund while SPY is above its 200-day
    /// average (else cash), crypto trend, deposits, tax-loss harvesting, then a summary.
    /// Run once a day after 4:20pm ET.
    Manage {
        /// Show the plan without sending orders.
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        live: bool,
        #[arg(long)]
        yes_real_money: bool,
    },
    /// Positions, estimated taxes, the result against SPY and alerts (no orders).
    Report {
        #[arg(long)]
        live: bool,
    },
    /// Kill switch: no new orders from `manage` or `run` until `resume`.
    Halt {
        /// Also cancel open orders and sell everything the manager holds.
        #[arg(long)]
        flatten: bool,
        #[arg(long)]
        live: bool,
        #[arg(long)]
        yes_real_money: bool,
    },
    /// Lift the kill switch.
    Resume,
    /// Send a test push notification (ntfy settings in .env).
    NotifyTest,
    /// Simulate thousands of futures for the manager's strategy from real history
    /// ([projection] in settings.toml) and show the range of outcomes vs SPY.
    Project {
        /// Simulated futures (default: [projection] paths).
        #[arg(long)]
        paths: Option<usize>,
        /// Starting amount (default: the account's equity).
        #[arg(long)]
        start: Option<f64>,
        /// Random seed, to repeat a run.
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// Also compare leverage and crypto variants over several independent runs.
        #[arg(long)]
        compare: bool,
    },
    /// Always on: daily manager run, optional paper day trader, and a dashboard at
    /// http://127.0.0.1:8642 ([server] in settings.toml). Meant to run as a service.
    Serve {
        #[arg(long)]
        live: bool,
        #[arg(long)]
        yes_real_money: bool,
    },
    /// Penny-stock study: classic gap and momentum trades on low-priced stocks, all US
    /// stocks including delisted ones, after spread costs.
    Penny {
        /// Download split-adjusted daily bars for every US stock first (several minutes).
        #[arg(long)]
        fetch: bool,
        /// First day to download (default: 4 years ago).
        #[arg(long)]
        from: Option<chrono::NaiveDate>,
        /// Only stocks that closed at or below this price the day before.
        #[arg(long, default_value_t = 5.0)]
        max_price: f64,
        /// Only stocks trading at least this many dollars a day (20-day average).
        #[arg(long, default_value_t = 500_000.0)]
        min_dollar_volume: f64,
        /// Positions per day, each this fraction of the account.
        #[arg(long, default_value_t = 5)]
        positions: usize,
        /// Instead: minute-by-minute test of the gap_fade short strategy on stocks gapping
        /// up at least this much (e.g. 0.2 = 20%), downloading minute bars as needed.
        #[arg(long)]
        fade: Option<f64>,
        /// Slippage per side for the minute test, in basis points (penny spreads are wide).
        #[arg(long, default_value_t = 60.0)]
        slippage_bps: f64,
    },
    /// Trade in real time (paper by default).
    Run {
        #[arg(long)]
        live: bool,
        #[arg(long)]
        yes_real_money: bool,
    },
}

fn init_logging(cmd: &Cmd) -> Result<()> {
    let default = match cmd {
        Cmd::Run { .. } | Cmd::Serve { .. } | Cmd::Account => "info",
        _ => "warn",
    };
    let filter = || EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default));
    let stdout = fmt::layer().with_target(false).with_filter(filter());
    if matches!(cmd, Cmd::Run { .. } | Cmd::Serve { .. }) {
        std::fs::create_dir_all("logs")?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(format!("logs/{}.log", Utc::now().format("%Y-%m-%d")))?;
        let file_layer = fmt::layer().with_ansi(false).with_target(false).with_writer(std::sync::Mutex::new(file)).with_filter(filter());
        tracing_subscriber::registry().with(stdout).with(file_layer).init();
    } else {
        tracing_subscriber::registry().with(stdout).init();
    }
    Ok(())
}

fn alpaca(settings: &Settings, live: bool) -> Result<AlpacaClient> {
    if !settings.has_alpaca() {
        bail!("set ALPACA_API_KEY and ALPACA_API_SECRET in .env (copy .env.example)");
    }
    AlpacaClient::new(&settings.secrets.alpaca_key, &settings.secrets.alpaca_secret, live, &settings.data_feed)
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    init_logging(&cli.cmd)?;
    let mut settings = Settings::load(&cli.config)?;
    let live_flag = matches!(cli.cmd, Cmd::Run { live: true, .. } | Cmd::Manage { live: true, .. } | Cmd::Serve { live: true, .. } | Cmd::Halt { live: true, .. });
    notify::init(&settings, live_flag);

    match cli.cmd {
        Cmd::Account => {
            let client = alpaca(&settings, settings.secrets.trading_mode == "live")?;
            live::check_account(&client)?;
            for p in client.positions()? {
                println!("  {}: {} @ {}  unrealized P/L {}", p["symbol"], p["qty"], p["avg_entry_price"], p["unrealized_pl"]);
            }
        }
        Cmd::Status => {
            let store = Store::open(&settings.database)?;
            println!("database {}\n{}", settings.database.display(), store.summary()?);
        }
        Cmd::Backfill { days, only } => {
            let mut store = Store::open(&settings.database)?;
            let client = settings.has_alpaca().then(|| alpaca(&settings, false)).transpose()?;
            let mut o = Only::all(&settings);
            if let Some(list) = only {
                let has = |k: &str| list.split(',').any(|x| x.trim() == k);
                o = Only { bars: has("bars"), news: has("news"), truth: has("truth"), bluesky: has("bluesky"), congress: has("congress"), screen: has("screen"), sip: has("sip") };
            }
            data::backfill(&settings, &mut store, client.as_ref(), days, o, true)?;
            println!("\n{}", store.summary()?);
        }
        Cmd::Backtest { strategy, walk_forward: wf, days, synthetic, symbols, trades_out, screened } => {
            if let Some(list) = symbols {
                settings.symbols = list.split(',').map(|s| s.trim().to_uppercase()).filter(|s| !s.is_empty()).collect();
            }
            let md = if synthetic {
                let dates = synthetic::weekdays_ending(Utc::now().date_naive() - Duration::days(1), days as usize);
                let bars: BTreeMap<_, _> = data_symbols(&settings)
                    .into_iter()
                    .enumerate()
                    .map(|(i, s)| (s, synthetic::bars(&dates, i as u64 + 1, 100.0 + 50.0 * i as f64)))
                    .collect();
                println!("SYNTHETIC random-walk data: this tests the plumbing only.\n");
                MarketData::new(bars, vec![], vec![])
            } else {
                let store = Store::open(&settings.database)?;
                let pipeline = Pipeline::load(&settings.config_dir, settings.sentiment.clone())?;
                let md = data::load(&settings, &store, &pipeline, Utc::now() - Duration::days(days), Utc::now())?;
                if md.days.is_empty() {
                    bail!("no stored bars in the last {days} days: run `daytrader backfill --days {days}` (or use --synthetic)");
                }
                md
            };
            println!(
                "{} sessions ({} .. {}), {} symbols, {} sentiment events, {} congress trades",
                md.days.len(),
                md.days.first().unwrap(),
                md.days.last().unwrap(),
                settings.symbols.len(),
                md.events.len(),
                md.congress.len()
            );
            if screened {
                if md.screen_picks.is_empty() {
                    bail!("no screener picks: set [screen] enabled = true and run `daytrader backfill --only screen`");
                }
                let r = run_screened(&md, &settings.screen.strategy, &settings.sim_config(), &md.days)?;
                println!("\n== {} on {} screened days ==\n{}", r.name, md.screen_picks.len(), r.summary());
                if let Some(p) = trades_out {
                    r.write_trades_csv(&p)?;
                }
            } else if wf {
                run_walk_forward(&settings, &md, trades_out)?;
            } else {
                let kind = strategy.unwrap_or_else(|| settings.default_strategy.clone());
                let spec = settings.strategy(&kind).with_context(|| format!("unknown strategy {kind}; choose {STRATEGY_KINDS:?}"))?;
                let r = run_fixed(&md, &settings.symbols, &spec, &settings.sim_config(), &md.days)?;
                println!("\n== {} ==\n{}", r.name, r.summary());
                if let Some(bh) = buy_and_hold(&md, "SPY", settings.starting_cash, &md.days) {
                    println!("Buy & hold SPY over the same period: {:+.2}%", bh.return_pct());
                }
                if let Some(p) = trades_out {
                    r.write_trades_csv(&p)?;
                    println!("trades written to {}", p.display());
                }
            }
        }
        Cmd::Manage { dry_run, live, yes_real_money } => {
            if live && (settings.secrets.trading_mode != "live" || !yes_real_money) {
                bail!("live trading needs TRADING_MODE=live in .env AND --live --yes-real-money");
            }
            let client = alpaca(&settings, live)?;
            let store = Store::open(&settings.database)?;
            println!("{} account", if live { "LIVE (REAL MONEY)" } else { "PAPER" });
            let lev = sim::active_leverage(&store, &settings.projection);
            print!("{}", manager::manage(&client, &store, &settings.manager.for_leverage(lev), dry_run)?);
        }
        Cmd::Report { live } => {
            let client = alpaca(&settings, live)?;
            let book = manager::load_book(&client)?;
            print!("{}", manager::report(&client, &settings.manager, &book)?);
        }
        Cmd::Halt { flatten, live, yes_real_money } => {
            if live && flatten && (settings.secrets.trading_mode != "live" || !yes_real_money) {
                bail!("selling in the live account needs TRADING_MODE=live in .env AND --live --yes-real-money");
            }
            let client = alpaca(&settings, live)?;
            let store = Store::open(&settings.database)?;
            print!("{}", manager::halt(&client, &store, &settings.manager, flatten)?);
        }
        Cmd::Serve { live, yes_real_money } => {
            if live && (settings.secrets.trading_mode != "live" || !yes_real_money) {
                bail!("live trading needs TRADING_MODE=live in .env AND --live --yes-real-money");
            }
            alpaca(&settings, live)?;
            server::serve(settings, live)?;
        }
        Cmd::Project { paths, start, seed, compare } => {
            let client = alpaca(&settings, false)?;
            let mut p = settings.projection.clone();
            if let Ok(store) = Store::open(&settings.database) {
                p.leverage = sim::active_leverage(&store, &settings.projection);
            }
            if let Some(n) = paths {
                p.paths = n;
            }
            let start = match start {
                Some(s) => s,
                None => manager::num(&client.account()?["equity"]),
            };
            let h = sim::load(&client, &settings.manager, &p)?;
            print!("{}", sim::report(&sim::project(&h, &settings.manager, &p, start, &[126, 252], seed)?));
            if compare {
                let v = sim::Variant::standard(&settings.manager, &p);
                print!("\n{}", sim::compare_report(&sim::compare(&h, &settings.manager, &p, &v, start, &[126, 252], seed)?));
            }
        }
        Cmd::NotifyTest => {
            match notify::push_configured() {
                Some(t) => println!("sending a test push to {t}"),
                None => println!("NTFY_TOPIC isn't set in .env: the alert is only saved for the dashboard"),
            }
            notify::send(notify::Kind::Test, "Test notification", "If you can read this on your phone, push alerts work.");
            std::thread::sleep(std::time::Duration::from_secs(5));
        }
        Cmd::Resume => {
            let store = Store::open(&settings.database)?;
            manager::set_halt(&store, None)?;
            notify::send(notify::Kind::Service, "Trading resumed", "Orders allowed again.");
            println!("resumed: orders allowed again");
        }
        Cmd::Swing { leverage_history: Some(path), .. } => {
            let days = swing::leverage::load(&path)?;
            if days.len() < 1000 {
                bail!("{} doesn't look like Ken French's daily factors file", path.display());
            }
            println!("{}", swing::leverage::report(&days)?);
        }
        Cmd::Swing { fetch, from, to, cost_bps, .. } => {
            let mut store = Store::open(&settings.database)?;
            let today = Utc::now().date_naive();
            if fetch {
                let client = alpaca(&settings, false)?;
                let n = swing::fetch(&mut store, &client, chrono::NaiveDate::from_ymd_opt(2015, 1, 1).unwrap(), today - Duration::days(1))?; // free plan: no SIP data from the last 15 minutes
                println!("stored {n} adjusted daily bars for {} ETFs", swing::UNIVERSE.len());
            }
            let prices = swing::Prices::load(&store)?;
            let from = from.unwrap_or(chrono::NaiveDate::MIN);
            let to = to.unwrap_or(today);
            println!("{}", swing::report(&prices, from, to, &swing::SimCost { bps: cost_bps })?);
        }
        Cmd::Penny { fade: Some(min_gap), max_price, min_dollar_volume, positions, slippage_bps, .. } => {
            run_gap_fade(&settings, min_gap, max_price, min_dollar_volume, positions, slippage_bps)?;
        }
        Cmd::Penny { fetch, from, max_price, min_dollar_volume, positions, .. } => {
            let mut store = Store::open(&settings.database)?;
            if fetch {
                let client = alpaca(&settings, false)?;
                let from = from.unwrap_or_else(penny::default_from);
                penny::fetch(&mut store, &client, from, Utc::now().date_naive() - Duration::days(1), &|m| println!("{m}"))?;
            }
            let days = penny::candidates(&store, max_price)?;
            let sessions = penny::sessions(&days);
            if sessions.len() < 20 {
                bail!("no penny-stock data: run `daytrader penny --fetch`");
            }
            let f = penny::Filter { max_price, min_dollar_volume, max_positions: positions.max(1) };
            println!("{}", penny::report(&days, &f, &sessions)?);
        }
        Cmd::Sentiment { text, recent } => {
            let pipeline = Pipeline::load(&settings.config_dir, settings.sentiment.clone())?;
            if let Some(text) = text {
                let i = pipeline.analyze(&text);
                println!("score   {:+.3} (raw {:+.2})", i.score.value, i.score.raw);
                println!("matched {}", if i.score.matched.is_empty() { "-".into() } else { i.score.matched.join("; ") });
                println!("tickers {}", if i.tickers.is_empty() { "-".into() } else { i.tickers.join(", ") });
                println!("market  {}", if i.market { "yes (affects market-wide sentiment)" } else { "no" });
            } else {
                let store = Store::open(&settings.database)?;
                let watch = Default::default();
                for e in store.recent_events(recent.unwrap_or(20))? {
                    let i = pipeline.impact(&e, &watch);
                    let short: String = e.text.chars().take(110).collect();
                    println!(
                        "{} {:<12} {:+.2} {:<18} {}",
                        e.published_at.with_timezone(&models::ET).format("%m-%d %H:%M"),
                        e.source.as_str(),
                        i.score.value,
                        i.keys.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(","),
                        short
                    );
                }
            }
        }
        Cmd::Select => {
            let store = Store::open(&settings.database)?;
            let pipeline = Pipeline::load(&settings.config_dir, settings.sentiment.clone())?;
            let lookback = settings.selector.lookback_days;
            let md = data::load(&settings, &store, &pipeline, Utc::now() - Duration::days(lookback as i64 * 2 + 10), Utc::now())?;
            let today = Utc::now().with_timezone(&models::ET).date_naive();
            let idx = md.days.partition_point(|d| *d < today);
            let past = &md.days[idx.saturating_sub(lookback)..idx];
            if past.len() < lookback {
                println!("note: only {} of {lookback} lookback sessions stored; run backfill for better choices", past.len());
            }
            let mut cache = DayCache::default();
            for sym in &settings.symbols {
                let c = selector::choose(sym, &settings.candidates, past, &mut cache, &md, &settings.sim_config(), &settings.selector)?;
                println!("{}", c.describe());
                for (label, score, n) in c.ranking.iter().take(3) {
                    let score = if score.is_finite() { format!("{score:+.3}") } else { "  n/a ".into() };
                    println!("         {score}  {n:>3} trades  {label}");
                }
            }
        }
        Cmd::Run { live, yes_real_money } => {
            if live && (settings.secrets.trading_mode != "live" || !yes_real_money) {
                bail!("live trading needs TRADING_MODE=live in .env AND --live --yes-real-money");
            }
            if !settings.has_alpaca() {
                bail!("set ALPACA_API_KEY and ALPACA_API_SECRET in .env");
            }
            live::run(settings, live)?;
        }
    }
    Ok(())
}

fn run_gap_fade(settings: &Settings, min_gap: f64, max_price: f64, min_dollar_volume: f64, per_day: usize, slippage_bps: f64) -> Result<()> {
    use std::collections::BTreeSet;
    use crate::strategy::StrategySpec;
    let mut store = Store::open(&settings.database)?;
    let client = alpaca(settings, false)?;
    let days = penny::candidates(&store, max_price)?;
    let picks = penny::fade::gappers(&days, min_gap, max_price, min_dollar_volume, per_day);
    let n: usize = picks.values().map(Vec::len).sum();
    println!(
        "{n} gaps of {:.0}%+ on {} days (stocks under ${max_price:.0}, ${:.0}k+/day traded, top {per_day} per day)",
        min_gap * 100.0,
        picks.len(),
        min_dollar_volume / 1e3
    );
    penny::fade::fetch_minutes(&mut store, &client, &picks, &|m| println!("{m}"))?;
    let symbols: BTreeSet<String> = picks.values().flatten().cloned().collect();
    let borrow = penny::fade::borrow_status(&store, &client, &symbols)?;
    let etb = borrow.values().filter(|b| b.1).count();
    let shortable = borrow.values().filter(|b| b.0).count();
    let etb_gaps = picks.values().flatten().filter(|s| borrow.get(*s).is_some_and(|b| b.1)).count();
    println!(
        "Alpaca today: {shortable} of {} stocks shortable, {etb} easy to borrow ({etb_gaps} of the {n} gaps)\n",
        symbols.len()
    );
    let md = penny::fade::load_market(&store, &picks)?;
    let mut cfg = settings.sim_config();
    cfg.slippage_bps = slippage_bps;
    println!("slippage {slippage_bps} bps per side; risk {:.1}% of equity per trade, max {} trades/day\n", cfg.risk.risk_per_trade * 100.0, cfg.risk.max_trades_per_day);
    println!("{TABLE_HEADER}");
    let all = |_: &str| true;
    let easy = |s: &str| borrow.get(s).is_some_and(|b| b.1);
    for (label, keep) in [("all gappers", &all as &dyn Fn(&str) -> bool), ("easy to borrow now", &easy)] {
        for (minutes, fill) in [(0, false), (5, false), (5, true), (15, false)] {
            let spec = StrategySpec::GapFade { min_gap, range_minutes: minutes, fill_target: fill };
            let mut r = penny::fade::run(&md, &picks, &spec, &cfg, keep)?;
            r.name = format!("{} {label}", r.name);
            println!("{}", r.table_row());
        }
    }
    Ok(())
}

fn run_walk_forward(settings: &Settings, md: &MarketData, trades_out: Option<PathBuf>) -> Result<()> {
    let lookback = settings.selector.lookback_days;
    if md.days.len() <= lookback + 5 {
        bail!("walk-forward needs more than {} sessions (lookback {lookback} + test days); got {}", lookback + 5, md.days.len());
    }
    let test_days = &md.days[lookback..];
    let sim = settings.sim_config();
    println!(
        "walk-forward: first {lookback} sessions are warm-up only; testing {} sessions ({} .. {})\n",
        test_days.len(),
        test_days[0],
        test_days.last().unwrap()
    );
    let mut rows = Vec::new();
    for kind in STRATEGY_KINDS {
        if let Some(spec) = settings.candidates.iter().find(|c| c.kind() == kind) {
            let mut r = run_fixed(md, &settings.symbols, spec, &sim, test_days)?;
            r.name = format!("fixed {}", spec.kind());
            rows.push(r);
        }
    }
    let mut cache = DayCache::default();
    let wf = |name: &str, filter: bool, screen: bool, cache: &mut DayCache| {
        let screen_spec = (screen && settings.screen.enabled).then_some(&settings.screen.strategy);
        walk_forward(name, md, &settings.symbols, &settings.candidates, &sim, &settings.selector, filter.then_some(&settings.filter), screen_spec, test_days, cache)
    };
    let plain = wf("selector", false, false, &mut cache)?;
    let filtered = wf("selector + learned filter", true, false, &mut cache)?;
    rows.push(plain.result.clone());
    rows.push(filtered.result.clone());
    let mut full = None;
    if settings.screen.enabled {
        let mut r = run_screened(md, &settings.screen.strategy, &sim, test_days)?;
        r.name = format!("screened stocks in play ({})", settings.screen.strategy.kind());
        rows.push(r);
        let s = wf("selector + filter + screened", true, true, &mut cache)?;
        rows.push(s.result.clone());
        full = Some(s);
    }
    if let Some(bh) = buy_and_hold(md, "SPY", settings.starting_cash, test_days) {
        rows.push(bh);
    }
    println!("{TABLE_HEADER}");
    for r in &rows {
        println!("{}", r.table_row());
    }
    println!("\n== selector + learned filter ==\n{}", filtered.result.summary());
    match &filtered.last_filter {
        Some(f) => println!("Trade filter as of the last day:\n{}", describe_filter(f)),
        None => println!("Trade filter: never had {} training trades, so it never activated.", settings.filter.min_samples),
    }
    if let Some((day, choices)) = filtered.decisions.last() {
        println!("Choices on {day}:");
        for c in choices {
            println!("  {}", c.describe());
        }
    }
    if let Some(s) = &full {
        println!("\n== selector + filter + screened stocks in play ==\n{}", s.result.summary());
        let days_with = md.screen_picks.range(test_days[0]..).count();
        println!("Screener: picks on {days_with} of {} test days", test_days.len());
    }
    if let Some(p) = trades_out {
        full.as_ref().unwrap_or(&filtered).result.write_trades_csv(&p)?;
        println!("\ntrades written to {}", p.display());
    }
    Ok(())
}
