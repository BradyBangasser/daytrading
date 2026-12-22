//! Historical simulation. Days are simulated one at a time through the real Engine, with
//! sentiment events revealed only once their `available_at` has passed.
use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

use anyhow::Result;
use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};

use crate::broker::{Broker, SimBroker};
use crate::engine::Engine;
use crate::history::{summarize, DaySummary};
use crate::screen::Pick;
use crate::models::{et_at, hm, session_close, Bar, CongressTrade, EtTime, Trade};
use crate::risk::RiskConfig;
use crate::sentiment::{Impact, SentimentConfig};
use crate::strategy::StrategySpec;

#[derive(Clone, Debug)]
pub struct ScoredEvent {
    pub at: DateTime<Utc>,
    pub impact: Impact,
}

/// Everything a backtest needs, indexed by (symbol, day).
pub struct MarketData {
    pub bars: BTreeMap<String, Vec<Bar>>,
    /// Sorted by `at` (= the event's available_at).
    pub events: Vec<ScoredEvent>,
    pub congress: Vec<CongressTrade>,
    pub days: Vec<NaiveDate>,
    /// Per-symbol session summaries, sorted by day.
    pub daily: HashMap<String, Vec<DaySummary>>,
    /// Stocks-in-play screener picks per day (empty unless the screener is enabled).
    pub screen_picks: BTreeMap<NaiveDate, Vec<Pick>>,
    index: HashMap<(String, NaiveDate), Range<usize>>,
    /// Consolidated (SIP) minute bars per symbol, sorted, for fills and stops.
    exec: HashMap<String, Vec<Bar>>,
}

/// How many previous sessions strategies get to see.
pub const HISTORY_DAYS: usize = 20;

impl MarketData {
    pub fn new(mut bars: BTreeMap<String, Vec<Bar>>, mut events: Vec<ScoredEvent>, congress: Vec<CongressTrade>) -> Self {
        let mut index = HashMap::new();
        let mut days = Vec::new();
        for (sym, list) in bars.iter_mut() {
            list.sort_by_key(|b| b.ts);
            let mut start = 0;
            for i in 1..=list.len() {
                if i == list.len() || list[i].day() != list[start].day() {
                    index.insert((sym.clone(), list[start].day()), start..i);
                    days.push(list[start].day());
                    start = i;
                }
            }
        }
        days.sort();
        days.dedup();
        events.sort_by_key(|e| e.at);
        let mut daily: HashMap<String, Vec<DaySummary>> = HashMap::new();
        for ((sym, _), r) in &index {
            if let Some(d) = summarize(&bars[sym][r.clone()]) {
                daily.entry(sym.clone()).or_default().push(d);
            }
        }
        daily.values_mut().for_each(|v| v.sort_by_key(|d| d.day));
        Self { bars, events, congress, days, daily, index, screen_picks: BTreeMap::new(), exec: HashMap::new() }
    }

    /// Add minute bars for a screened stock (only the days it was picked) together with
    /// its daily-bar history, which replaces summaries built from the partial minute data.
    pub fn add_screened(&mut self, sym: &str, mut list: Vec<Bar>, daily: Vec<DaySummary>) {
        list.sort_by_key(|b| b.ts);
        let mut start = 0;
        for i in 1..=list.len() {
            if i == list.len() || list[i].day() != list[start].day() {
                self.index.insert((sym.to_string(), list[start].day()), start..i);
                start = i;
            }
        }
        self.bars.insert(sym.to_string(), list);
        self.daily.insert(sym.to_string(), daily);
    }

    pub fn set_exec(&mut self, sym: &str, mut list: Vec<Bar>) {
        list.sort_by_key(|b| b.ts);
        self.exec.insert(sym.to_string(), list);
    }

    /// The consolidated bar starting at the same minute as `bar`, if loaded.
    pub fn exec_bar(&self, sym: &str, bar: &Bar) -> Option<&Bar> {
        let list = self.exec.get(sym)?;
        list.binary_search_by_key(&bar.ts, |b| b.ts).ok().map(|i| &list[i])
    }

    pub fn picks(&self, day: NaiveDate) -> &[Pick] {
        self.screen_picks.get(&day).map_or(&[], Vec::as_slice)
    }

    /// Up to `n` session summaries strictly before `day`, oldest first.
    pub fn history(&self, sym: &str, day: NaiveDate, n: usize) -> &[DaySummary] {
        match self.daily.get(sym) {
            Some(v) => {
                let i = v.partition_point(|d| d.day < day);
                &v[i.saturating_sub(n)..i]
            }
            None => &[],
        }
    }

    pub fn has_symbol(&self, s: &str) -> bool {
        self.bars.contains_key(s)
    }

    pub fn day_bars(&self, sym: &str, day: NaiveDate) -> &[Bar] {
        match (self.index.get(&(sym.to_string(), day)), self.bars.get(sym)) {
            (Some(r), Some(list)) => &list[r.clone()],
            _ => &[],
        }
    }

    pub fn prev_day(&self, day: NaiveDate) -> Option<NaiveDate> {
        let i = self.days.partition_point(|d| *d < day);
        i.checked_sub(1).map(|j| self.days[j])
    }

    pub fn prev_close(&self, sym: &str, day: NaiveDate) -> Option<f64> {
        let i = self.days.partition_point(|d| *d < day);
        self.days[..i].iter().rev().take(5).find_map(|d| self.day_bars(sym, *d).last().map(|b| b.close))
    }

    /// Events with `from < at <= to`.
    pub fn events_between(&self, from: DateTime<Utc>, to: DateTime<Utc>) -> &[ScoredEvent] {
        let a = self.events.partition_point(|e| e.at <= from);
        let b = self.events.partition_point(|e| e.at <= to);
        &self.events[a..b.max(a)]
    }

    /// Net congressional buying minus selling disclosed in the 30 days before `day`,
    /// squashed to [-1, 1] (~$100k net = 0.76). Uses disclosure dates only.
    pub fn congress_bias(&self, day: NaiveDate, symbols: &[String]) -> HashMap<String, f64> {
        let from = day - Duration::days(30);
        let mut net: HashMap<String, f64> = HashMap::new();
        for t in self.congress.iter().filter(|t| t.disclosure_date >= from && t.disclosure_date < day) {
            if symbols.contains(&t.symbol) {
                let mid = (t.amount_low + t.amount_high) / 2.0;
                *net.entry(t.symbol.clone()).or_default() += if t.is_buy { mid } else { -mid };
            }
        }
        net.into_iter().map(|(s, v)| (s, (v / 100_000.0).tanh())).collect()
    }
}

#[derive(Clone, Debug)]
pub struct SimConfig {
    pub risk: RiskConfig,
    pub flatten_at: NaiveTime,
    pub cash: f64,
    pub slippage_bps: f64,
    pub slippage_cents: f64,
    pub sentiment: SentimentConfig,
}

pub fn sim_engine(cfg: &SimConfig, cash: f64) -> Engine<SimBroker> {
    let mut broker = SimBroker::new(cash, cfg.slippage_bps, 0.0);
    broker.slip_cents = cfg.slippage_cents;
    broker.leverage = cfg.risk.max_leverage.max(1.0);
    Engine::new(broker, cfg.risk.clone(), cfg.flatten_at, cfg.sentiment.book())
}

/// The symbols to feed: the traded ones plus SPY (market-trend feature) when available.
pub fn feed_symbols(data: &MarketData, traded: &[String]) -> Vec<String> {
    let mut v = traded.to_vec();
    if data.has_symbol("SPY") && !v.iter().any(|s| s == "SPY") {
        v.push("SPY".into());
    }
    v
}

/// Run one session through the engine.
pub fn simulate_day<B: Broker>(
    engine: &mut Engine<B>,
    data: &MarketData,
    day: NaiveDate,
    symbols: &[String],
    mut curve: Option<&mut Vec<(EtTime, f64)>>,
) -> Result<()> {
    engine.congress_bias = data.congress_bias(day, symbols);
    engine.history.clear();
    for s in symbols {
        let hist = data.history(s, day, HISTORY_DAYS).to_vec();
        let prev = data.prev_close(s, day).or_else(|| hist.last().map(|d| d.close));
        engine.history.insert(s.clone(), hist);
        if let Some(c) = prev {
            engine.seed_prev_close(s, c);
        }
    }
    // Overnight news since the previous session's close counts toward today.
    let from = data.prev_day(day).map_or(et_at(day, hm(0, 0)), |d| et_at(d, session_close())).to_utc();
    let events = data.events_between(from, et_at(day, session_close()).to_utc());

    let mut bars: Vec<(&String, &Bar)> =
        symbols.iter().flat_map(|s| data.day_bars(s, day).iter().map(move |b| (s, b))).collect();
    bars.sort_by(|a, b| a.1.ts.cmp(&b.1.ts).then_with(|| a.0.cmp(b.0)));

    let mut ei = 0;
    for (sym, bar) in bars {
        let end = bar.end_utc();
        while ei < events.len() && events[ei].at <= end {
            engine.on_event(&events[ei].impact, events[ei].at);
            ei += 1;
        }
        engine.on_bar_exec(sym, bar, data.exec_bar(sym, bar))?;
        if let Some(c) = curve.as_deref_mut() {
            let eq = engine.broker.equity()?;
            match c.last_mut() {
                Some(last) if last.0 == bar.ts => last.1 = eq,
                _ => c.push((bar.ts, eq)),
            }
        }
    }
    // Safety net: never carry a position overnight.
    engine.flatten_all("end of data")
}

#[derive(Clone, Debug, Default)]
pub struct RunResult {
    pub name: String,
    pub start_cash: f64,
    pub end_equity: f64,
    pub trades: Vec<Trade>,
    pub curve: Vec<(EtTime, f64)>,
    /// How many symbol-days each strategy was chosen (walk-forward only).
    pub picks: BTreeMap<String, usize>,
}

impl RunResult {
    pub fn return_pct(&self) -> f64 {
        (self.end_equity / self.start_cash - 1.0) * 100.0
    }

    pub fn max_drawdown_pct(&self) -> f64 {
        let (mut peak, mut worst) = (f64::MIN, 0.0f64);
        for (_, eq) in &self.curve {
            peak = peak.max(*eq);
            worst = worst.max((peak - eq) / peak);
        }
        worst * 100.0
    }

    pub fn win_rate(&self) -> f64 {
        if self.trades.is_empty() {
            return 0.0;
        }
        self.trades.iter().filter(|t| t.pnl() > 0.0).count() as f64 / self.trades.len() as f64 * 100.0
    }

    pub fn profit_factor(&self) -> f64 {
        let win: f64 = self.trades.iter().map(|t| t.pnl()).filter(|p| *p > 0.0).sum();
        let loss: f64 = -self.trades.iter().map(|t| t.pnl()).filter(|p| *p <= 0.0).sum::<f64>();
        if loss > 0.0 { win / loss } else if win > 0.0 { f64::INFINITY } else { 0.0 }
    }

    pub fn avg_r(&self) -> f64 {
        if self.trades.is_empty() {
            return 0.0;
        }
        self.trades.iter().map(Trade::r_multiple).sum::<f64>() / self.trades.len() as f64
    }

    pub fn summary(&self) -> String {
        let mut s = format!(
            "Start cash        {:>12.2}\nEnd equity        {:>12.2}\nReturn            {:>11.2}%\nMax drawdown      {:>11.2}%\nTrades            {:>12}\n",
            self.start_cash,
            self.end_equity,
            self.return_pct(),
            self.max_drawdown_pct(),
            self.trades.len()
        );
        if !self.trades.is_empty() {
            s += &format!(
                "Win rate          {:>11.1}%\nProfit factor     {:>12.2}\nAvg R per trade   {:>12.3}\n",
                self.win_rate(),
                self.profit_factor(),
                self.avg_r()
            );
            let mut reasons: BTreeMap<&str, usize> = BTreeMap::new();
            for t in &self.trades {
                *reasons.entry(t.reason.as_str()).or_default() += 1;
            }
            s += "Exits             ";
            s += &reasons.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join(", ");
            s += "\n";
        }
        if !self.picks.is_empty() {
            s += "Strategy picks (symbol-days):\n";
            for (k, v) in &self.picks {
                s += &format!("  {v:>5}  {k}\n");
            }
        }
        s
    }

    pub fn table_row(&self) -> String {
        format!(
            "{:<34} {:>8.2}% {:>8.2}% {:>7} {:>7.1}% {:>7.2} {:>8.3}",
            self.name,
            self.return_pct(),
            self.max_drawdown_pct(),
            self.trades.len(),
            self.win_rate(),
            self.profit_factor(),
            self.avg_r()
        )
    }

    pub fn write_trades_csv(&self, path: &std::path::Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut out = String::from("symbol,strategy,side,qty,entry_ts,entry_price,exit_ts,exit_price,pnl,r_multiple,reason\n");
        for t in &self.trades {
            out += &format!(
                "{},\"{}\",{},{},{},{:.4},{},{:.4},{:.2},{:.3},{}\n",
                t.symbol,
                t.strategy,
                if t.is_short() { "short" } else { "long" },
                t.qty.abs(),
                t.entry_ts.to_rfc3339(),
                t.entry_price,
                t.exit_ts.to_rfc3339(),
                t.exit_price,
                t.pnl(),
                t.r_multiple(),
                t.reason
            );
        }
        std::fs::write(path, out)?;
        Ok(())
    }
}

pub const TABLE_HEADER: &str = "run                                  return   max dd  trades   win %      PF    avg R";

/// One strategy on every symbol, every day.
pub fn run_fixed(data: &MarketData, symbols: &[String], spec: &StrategySpec, cfg: &SimConfig, days: &[NaiveDate]) -> Result<RunResult> {
    let mut engine = sim_engine(cfg, cfg.cash);
    for s in symbols {
        engine.assignments.insert(s.clone(), spec.clone());
    }
    let feed = feed_symbols(data, symbols);
    let mut curve = Vec::new();
    for day in days {
        simulate_day(&mut engine, data, *day, &feed, Some(&mut curve))?;
    }
    Ok(RunResult {
        name: spec.label(),
        start_cash: cfg.cash,
        end_equity: engine.broker.equity_now(),
        trades: std::mem::take(&mut engine.broker.trades),
        curve,
        picks: BTreeMap::new(),
    })
}

/// Buy SPY at the first open, sell at the last close: the benchmark to beat.
/// Trade only the screener's picks each day with `spec`.
pub fn run_screened(data: &MarketData, spec: &StrategySpec, cfg: &SimConfig, days: &[NaiveDate]) -> Result<RunResult> {
    let mut engine = sim_engine(cfg, cfg.cash);
    let mut curve = Vec::new();
    for day in days {
        let syms: Vec<String> = data.picks(*day).iter().map(|p| p.symbol.clone()).collect();
        engine.assignments = syms.iter().map(|s| (s.clone(), spec.clone())).collect();
        simulate_day(&mut engine, data, *day, &feed_symbols(data, &syms), Some(&mut curve))?;
    }
    Ok(RunResult {
        name: format!("screened {}", spec.kind()),
        start_cash: cfg.cash,
        end_equity: engine.broker.equity_now(),
        trades: std::mem::take(&mut engine.broker.trades),
        curve,
        picks: BTreeMap::new(),
    })
}

pub fn buy_and_hold(data: &MarketData, symbol: &str, cash: f64, days: &[NaiveDate]) -> Option<RunResult> {
    let first = days.iter().find_map(|d| data.day_bars(symbol, *d).first())?;
    let last = days.iter().rev().find_map(|d| data.day_bars(symbol, *d).last())?;
    let shares = (cash / first.open).floor();
    let end = cash + shares * (last.close - first.open);
    let curve = days
        .iter()
        .filter_map(|d| data.day_bars(symbol, *d).last())
        .map(|b| (b.ts, cash + shares * (b.close - first.open)))
        .collect();
    Some(RunResult { name: format!("buy & hold {symbol}"), start_cash: cash, end_equity: end, curve, ..Default::default() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Event, SourceKind};
    use crate::sentiment::entities::EntityMap;
    use crate::sentiment::lexicon::LexiconScorer;
    use crate::sentiment::Pipeline;
    use crate::strategy::test_util::bar_at;

    fn pipeline() -> Pipeline {
        let lex = LexiconScorer::from_toml("[phrases]\n\"beats estimates\" = 1.0").unwrap();
        let ent = EntityMap::from_toml("[tickers]\nAAA = [\"acme\"]").unwrap();
        Pipeline::new(Box::new(lex), ent, SentimentConfig::default())
    }

    fn sim() -> SimConfig {
        SimConfig { risk: Default::default(), flatten_at: hm(15, 55), cash: 10_000.0, slippage_bps: 0.0, slippage_cents: 0.0, sentiment: SentimentConfig::default() }
    }

    /// News published at 10:00 on a source with a 3-minute lag is available at 10:03.
    /// The bar starting 10:01 ends at 10:02 and must not see it; the 10:02 bar (ends 10:03) may.
    #[test]
    fn events_are_not_visible_before_available_at() {
        let published = bar_at(10, 0, 0.0, 0.0, 0.0, 0.0).ts.to_utc();
        let ev = Event {
            source: SourceKind::TruthSocial,
            id: "1".into(),
            author: "x".into(),
            text: "Acme beats estimates".into(),
            symbols: vec![],
            published_at: published,
            available_at: published + Duration::minutes(3),
            url: String::new(),
        };
        let impact = pipeline().impact(&ev, &Default::default());
        assert_eq!(impact.keys.len(), 1);

        let seen_after = |last_minute: u32| {
            let bars: Vec<Bar> = (0..=last_minute).map(|m| bar_at(10, m, 100.0, 100.0, 100.0, 100.0)).collect();
            let data = MarketData::new(
                BTreeMap::from([("AAA".to_string(), bars.clone())]),
                vec![ScoredEvent { at: ev.available_at, impact: impact.clone() }],
                vec![],
            );
            let mut engine = sim_engine(&sim(), 10_000.0);
            simulate_day(&mut engine, &data, bars[0].day(), &["AAA".to_string()], None).unwrap();
            engine.book.get("AAA", bars.last().unwrap().end_utc()).recent
        };
        assert_eq!(seen_after(1), 0.0, "10:01 bar must not see a 10:03 event");
        assert!(seen_after(2) > 0.0, "10:02 bar ends at 10:03 and may see it");
    }

    #[test]
    fn congress_bias_uses_disclosure_date_only() {
        let d = |s: &str| s.parse::<NaiveDate>().unwrap();
        let t = CongressTrade {
            id: "1".into(),
            member: "m".into(),
            symbol: "AAA".into(),
            is_buy: true,
            amount_low: 100_000.0,
            amount_high: 100_000.0,
            transaction_date: d("2026-11-01"),
            disclosure_date: d("2026-12-08"),
        };
        let data = MarketData::new(BTreeMap::new(), vec![], vec![t]);
        let syms = vec!["AAA".to_string()];
        assert!(data.congress_bias(d("2026-12-08"), &syms).is_empty(), "not public until the disclosure day is over");
        assert!(data.congress_bias(d("2026-12-09"), &syms)["AAA"] > 0.7);
    }
}
