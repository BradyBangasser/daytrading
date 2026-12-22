//! Per-symbol summaries of past sessions, for strategies that need more than today's bars:
//! daily ATR, average opening-range volume, and the typical intraday move at each minute.
use chrono::{NaiveDate, Timelike};

use crate::models::Bar;

/// Minutes in a regular session.
pub const SESSION_MINUTES: usize = 390;

/// OHLCV of the first 5 minutes (9:30-9:35).
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize)]
pub struct Ohlcv {
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DaySummary {
    pub day: NaiveDate,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
    pub open5: Option<Ohlcv>,
    /// |close at minute m / day open - 1| for m in 0..390, when minute bars exist.
    pub moves: Option<Vec<f32>>,
}

pub fn minute_index(b: &Bar) -> Option<usize> {
    let m = (b.ts.hour() * 60 + b.ts.minute()) as i64 - (9 * 60 + 30);
    (0..SESSION_MINUTES as i64).contains(&m).then_some(m as usize)
}

/// Summarize one session of 1-minute bars (sorted).
pub fn summarize(bars: &[Bar]) -> Option<DaySummary> {
    let first = bars.first()?;
    let open = first.open;
    let mut s = DaySummary {
        day: first.day(),
        open,
        high: f64::MIN,
        low: f64::MAX,
        close: bars.last()?.close,
        volume: 0.0,
        open5: None,
        moves: None,
    };
    let mut o5: Option<Ohlcv> = None;
    let mut moves = vec![f32::NAN; SESSION_MINUTES];
    for b in bars {
        s.high = s.high.max(b.high);
        s.low = s.low.min(b.low);
        s.volume += b.volume;
        let Some(m) = minute_index(b) else { continue };
        if open > 0.0 {
            moves[m] = (b.close / open - 1.0).abs() as f32;
        }
        if m < 5 {
            let o = o5.get_or_insert(Ohlcv { open: b.open, high: b.high, low: b.low, close: b.close, volume: 0.0 });
            o.high = o.high.max(b.high);
            o.low = o.low.min(b.low);
            o.close = b.close;
            o.volume += b.volume;
        }
    }
    // Minutes without a trade carry the previous move forward.
    let mut last = 0.0f32;
    for v in moves.iter_mut() {
        if v.is_nan() {
            *v = last;
        } else {
            last = *v;
        }
    }
    s.open5 = o5;
    s.moves = Some(moves);
    Some(s)
}

/// Wilder-style average true range over the given days (oldest first), using the last `n`.
pub fn daily_atr(days: &[DaySummary], n: usize) -> Option<f64> {
    if days.len() < 2 {
        return None;
    }
    let start = days.len().saturating_sub(n + 1);
    let w = &days[start..];
    let trs: Vec<f64> = w
        .windows(2)
        .map(|p| (p[1].high - p[1].low).max((p[1].high - p[0].close).abs()).max((p[1].low - p[0].close).abs()))
        .collect();
    Some(trs.iter().sum::<f64>() / trs.len() as f64)
}

/// Mean 9:30-9:35 volume over the last `n` days that have it.
pub fn avg_open5_volume(days: &[DaySummary], n: usize) -> Option<f64> {
    let v: Vec<f64> = days.iter().rev().filter_map(|d| d.open5.map(|o| o.volume)).take(n).collect();
    (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
}

pub fn avg_volume(days: &[DaySummary], n: usize) -> Option<f64> {
    let v: Vec<f64> = days.iter().rev().take(n).map(|d| d.volume).collect();
    (!v.is_empty()).then(|| v.iter().sum::<f64>() / v.len() as f64)
}

/// Average |move from the open| at each minute over the last `n` days with minute data.
pub fn move_profile(days: &[DaySummary], n: usize) -> Option<Vec<f64>> {
    let used: Vec<&Vec<f32>> = days.iter().rev().filter_map(|d| d.moves.as_ref()).take(n).collect();
    if used.len() < n.clamp(1, 5) {
        return None;
    }
    let mut out = vec![0.0; SESSION_MINUTES];
    for m in used.iter() {
        for (o, v) in out.iter_mut().zip(m.iter()) {
            *o += *v as f64;
        }
    }
    out.iter_mut().for_each(|o| *o /= used.len() as f64);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strategy::test_util::bar_at;

    #[test]
    fn summarizes_session() {
        let bars: Vec<Bar> = (0..10).map(|i| bar_at(9, 30 + i, 100.0 + i as f64, 101.0 + i as f64, 99.0, 100.5 + i as f64)).collect();
        let s = summarize(&bars).unwrap();
        assert_eq!(s.open, 100.0);
        assert_eq!(s.close, 109.5);
        assert_eq!(s.high, 110.0);
        let o5 = s.open5.unwrap();
        assert_eq!((o5.open, o5.high, o5.close, o5.volume), (100.0, 105.0, 104.5, 5000.0));
        let m = s.moves.unwrap();
        assert!((m[0] - 0.005).abs() < 1e-6);
        assert!((m[200] - 0.095).abs() < 1e-6); // carried forward
    }

    #[test]
    fn atr_and_averages() {
        let d = |c: f64, h: f64, l: f64, v: f64| DaySummary {
            day: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
            open: c,
            high: h,
            low: l,
            close: c,
            volume: v,
            open5: Some(Ohlcv { volume: v / 10.0, ..Default::default() }),
            moves: None,
        };
        let days = vec![d(100.0, 101.0, 99.0, 1000.0), d(104.0, 105.0, 103.0, 3000.0)];
        assert_eq!(daily_atr(&days, 14), Some(5.0)); // gap up: |105 - 100|
        assert_eq!(avg_volume(&days, 14), Some(2000.0));
        assert_eq!(avg_open5_volume(&days, 1), Some(300.0));
    }
}
