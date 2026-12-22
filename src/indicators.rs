//! Streaming indicators: feed one bar at a time.
use std::collections::VecDeque;

#[derive(Clone, Debug)]
pub struct Ema {
    period: usize,
    k: f64,
    pub value: Option<f64>,
    count: usize,
}

impl Ema {
    pub fn new(period: usize) -> Self {
        Self { period, k: 2.0 / (period as f64 + 1.0), value: None, count: 0 }
    }
    pub fn update(&mut self, x: f64) -> f64 {
        let v = match self.value {
            None => x,
            Some(prev) => prev + self.k * (x - prev),
        };
        self.value = Some(v);
        self.count += 1;
        v
    }
    pub fn ready(&self) -> bool {
        self.count >= self.period
    }
}

/// Wilder's Average True Range.
#[derive(Clone, Debug)]
pub struct Atr {
    period: usize,
    pub value: Option<f64>,
    prev_close: Option<f64>,
    seed: Vec<f64>,
}

impl Atr {
    pub fn new(period: usize) -> Self {
        Self { period, value: None, prev_close: None, seed: Vec::with_capacity(period) }
    }
    pub fn update(&mut self, high: f64, low: f64, close: f64) -> Option<f64> {
        let tr = match self.prev_close {
            None => high - low,
            Some(pc) => (high - low).max((high - pc).abs()).max((low - pc).abs()),
        };
        self.prev_close = Some(close);
        match self.value {
            None => {
                self.seed.push(tr);
                if self.seed.len() == self.period {
                    self.value = Some(self.seed.iter().sum::<f64>() / self.period as f64);
                }
            }
            Some(v) => self.value = Some((v * (self.period as f64 - 1.0) + tr) / self.period as f64),
        }
        self.value
    }
}

/// Session VWAP. Create a new one each trading day.
#[derive(Clone, Debug, Default)]
pub struct Vwap {
    pv: f64,
    v: f64,
    pub value: Option<f64>,
}

impl Vwap {
    pub fn update(&mut self, high: f64, low: f64, close: f64, volume: f64) -> f64 {
        let typical = (high + low + close) / 3.0;
        self.pv += typical * volume;
        self.v += volume;
        let v = if self.v > 0.0 { self.pv / self.v } else { typical };
        self.value = Some(v);
        v
    }
}

/// Simple moving average over the last `window` values.
#[derive(Clone, Debug)]
pub struct RollingMean {
    window: usize,
    buf: VecDeque<f64>,
    sum: f64,
}

impl RollingMean {
    pub fn new(window: usize) -> Self {
        Self { window, buf: VecDeque::with_capacity(window), sum: 0.0 }
    }
    pub fn push(&mut self, x: f64) {
        self.buf.push_back(x);
        self.sum += x;
        if self.buf.len() > self.window {
            self.sum -= self.buf.pop_front().unwrap_or(0.0);
        }
    }
    pub fn mean(&self) -> Option<f64> {
        (!self.buf.is_empty()).then(|| self.sum / self.buf.len() as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ema_converges() {
        let mut e = Ema::new(5);
        for _ in 0..100 {
            e.update(10.0);
        }
        assert!((e.value.unwrap() - 10.0).abs() < 1e-9);
        assert!(e.ready());
    }

    #[test]
    fn atr_seed_then_wilder() {
        let mut a = Atr::new(3);
        assert!(a.update(11.0, 9.0, 10.0).is_none());
        a.update(12.0, 10.0, 11.0);
        assert!((a.update(13.0, 11.0, 12.0).unwrap() - 2.0).abs() < 1e-9);
    }

    #[test]
    fn vwap_volume_weighted() {
        let mut v = Vwap::default();
        v.update(10.0, 10.0, 10.0, 100.0);
        assert!((v.update(20.0, 20.0, 20.0, 300.0) - 17.5).abs() < 1e-9);
    }

    #[test]
    fn rolling_mean_window() {
        let mut r = RollingMean::new(2);
        r.push(1.0);
        r.push(3.0);
        r.push(5.0);
        assert_eq!(r.mean(), Some(4.0));
    }
}
