//! Position sizing and daily circuit breakers.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct RiskConfig {
    /// Fraction of equity lost if a trade hits its stop.
    pub risk_per_trade: f64,
    /// Largest single position as a fraction of equity.
    pub max_position_pct: f64,
    /// Flatten and stop for the day after losing this fraction of starting equity.
    pub max_daily_loss_pct: f64,
    pub max_trades_per_day: u32,
    /// Most total position value (longs + shorts) as a multiple of equity. Alpaca allows
    /// up to 4x intraday on margin accounts with $2,000+; 1.0 means no borrowing.
    #[serde(default = "one")]
    pub max_leverage: f64,
}

fn one() -> f64 {
    1.0
}

impl Default for RiskConfig {
    fn default() -> Self {
        Self { risk_per_trade: 0.005, max_position_pct: 0.25, max_daily_loss_pct: 0.02, max_trades_per_day: 10, max_leverage: 1.0 }
    }
}

#[derive(Clone, Debug)]
pub struct RiskManager {
    pub cfg: RiskConfig,
    pub start_equity: Option<f64>,
    pub trades_today: u32,
    pub halted: bool,
}

impl RiskManager {
    pub fn new(cfg: RiskConfig) -> Self {
        Self { cfg, start_equity: None, trades_today: 0, halted: false }
    }

    pub fn new_day(&mut self, equity: f64) {
        self.start_equity = Some(equity);
        self.trades_today = 0;
        self.halted = false;
    }

    /// True exactly once: the moment the daily loss limit is breached.
    pub fn update(&mut self, equity: f64) -> bool {
        match self.start_equity {
            Some(start) if !self.halted && equity <= start * (1.0 - self.cfg.max_daily_loss_pct) => {
                self.halted = true;
                true
            }
            _ => false,
        }
    }

    pub fn can_enter(&self) -> bool {
        !self.halted && self.trades_today < self.cfg.max_trades_per_day
    }

    pub fn record_entry(&mut self) {
        self.trades_today += 1;
    }

    /// Shares so that hitting the stop loses ~risk_per_trade of equity,
    /// capped at max_position_pct of equity.
    /// For a short, the stop must be above the entry.
    pub fn position_size(&self, equity: f64, entry: f64, stop: Option<f64>, short: bool) -> i64 {
        let Some(stop) = stop else { return 0 };
        let risk = if short { stop - entry } else { entry - stop };
        if entry <= 0.0 || risk <= 0.0 {
            return 0;
        }
        let by_risk = equity * self.cfg.risk_per_trade / risk;
        let by_cap = equity * self.cfg.max_position_pct / entry;
        by_risk.min(by_cap).floor().max(0.0) as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_by_risk_and_cap() {
        let r = RiskManager::new(RiskConfig { risk_per_trade: 0.01, max_position_pct: 0.5, ..Default::default() });
        assert_eq!(r.position_size(10_000.0, 100.0, Some(98.0), false), 50);
        assert_eq!(r.position_size(10_000.0, 100.0, Some(99.9), false), 50);
        assert_eq!(r.position_size(10_000.0, 100.0, Some(101.0), false), 0);
        assert_eq!(r.position_size(10_000.0, 100.0, None, false), 0);
        assert_eq!(r.position_size(10_000.0, 100.0, Some(102.0), true), 50, "short: stop above entry");
        assert_eq!(r.position_size(10_000.0, 100.0, Some(98.0), true), 0, "short with stop below entry");
    }

    #[test]
    fn daily_loss_halts_once() {
        let mut r = RiskManager::new(RiskConfig { max_daily_loss_pct: 0.02, ..Default::default() });
        r.new_day(10_000.0);
        assert!(!r.update(9_900.0));
        assert!(r.update(9_800.0));
        assert!(!r.update(9_700.0));
        assert!(!r.can_enter());
        r.new_day(9_700.0);
        assert!(r.can_enter());
    }
}
