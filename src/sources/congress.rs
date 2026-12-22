//! Congressional stock trades (STOCK Act disclosures) via Bargo's free API
//! (https://www.bargo.ai/free-apis/congress). Keyless: 30 requests / 100 rows per day;
//! a free key (BARGO_API_KEY) raises that. Free tier covers ~3 months. Attribution required.
use anyhow::Result;
use chrono::NaiveDate;
use reqwest::blocking::Client;
use serde_json::Value;

use crate::models::CongressTrade;

const URL: &str = "https://www.bargo.ai/free-apis/congress/v1/trades";

pub fn parse(v: &Value) -> Vec<CongressTrade> {
    let date = |k: &str, r: &Value| r[k].as_str().and_then(|s| s.parse::<NaiveDate>().ok());
    v["trades"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| {
            let kind = r["type"].as_str()?;
            let is_buy = match kind {
                "purchase" => true,
                k if k.starts_with("sale") => false,
                _ => return None, // exchanges etc.
            };
            let symbol = r["ticker"].as_str()?.to_uppercase();
            let member = r["member"].as_str().unwrap_or("").to_string();
            let td = date("transaction_date", r)?;
            let dd = date("disclosure_date", r)?;
            let (lo, hi) = (r["amount_low"].as_f64().unwrap_or(0.0), r["amount_high"].as_f64().unwrap_or(0.0));
            Some(CongressTrade {
                id: format!("{member}|{symbol}|{td}|{kind}|{lo}|{hi}"),
                member,
                symbol,
                is_buy,
                amount_low: lo,
                amount_high: hi,
                transaction_date: td,
                disclosure_date: dd,
            })
        })
        .collect()
}

/// Most recent disclosures for one ticker (one request, up to 100 rows).
pub fn trades_for(http: &Client, ticker: &str, api_key: Option<&str>) -> Result<Vec<CongressTrade>> {
    let mut req = http.get(URL).query(&[("ticker", ticker), ("limit", "100")]);
    if let Some(k) = api_key {
        req = req.header("X-Api-Key", k);
    }
    let v: Value = req.send()?.error_for_status()?.json()?;
    Ok(parse(&v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_trades() {
        let v: Value = serde_json::from_str(r#"{"trades":[
            {"member":"A","ticker":"NVDA","type":"purchase","amount_low":1001,"amount_high":15000,"transaction_date":"2026-11-30","disclosure_date":"2026-12-08"},
            {"member":"B","ticker":"NVDA","type":"sale_full","amount_low":1001,"amount_high":15000,"transaction_date":"2026-11-12","disclosure_date":"2026-12-08"},
            {"member":"C","ticker":"NVDA","type":"exchange","amount_low":1,"amount_high":2,"transaction_date":"2026-11-12","disclosure_date":"2026-12-08"}]}"#).unwrap();
        let t = parse(&v);
        assert_eq!(t.len(), 2);
        assert!(t[0].is_buy && !t[1].is_buy);
        assert_eq!(t[0].disclosure_date.to_string(), "2026-12-08");
    }
}
