//! Broker interface: SimBroker for backtests, AlpacaBroker for paper/live.
pub mod alpaca;
mod sim;

pub use sim::SimBroker;

use anyhow::Result;

use crate::models::Bar;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Long,
    Short,
}

#[derive(Clone, Debug)]
pub struct EntryOrder {
    pub symbol: String,
    pub side: Side,
    /// Shares, always positive; `side` says which way.
    pub qty: i64,
    pub stop: Option<f64>,
    pub target: Option<f64>,
    pub strategy: String,
    pub features: Vec<f64>,
    /// Price when the signal fired (last bar's close), to measure slippage on the fill.
    pub ref_price: f64,
    /// Some: a resting stop order triggered at this price during the last bar.
    pub entry_price: Option<f64>,
}

pub trait Broker {
    /// Market data hook: the simulator fills stops/targets here. No-op for real brokers.
    fn on_bar(&mut self, symbol: &str, bar: &Bar);
    fn equity(&mut self) -> Result<f64>;
    /// Shares held; negative when short.
    fn position_qty(&mut self, symbol: &str) -> Result<i64>;
    fn open_symbols(&mut self) -> Result<Vec<String>>;
    /// Market value of holdings this broker leaves alone (the slow strategy's fund), so
    /// the daily-loss stop can ignore their moves. Zero in backtests.
    fn excluded_value(&mut self) -> Result<f64> {
        Ok(0.0)
    }
    /// Open a position (long or short) with its protective orders.
    fn enter(&mut self, order: EntryOrder) -> Result<()>;
    fn close(&mut self, symbol: &str, reason: &str) -> Result<()>;
}
