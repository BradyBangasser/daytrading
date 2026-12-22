//! L2-regularized logistic regression on standardized features. Small, dependency-free,
//! and interpretable: coefficients say which features push toward winning trades.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Logistic {
    mean: Vec<f64>,
    std: Vec<f64>,
    pub weights: Vec<f64>,
    pub bias: f64,
    pub samples: usize,
    pub base_rate: f64,
}

fn sigmoid(z: f64) -> f64 {
    1.0 / (1.0 + (-z).exp())
}

impl Logistic {
    /// Batch gradient descent. `l2` penalizes large weights (more = more conservative).
    pub fn fit(x: &[Vec<f64>], y: &[bool], l2: f64, iters: usize) -> Self {
        assert_eq!(x.len(), y.len());
        let n = x.len().max(1) as f64;
        let d = x.first().map_or(0, |r| r.len());
        let mut mean = vec![0.0; d];
        for r in x {
            for j in 0..d {
                mean[j] += r[j] / n;
            }
        }
        let mut std = vec![0.0; d];
        for r in x {
            for j in 0..d {
                std[j] += (r[j] - mean[j]).powi(2) / n;
            }
        }
        let std: Vec<f64> = std.into_iter().map(|v| if v.sqrt() < 1e-9 { 1.0 } else { v.sqrt() }).collect();
        let z: Vec<Vec<f64>> = x.iter().map(|r| (0..d).map(|j| (r[j] - mean[j]) / std[j]).collect()).collect();

        let base_rate = y.iter().filter(|v| **v).count() as f64 / n;
        let p0 = base_rate.clamp(0.01, 0.99);
        let mut w = vec![0.0; d];
        let mut b = (p0 / (1.0 - p0)).ln();
        let lr = 0.5;
        for _ in 0..iters {
            let mut gw = vec![0.0; d];
            let mut gb = 0.0;
            for (zi, &yi) in z.iter().zip(y) {
                let p = sigmoid(b + zi.iter().zip(&w).map(|(a, c)| a * c).sum::<f64>());
                let err = p - if yi { 1.0 } else { 0.0 };
                for j in 0..d {
                    gw[j] += err * zi[j];
                }
                gb += err;
            }
            for j in 0..d {
                w[j] -= lr * (gw[j] / n + l2 * w[j] / n);
            }
            b -= lr * gb / n;
        }
        Self { mean, std, weights: w, bias: b, samples: x.len(), base_rate }
    }

    pub fn predict(&self, x: &[f64]) -> f64 {
        let z: f64 = x.iter().enumerate().map(|(j, v)| (v - self.mean[j]) / self.std[j] * self.weights[j]).sum();
        sigmoid(self.bias + z)
    }

    /// Coefficients sorted by influence, for humans.
    pub fn describe(&self, names: &[&str]) -> String {
        let mut idx: Vec<usize> = (0..self.weights.len()).collect();
        idx.sort_by(|a, b| self.weights[*b].abs().total_cmp(&self.weights[*a].abs()));
        let mut s = format!("trained on {} trades, base win rate {:.1}%\n", self.samples, self.base_rate * 100.0);
        for j in idx {
            let w = self.weights[j];
            let dir = if w > 0.0 { "more wins when higher" } else { "more losses when higher" };
            s += &format!("  {:<24} {w:+.3}  {dir}\n", names.get(j).unwrap_or(&"?"));
        }
        s
    }
}

/// Typical outcome sizes for one strategy kind, measured on the training trades.
#[derive(Clone, Copy, Debug, Default)]
pub struct Payoff {
    /// Mean R of winning trades (> 0).
    pub avg_win_r: f64,
    /// Mean |R| of losing trades (> 0).
    pub avg_loss_r: f64,
    pub trades: usize,
}

impl Payoff {
    pub fn from_r(rs: impl Iterator<Item = f64>) -> Self {
        let (mut w, mut nw, mut l, mut nl) = (0.0, 0usize, 0.0, 0usize);
        for r in rs {
            if r > 0.0 {
                w += r;
                nw += 1;
            } else {
                l -= r;
                nl += 1;
            }
        }
        Self {
            avg_win_r: if nw > 0 { w / nw as f64 } else { 0.0 },
            avg_loss_r: if nl > 0 { l / nl as f64 } else { 1.0 },
            trades: nw + nl,
        }
    }
}

/// Decides whether to take a signal from its expected profit, not its win chance:
/// strategies that win small often and strategies that win big rarely are judged alike.
/// expected R = P(win) x avg win R - (1 - P(win)) x avg loss R, per strategy kind.
#[derive(Clone, Debug)]
pub struct TradeFilter {
    pub model: Logistic,
    /// Indexed by strategy kind.
    pub payoffs: Vec<Payoff>,
    /// Take a signal only if expected R >= this.
    pub min_expected_r: f64,
    /// Kinds with fewer training trades than this aren't filtered (nothing to judge by).
    pub min_kind_trades: usize,
}

impl TradeFilter {
    /// (win probability, expected R), or None if this kind can't be judged yet.
    pub fn evaluate(&self, features: &[f64], kind: usize) -> Option<(f64, f64)> {
        let pay = self.payoffs.get(kind).filter(|p| p.trades >= self.min_kind_trades)?;
        let p = self.model.predict(features);
        Some((p, p * pay.avg_win_r - (1.0 - p) * pay.avg_loss_r))
    }

    pub fn passes(&self, features: &[f64], kind: usize) -> bool {
        self.evaluate(features, kind).is_none_or(|(_, ev)| ev >= self.min_expected_r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learns_separable_pattern() {
        // Wins when feature 0 is high; feature 1 is noise.
        let mut x = Vec::new();
        let mut y = Vec::new();
        for i in 0..200 {
            let a = (i % 20) as f64 / 10.0 - 1.0;
            let noise = ((i * 7919) % 13) as f64 / 13.0;
            x.push(vec![a, noise]);
            y.push(a > 0.0);
        }
        let m = Logistic::fit(&x, &y, 1.0, 500);
        assert!(m.predict(&[0.9, 0.5]) > 0.8);
        assert!(m.predict(&[-0.9, 0.5]) < 0.2);
        assert!(m.weights[0].abs() > 5.0 * m.weights[1].abs());
    }
}

#[cfg(test)]
mod filter_tests {
    use super::*;

    #[test]
    fn expected_value_lets_low_win_rate_high_payoff_trades_through() {
        let mut model = Logistic::fit(&[vec![0.0], vec![1.0]], &[false, true], 1.0, 1);
        model.weights = vec![0.0];
        model.bias = (0.35f64 / 0.65).ln(); // predicts 35% for everything
        let pay = |w| Payoff { avg_win_r: w, avg_loss_r: 1.0, trades: 50 };
        let f = TradeFilter { model, payoffs: vec![pay(2.5), pay(1.0), Payoff::default()], min_expected_r: 0.0, min_kind_trades: 20 };
        let (p, ev) = f.evaluate(&[0.0], 0).unwrap();
        assert!((p - 0.35).abs() < 1e-9);
        assert!((ev - (0.35 * 2.5 - 0.65)).abs() < 1e-9);
        assert!(f.passes(&[0.0], 0)); // 35% x 2.5R beats 65% x 1R
        assert!(!f.passes(&[0.0], 1)); // 35% x 1R doesn't
        assert!(f.passes(&[0.0], 2)); // never seen: not judged
    }

    #[test]
    fn payoff_from_r() {
        let p = Payoff::from_r([2.0, -1.0, -0.5, 3.0].into_iter());
        assert_eq!((p.avg_win_r, p.avg_loss_r, p.trades), (2.5, 0.75, 4));
    }
}
