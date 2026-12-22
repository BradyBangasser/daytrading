# daytrader

An intraday (day-trading) bot for US stocks on [Alpaca](https://alpaca.markets), written in Rust. It:

- trades six strategies. Three are its own: `vwap_ema` (EMA cross above VWAP), `orb` (opening-range breakout) and `news_momentum` (positive news plus confirming price and volume). Three follow published research (see [Strategies from research](#strategies-from-research));
- **screens the whole US market at 9:35 each morning** for "stocks in play" (unusual opening volume) and trades the top ones;
- reads **stock news** (Benzinga, through Alpaca), **Trump's Truth Social posts**, **politicians' Bluesky posts** and **congressional stock-trade disclosures**, and turns them into per-ticker and market-wide sentiment;
- **picks the strategy per symbol each morning** from what worked over the last 20 sessions, or decides not to trade it;
- **learns which setups to skip** with a logistic-regression trade filter trained on past trades. It prints which factors mattered.

The same engine runs backtests and live trading. Every learned or selected result is measured out-of-sample (walk-forward).

## Setup

```bash
cp .env.example .env                      # paste Alpaca paper-trading keys
cargo build --release
./target/release/daytrader account        # checks the keys
./target/release/daytrader backfill --days 180
```

`backfill` is incremental, so run it again any time to top up. It stores everything in `data/daytrader.db`.

## Commands

| Command | What it does |
|---|---|
| `daytrader backtest --walk-forward --days 180` | The main report. Compares each fixed strategy, the daily selector, the selector with the learned filter, and buy & hold SPY. All are tested on the same out-of-sample days. |
| `daytrader backtest --strategy orb --trades-out results/orb.csv` | Runs one fixed strategy. |
| `daytrader backtest --synthetic --walk-forward` | Random data, no keys needed. It only tests the plumbing. |
| `daytrader sentiment "Nvidia beats estimates, raises guidance"` | Shows how text scores: phrases matched, tickers, market-wide or not. |
| `daytrader sentiment --recent 30` | Scores of the latest stored news and posts. |
| `daytrader select` | Today's strategy per symbol, and why. |
| `daytrader backfill --only screen` | Download or top up just the screener's data. |
| `daytrader status` | What's in the database. |
| `daytrader run` | Paper day trading. Logs go to `logs/`; signals and decisions go to the database. |
| `daytrader manage [--dry-run]` | The high-risk sleeve: 3x S&P trend, crypto trend, deposits, tax-loss harvesting, summary. Daily after 4:20pm ET. |
| `daytrader report` | Positions, estimated taxes, result vs SPY, alerts. No orders. |
| `daytrader halt [--flatten]` / `daytrader resume` | Kill switch for all trading. |
| `daytrader serve` | Always-on mode for a server: scheduled runs, fill and trend alerts, push notifications, dashboard. See `deploy/README.md`. |
| `daytrader notify-test` | Send a test push notification. |

## Configuration (`config/`)

- `settings.toml`: symbols, risk limits, sentiment half-lives, source weights and lags, Bluesky accounts, selector and filter settings, and the strategy/parameter **candidates** the selector chooses between.
- `lexicon.toml`: the keyword sentiment list: weighted phrases, negators ("did **not** beat"), intensifiers ("**massive** buyback"), and an ignore list for boilerplate (endorsement posts).
- `entities.toml`: company names to tickers (for posts that don't tag tickers), plus market-wide topics (tariffs, the Fed, inflation...).

## How the pieces fit

- **Sources** (`src/sources/`):
  - Alpaca news: REST history plus a websocket stream.
  - Truth Social: the unofficial [trumpstruth.org](https://trumpstruth.org) archive, polled every minute.
  - Bluesky: public API.
  - Congressional trades: [Bargo](https://www.bargo.ai/free-apis/congress) (data by Bargo; free tier: 30 requests/day without a key, about 3 months of history).
- **No lookahead:**
  - Each event becomes visible only at publish time plus that source's lag (Truth Social: 3 min by default).
  - Congressional trades count from the day after they were *disclosed*.
  - Backtests reveal an event only to bars that end after it was available. A test checks this.
- **Sentiment** (`src/sentiment/`):
  - Scores are kept per symbol and market-wide, each with a 1-hour and a 1-session decay.
  - Strategies see them, and so does the filter, as features.
  - `Scorer` is a trait, so an AI-based scorer can replace or add to the keyword lexicon later without changing anything else. Backtests re-score stored events, so a new scorer is evaluated on all history automatically.
- **Selector** (`src/learn/selector.rs`):
  - Re-simulates every candidate on each symbol's last N sessions.
  - Scores them by average R (profit in units of risk), shrunk toward zero for small samples.
  - Picks the best, or "no trade" if nothing has a positive edge.
- **Filter** (`src/learn/logistic.rs`):
  - Retrained weekly on the previous 60 sessions of simulated trades.
  - Predicts each signal's win chance, then its **expected profit**: win chance × that strategy's average win, minus loss chance × its average loss, in R.
  - Skips signals with a negative expected profit (`min_expected_r`). Strategies with too few past trades to judge pass unfiltered.
- **Screener** (`src/screen.rs`):
  - Downloads daily bars for every tradable US stock (SIP feed: free on Alpaca when more than 15 minutes old).
  - Downloads the 9:30-9:35 bar for the liquid ones: over $5, at least 1M shares a day.
  - Ranks them by opening volume against their own 14-day average.
  - The first `backfill` with the screener enabled makes a few thousand requests (about 15 minutes). Later runs only add new days.

## Strategies from research

| Strategy | Source | Idea | How this bot differs |
|---|---|---|---|
| `orb_sip` + screener | Zarattini, Barbon & Aziz (2024), *A Profitable Day Trading Strategy for the U.S. Equity Market*, SFI Research Paper 24-98 | Take the 20 stocks with the most unusual first-5-minute volume, trade the 5-minute opening-range breakout in the candle's direction, stop at 10% of daily ATR, hold to the close. Reported Sharpe 2.81 (2016-2023), net of costs. | Long only, so it trades about half the paper's setups. Enters on a 1-minute close above the range, not with a stop order. Free IEX volume for the opening bar. |
| `noise_breakout` | Zarattini, Aziz & Barbon (2024), *Beat the Market: An Effective Intraday Momentum Strategy for SPY*, SFI 24-97 | A band around the open sized by the average move at each time of day ("noise area"). Leaving it means a trend day. Checked every 30 min, VWAP trailing stop. Reported 19.6%/yr (2007-2024). | Long only. Fixed risk sizing instead of volatility targeting. |
| `late_momentum` | Gao, Han, Li & Zhou (2018), *Market Intraday Momentum*, Journal of Financial Economics | SPY's first half-hour return (from the previous close) predicts its last half-hour return. | Long only. Exits at 15:55, not 16:00. |

**This bot's results so far** (walk-forward, 105 sessions, Jul-Dec 2026, a falling market: SPY -6.3%):

| Run | Return | Max drawdown | Trades |
|---|---|---|---|
| fixed `orb_sip` on the 6 core symbols | +2.3% | 1.6% | 97 |
| fixed `noise_breakout` | -4.5% | 6.1% | 237 |
| fixed `late_momentum` | -3.3% | 4.7% | 319 |
| screened stocks in play (`orb_sip`) | -4.2% | 19.2% | 721 |
| daily selector + learned filter (all candidates) | +0.9% | 1.3% | 80 |

**2-year walk-forward** (479 sessions, Jan 2025 - Dec 2026; SPY +19.3% price only). Alpaca
news history only reaches back to April 2026, so news signals are missing before then:

| Run | Return | Max drawdown | Trades | Avg R |
|---|---|---|---|---|
| fixed `orb_sip` on the 6 core symbols | +9.0% | 5.7% | 483 | +0.20 |
| daily selector | +5.1% | 4.2% | 1397 | -0.02 |
| fixed `noise_breakout` | +1.8% | 7.2% | 1189 | -0.03 |
| fixed `late_momentum` | -2.9% | 6.9% | 1433 | -0.01 |
| fixed `orb` | -6.4% | 10.5% | 1655 | -0.04 |
| daily selector + learned filter | -1.7% | 4.0% | 454 | -0.03 |
| fixed `vwap_ema` | -25.1% | 26.4% | 4537 | -0.21 |
| buy & hold SPY | +19.3% | 18.8% | - | - |

`orb_sip` with `short = true` also takes the paper's short side (bearish 5-minute open, then a
close below the range low). Over the same 2 years on the 6 core symbols the short side added
493 trades averaging +0.04R (standard error 0.15), i.e. no measurable edge, against +0.20R
(standard error 0.13) for the long side. On the screener's stocks in play (Jun-Dec 2026) the
shorts averaged -0.12R. `short` defaults to false.

**Position size.** With `orb_sip`'s tight stops the 25% position cap, not `risk_per_trade`,
sets the size: on a $10k account the median trade risked 0.07% of equity. `[risk] max_leverage`
lets the simulator (and the risk settings) use margin. Over the 2 years on $10k: cap 25%
+8.7% (worst drop 5.6%); cap 100% with up to 4x leverage +40% (17%); cap 200% and 1% risk
+109% (29%). Every half-year was positive, but the total depends on the 10 best of ~500
trades, and AAPL and NVDA lost money.

**Out-of-sample check on 25 more stocks.** Picked by one rule before looking at results: the
25 highest dollar-volume common stocks in the month before the test (Dec 2024), excluding the
first 6. `orb_sip` long-only, $10k, 2 years: +0.08R per trade over 1,767 trades (standard
error 0.07), positive on 13 of 25 stocks, +25.9% at the 25% cap (worst drop 12%) and +102%
at a 100% cap with 4x leverage (worst drop 38%). Most of the profit came from a few
speculative names (SOUN, PLTR, RGTI) and from Jan-Jun 2026; without the best 1% of trades
the result is a loss. So the edge is not confirmed.

**Costs decide it.** `orb_sip` on 31 stocks, $10k, 100% cap with 4x leverage, 2 years:
+178% at 2 bps slippage per side, -6% at 5 bps, -83% at 10 bps. Backtests now also charge
`slippage_cents` (half a cent per share per side) on top of `slippage_bps`, which matters for
cheap stocks. Live entries log `FILL ... slippage N bps` so paper trading measures the real
number (Alpaca's paper fills don't model market impact, so they are still optimistic).
Choosing settings on 2025 and checking them on 2026: nothing beat chance in 2025, almost
everything worked in 2026; the year mattered more than the parameters.

**Six years with realistic execution (Dec 2026).** IEX minute data reaches back to mid-2020,
so `orb_sip` was re-tested on 31 stocks over 2020-2026. Two findings overturn the earlier results:

1. *IEX-only backtests overstate tight stops.* IEX is one exchange; real stop orders trigger on
   trades anywhere. Consolidated (SIP) minute lows sit a few hundredths of a percent below IEX
   lows, and `orb_sip`'s stop is only ~0.25% away, so the IEX backtests missed many real
   stop-outs. Backtests now fill and stop on SIP bars (`backfill --only sip`, `exec_sip = true`)
   while strategies still see IEX bars, as live.
2. *The edge was mostly 2026.* With SIP execution, 2020-2026, market entries: -0.13R per trade
   (t -2.3) at the default stop; +0.01R at wider stops (0.25-1.0 ATR). Stop entries
   (`stop_entry = true`, a resting order at the range high, as in the paper) were worse.
   Only 2020 and 2026 were clearly positive.

Measured fill costs (250 sampled trades each, SIP quotes): market entries 4 s after the bar
filled 2.8 bps above the bar close on average; stop entries 3.5 bps above the trigger level.
The backtest's 2 bps + half a cent per side is close.

What explained 2025? Nothing that held up: higher-volatility stocks, calmer or wilder markets,
SPY's trend and entry timing each looked useful in 2025-26 and failed in 2021-24. Net: no
evidence of an edge in `orb_sip` on these large stocks. Paper trading it costs nothing, but it
shouldn't get real money on this evidence.

The screener is off by default (`[screen] enabled = false`) because it lost money here. Its trades won rarely but big (+7R average win), and lost more than planned (-1.3R average loss), because the first minutes after the open move past tight stops.

These are the authors' own backtests, under their own cost assumptions. Independent replications report weaker results: one QuantConnect reproduction of the ORB paper found slippage at the open eats much of the edge. Judge them by this bot's walk-forward report, not the papers.

## Slow strategies vs buy & hold SPY (`daytrader swing`)

The goal is to beat buy & hold SPY. `daytrader swing --fetch` downloads daily ETF bars
adjusted for dividends and splits (2016 onward), then compares slow rules held for weeks to
months: 200-day trend filters (Faber 2007), the same filter on 2x ETFs (SSO, QLD), dual
momentum (Antonacci), sector momentum, and volatility targeting (Moreira & Muir 2017).
Decisions at one day's close trade at the next day's open; every rule uses its published
defaults, so nothing is tuned on the test data. `--from/--to` pick the window, `--cost-bps`
the trading cost.

Result for 2017-01-04 .. 2026-12-11: no SPY-based rule beat buy & hold SPY on both return
and risk-adjusted return. Trend filters cut drawdowns but gave up return; the 2x versions
only matched SPY's return with more risk. Rules on QQQ did beat SPY, but picking the Nasdaq
after its best decade is hindsight, not a rule.

`daytrader swing --leverage-history F-F_Research_Data_Factors_daily.csv` runs a 100-year
leverage study on Ken French's free daily US market returns (from his data library at
Dartmouth): 1x, 1.25x, 1.5x, 2x and 3x the market, reset daily like a leveraged ETF, with and
without the 200-day trend filter, after borrowing costs and fund fees. Since 1926, 2x with the
trend filter compounded about 17%/yr vs 10% for the market (worst drawdown 60%), but since
2000 it only matched the market; leverage without the filter fell 95-99% in 1929-32.

### The high-risk sleeve: `daytrader manage`

The `[manager]` section runs the account as a high-risk sleeve (the user's $10k):

- **Core rule:** UPRO (3x S&P 500) while SPY closes above its 200-day average, cash otherwise
  (enroll the account in Alpaca's high-yield cash program so idle cash earns interest).
  2017-2026 with the real fund: 18.3%/yr vs SPY's 13.8%, worst drop 52%; after tax (24%
  short-term, 15% long-term, everything sold at the end) 15.8%/yr vs 12.5%. The 2x version
  (SSO) only matched SPY after tax.
- **Crypto:** 15% of equity split between Bitcoin and Ether, each held while above its 200-day
  average (2021-2026: beat holding mostly by avoiding the 2022 crash; sensitive to settings).
- **Deposits:** new cash is invested on the next run while the trend is up.
- **Tax-loss harvesting:** a loss of at least $500 and 5% is realized by swapping UPRO for SPXL
  (same index, different issuer), never rebuying a fund sold at a loss within 30 days.
- **Report:** positions, days until lots turn long-term, realized gains and estimated tax for
  the year, the account's result against SPY, and a drawdown alert (25% default). Saved under
  `reports/`; alerts and orders also pop up as desktop notifications.
- **Kill switch:** `daytrader halt` stops `manage` and `run` from placing orders
  (`--flatten` also sells what the manager holds); `daytrader resume` lifts it.

Run `daytrader manage` once a day at 4:20pm ET or later (`--dry-run` shows the plan only).
Stock orders are decided on the last complete close and fill at the next open; crypto is
decided on the last complete UTC day and trades immediately. Paper by default; real money
needs `TRADING_MODE=live` plus `--live --yes-real-money`. The day-trading bot never touches
the manager's holdings and its daily-loss stop ignores their moves.

### Always on: the server, dashboard and push alerts

`daytrader serve` is meant to run on a server (see `deploy/README.md`: Docker Compose with
Caddy for HTTPS). It:

- runs the manager every day at 16:25 ET (`[server] manage_at`), catching up on a missed run;
- checks for fills every 2 minutes;
- records every alert (orders, fills, trend changes, drawdown, failures, a daily summary,
  service start/halt/resume) for the dashboard, and with the `push` build feature
  (`cargo build --release --features push`) also pushes them to your phone through ntfy
  (`NTFY_TOPIC` in `.env`; events chosen under `[notify]`);
- serves the dashboard (password login). The overview stays simple: equity, the result vs
  SPY, drop from peak, how much is invested, an account-vs-SPY chart, the market regime,
  holdings and recent activity, with Preview / Run now / Halt. Detail pages go deeper:
  **Performance** (chart by range, return/volatility/drawdown/best and worst day vs SPY,
  monthly returns), **Positions** (holdings, open orders, tax lots), **Signals** (price vs
  200-day average charts for SPY, BTC and ETH, two years of regime changes, the rule),
  **Projections** (thousands of simulated futures, see below),
  **Taxes** (realized gains by year, estimated tax), **Activity** (every alert, filterable),
  **Runs** (last run, saved reports) and **Settings** (config, notifications, kill switch).
  It installs to a phone home screen.

A scrolling ticker across the top shows the latest price and the day's move for
`[server] ticker` (indexes, the funds, a few large stocks, BTC and ETH) plus anything held;
it pauses on hover and refreshes every minute.

### Projections: simulated futures

`daytrader project` (and the Projections page) runs 2,000 simulated futures of the manager's
strategy. Each one strings together random 20-day stretches of real history (a block
bootstrap, so crashes and streaks stay intact), starts from today's real prices and trend,
and runs the same rule day by day: 3x SPY (minus the fund's borrowing cost and fee) while SPY
is above its 200-day average, cash otherwise, and the crypto sleeve on its own trend.
Stocks are drawn from every trading day since 2016; crypto's history is shorter (late 2020
on), so where a day has both they move together, and earlier stock days get crypto days from
a separate draw. Buy-and-hold SPY runs on the same draws. Settings are under `[projection]`.
It leaves out taxes and any future unlike the sampled years.

`daytrader project --compare` (and the "Compare variants" card) runs each alternative (3x, 2x,
1x with the trend rule, 3x without crypto, buy-and-hold SPY) 5 times on the same random
history, so the gaps come from the rules rather than luck, and shows the lowest and highest
run. A **risk check** names the highest leverage whose 1-in-10 bad year loses at most
`risk_limit` (30%).

**Automatic leverage** (`auto_leverage = true`): before each daily run the service re-runs
the comparison and moves the manager between the 3x pair (UPRO/SPXL), the 2x pair
(SSO/SPUU) and the 1x pair (SPY/IVV), never above `leverage`. It steps down at once and
steps back up only after the advice holds for `confirm_days` (5) daily checks in a row, so
it doesn't flip back and forth near the limit. A switch sells the old fund and, if the trend
is up, buys the new one at the next open (realizing any gain or loss), and sends an alert.
The current level is kept in the database; `daytrader manage` and the dashboard use it.
The simulations can't predict: what changes the advice day to day is mostly today's trend
state and the account's history, so expect switches to be rare. Set `auto_leverage = false`
to keep the advice as an alert only.

First run, 2026-12-13, starting in a downtrend, 1 year (average of 5 runs):

| | Bad (1 in 10) | Typical | Good (1 in 10) | Chance of a loss | Beats SPY | Falls 20%+ |
|---|---|---|---|---|---|---|
| 3x + trend, crypto 15% (current) | -23% | +11% | +77% | 37% | 51% | 63% |
| 2x + trend, crypto 15% | -15% | +10% | +52% | 34% | 45% | 33% |
| 1x + trend, crypto 15% | -7% | +8% | +31% | 27% | 28% | 2% |
| 3x + trend, no crypto | -27% | +10% | +86% | 39% | 50% | 72% |
| Buy & hold SPY | -6% | +16% | +39% | 18% | — | 15% |

Locally, `daytrader serve` without `DASHBOARD_PASSWORD` listens on 127.0.0.1:8642 only.
`daytrader notify-test` sends a test push (a build without `push` only records it).

### Market-wide screener, 6 years (2020-08 to 2026-12)

The paper's actual setup: each morning the 20 most unusually active US stocks (price > $5,
1M+ shares a day, delisted stocks included, split-adjusted), long the ones that opened up,
`orb_sip` entries, fills and stops on full-market (SIP) prices, $10k start:

| Stop (x daily range) | Return | Worst drop | Trades | Win rate | Avg R |
|---|---|---|---|---|---|
| 0.1 (paper) | -80.5% | 84% | 10,892 | 14% | -1.19 |
| 0.25 | -67.9% | 74% | 10,016 | 28% | -0.07 |
| 0.5 | -66.9% | 67% | 9,461 | 39% | -0.03 |

It lost at every stop width. With the tight stop, the average loss exceeded the planned risk
(-1.19R): fast stocks jump through tight stops. Leave `[screen] enabled = false`.

## Penny stocks and shorting (`daytrader penny`)

The engine can short: strategies return `Action::Short` with a stop above the price, the
simulator books the proceeds and checks stops against each bar's high, and the Alpaca broker
sends sell-side bracket orders only for stocks Alpaca marks easy to borrow.

`daytrader penny --fetch` downloads split-adjusted daily bars for every US stock, delisted
ones included (about 9.5 million bars, 2023 onward), and tests classic penny-stock trades
after spread costs. `daytrader penny --fade 0.5` runs the `gap_fade` short strategy minute
by minute on stocks under $5 that gap up at least 50%, and checks each stock's borrow
status at Alpaca today.

Results, 2023-01 .. 2026-12:
- Buying gap-ups or yesterday's big winners lost 33-96% a year after costs.
- Shorting 50%+ gap-ups at the open with a 30% stop made money in the daily test and in the
  minute test (+19% total at 0.5% risk per trade, worst drop 8%), but only 58 of the 373
  stocks are easy to borrow at Alpaca today, and on those it lost 2.3%.
- Shorting after the opening-range low breaks lost money in every variant.

Multi-asset trend rules (Faber's 5-asset GTAA, an 8-asset version, and trend + risk parity
scaled to a volatility target with margin) were far smoother than SPY over 2017-2026 (8-asset
GTAA: worst drop 7% vs 34%) but earned 6-8% a year vs SPY's 13.8%, and leverage with margin
interest didn't close the gap.

## Safety

- Paper trading by default. Real money needs `TRADING_MODE=live` in `.env` **and** `--live --yes-real-money`.
- `daytrader halt` is a kill switch for both `manage` and `run`.
- Every entry carries its stop on Alpaca's servers: a bracket order (stop and target), or a stop-only order for strategies that hold to the close. Both keep protecting the position if the bot crashes.
- Everything is flattened at 15:55 ET, or 5 minutes before an early close. Positions are never held overnight. Long only.
- The bot stops for the day after a 2% loss, and makes at most 10 trades a day.
- The $25k pattern-day-trader rule ended on June 4, 2026 (FINRA Rule 4210 change); Alpaca now limits day trading by intraday margin instead of counting trades. Margin, short selling and 4x intraday buying power need at least $2,000 of equity.
- Small accounts trade whole shares (bracket orders can't use fractional shares), so with a few thousand dollars the 25% position cap rules out expensive stocks.

## Caveats

- Keyword sentiment is crude: it can't tell who a phrase is about. Check what it does on real posts with `sentiment --recent`, and grow `lexicon.toml`.
- Backtest fills are at the bar close plus slippage, with no partial fills. Real results will be worse, especially for screened stocks in the first minutes after the open, when spreads are wide.
- The free `iex` feed covers part of all volume, so thinly traded symbols get sparse bars.
- Most day-trading strategies lose money after costs. Trust only the walk-forward numbers, and paper trade for weeks first.
