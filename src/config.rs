//! Settings: config/settings.toml for behavior, .env for secrets and trading mode.
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::NaiveTime;
use serde::{Deserialize, Serialize};

use crate::backtest::SimConfig;
use crate::learn::selector::{FilterConfig, SelectorConfig};
use crate::risk::RiskConfig;
use crate::screen::ScreenConfig;
use crate::sentiment::SentimentConfig;
use crate::strategy::StrategySpec;
use crate::manager::ManagerConfig;
use crate::notify::NotifyConfig;
use crate::server::ServerConfig;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct SourcesConfig {
    pub alpaca_news: bool,
    pub truth_social: bool,
    pub bluesky: bool,
    pub congress: bool,
    /// Bluesky accounts (handles) to follow.
    pub bluesky_handles: Vec<String>,
}

impl Default for SourcesConfig {
    fn default() -> Self {
        Self { alpaca_news: true, truth_social: true, bluesky: true, congress: true, bluesky_handles: vec![] }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Secrets {
    pub alpaca_key: String,
    pub alpaca_secret: String,
    pub bargo_key: Option<String>,
    pub trading_mode: String,
    /// Dashboard login password (required when the dashboard listens beyond localhost).
    pub dashboard_password: Option<String>,
    /// Push notifications through ntfy (https://ntfy.sh or a self-hosted server).
    pub ntfy_url: String,
    pub ntfy_topic: Option<String>,
    pub ntfy_token: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub symbols: Vec<String>,
    pub data_feed: String,
    pub flatten_at: String,
    pub database: PathBuf,
    pub starting_cash: f64,
    pub slippage_bps: f64,
    /// Backtests: extra cost per share per side, in dollars, on top of slippage_bps.
    /// Half a cent models crossing part of the 1-cent spread, which matters for cheap stocks.
    pub slippage_cents: f64,
    /// Backtests: fill orders and check stops on consolidated SIP bars when stored.
    pub exec_sip: bool,
    pub default_strategy: String,
    pub risk: RiskConfig,
    pub sentiment: SentimentConfig,
    pub sources: SourcesConfig,
    pub selector: SelectorConfig,
    pub filter: FilterConfig,
    pub screen: ScreenConfig,
    /// The high-risk sleeve manager (`daytrader manage`).
    pub manager: ManagerConfig,
    /// Always-on service and dashboard (`daytrader serve`).
    pub server: ServerConfig,
    /// Which events push to your phone.
    pub notify: NotifyConfig,
    /// Simulated futures for the manager's strategy (`daytrader project`, Projections page).
    pub projection: crate::sim::ProjectionConfig,
    /// Strategy/parameter combinations the selector chooses between.
    pub candidates: Vec<StrategySpec>,
    #[serde(skip)]
    pub config_dir: PathBuf,
    #[serde(skip)]
    pub secrets: Secrets,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            symbols: vec!["SPY".into(), "QQQ".into()],
            data_feed: "iex".into(),
            flatten_at: "15:55".into(),
            database: "data/daytrader.db".into(),
            starting_cash: 25_000.0,
            slippage_bps: 2.0,
            slippage_cents: 0.005,
            exec_sip: true,
            default_strategy: "vwap_ema".into(),
            risk: RiskConfig::default(),
            sentiment: SentimentConfig::default(),
            sources: SourcesConfig::default(),
            selector: SelectorConfig::default(),
            filter: FilterConfig::default(),
            screen: ScreenConfig::default(),
            manager: ManagerConfig::default(),
            server: ServerConfig::default(),
            notify: NotifyConfig::default(),
            projection: crate::sim::ProjectionConfig::default(),
            candidates: ["vwap_ema", "orb", "news_momentum"].iter().filter_map(|k| StrategySpec::default_for(k)).collect(),
            config_dir: "config".into(),
            secrets: Secrets::default(),
        }
    }
}

impl Settings {
    pub fn load(config_dir: &Path) -> Result<Self> {
        let _ = dotenvy::dotenv();
        let path = config_dir.join("settings.toml");
        let mut s: Settings = if path.exists() {
            let raw = std::fs::read_to_string(&path)?;
            toml::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?
        } else {
            Settings::default()
        };
        s.config_dir = config_dir.to_path_buf();
        s.symbols = s.symbols.iter().map(|x| x.trim().to_uppercase()).filter(|x| !x.is_empty()).collect();
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        s.secrets = Secrets {
            alpaca_key: env("ALPACA_API_KEY").unwrap_or_default(),
            alpaca_secret: env("ALPACA_API_SECRET").unwrap_or_default(),
            bargo_key: env("BARGO_API_KEY"),
            trading_mode: env("TRADING_MODE").unwrap_or_else(|| "paper".into()).to_lowercase(),
            dashboard_password: env("DASHBOARD_PASSWORD"),
            ntfy_url: env("NTFY_URL").unwrap_or_else(|| "https://ntfy.sh".into()),
            ntfy_topic: env("NTFY_TOPIC"),
            ntfy_token: env("NTFY_TOKEN"),
        };
        // Container/server overrides for the dashboard.
        if let Some(b) = env("DAYTRADER_BIND") {
            s.server.bind = b;
        }
        if let Some(u) = env("DAYTRADER_PUBLIC_URL").filter(|u| u != "https://") {
            s.server.public_url = u;
        }
        s.flatten_time()?;
        Ok(s)
    }

    pub fn has_alpaca(&self) -> bool {
        !self.secrets.alpaca_key.is_empty() && !self.secrets.alpaca_secret.is_empty()
    }

    pub fn flatten_time(&self) -> Result<NaiveTime> {
        NaiveTime::parse_from_str(&self.flatten_at, "%H:%M").with_context(|| format!("flatten_at {:?} must be HH:MM", self.flatten_at))
    }

    pub fn sim_config(&self) -> SimConfig {
        SimConfig {
            risk: self.risk.clone(),
            flatten_at: self.flatten_time().expect("validated at load"),
            cash: self.starting_cash,
            slippage_bps: self.slippage_bps,
            slippage_cents: self.slippage_cents,
            sentiment: self.sentiment.clone(),
        }
    }

    /// The candidate list entry for a strategy name, or its default parameters.
    pub fn strategy(&self, kind: &str) -> Option<StrategySpec> {
        self.candidates.iter().find(|c| c.kind() == kind).cloned().or_else(|| StrategySpec::default_for(kind))
    }
}
