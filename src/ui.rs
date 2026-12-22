//! Dashboard pages. A simple overview at `/`, with detail pages for performance, positions,
//! signals, taxes, activity, runs and settings. Pages are a shell plus panels that htmx loads
//! from `/p/<panel>` (so a slow broker call never blocks the page) and reloads after actions.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use serde_json::{json, Value};

use crate::manager::{self, num};
use crate::models::ET;
use crate::notify;
use crate::server::{lock, App};
use crate::sim::{self, Comparison, History, Projection, Variant};
use crate::tax::{self, norm, LONG_TERM_DAYS};

// ---- formatting ----------------------------------------------------------------------

pub fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}

fn grouped(v: f64, decimals: usize) -> String {
    let s = format!("{:.*}", decimals, v.abs());
    let (int, frac) = s.split_once('.').map(|(a, b)| (a.to_string(), format!(".{b}"))).unwrap_or((s.clone(), String::new()));
    let mut out = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out + &frac
}

/// $1,234.56 (negative: -$1,234.56).
pub fn money(v: f64) -> String {
    format!("{}${}", if v < -0.005 { "-" } else { "" }, grouped(v, 2))
}

fn money0(v: f64) -> String {
    format!("{}${}", if v < -0.5 { "-" } else { "" }, grouped(v, 0))
}

/// Signed money for changes: +$12.30 / -$4.00.
fn smoney(v: f64) -> String {
    if v.abs() < 0.005 {
        money(0.0)
    } else if v > 0.0 {
        format!("+{}", money(v))
    } else {
        money(v)
    }
}

/// A percentage given in percent units: +1.23%.
fn pct(v: f64) -> String {
    format!("{v:+.2}%")
}

pub fn qty(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 {
        format!("{}", v.round() as i64)
    } else {
        let s = format!("{v:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// A fall from peak (a fraction): -12.3%, or 0% when there was none.
fn drop(f: f64) -> String {
    if f < 0.0005 { "0%".into() } else { format!("-{:.1}%", f * 100.0) }
}

fn tone(v: f64) -> &'static str {
    if v > 1e-9 {
        "up"
    } else if v < -1e-9 {
        "down"
    } else {
        "flat"
    }
}

fn ago(ts: i64) -> String {
    let s = (Utc::now().timestamp() - ts).max(0);
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", s / 60),
        3600..86400 => format!("{}h ago", s / 3600),
        86400..604800 => format!("{}d ago", s / 86400),
        _ => DateTime::from_timestamp(ts, 0).map(|t| t.with_timezone(&ET).format("%b %-d, %Y").to_string()).unwrap_or_default(),
    }
}

fn et_time(t: DateTime<Utc>) -> String {
    t.with_timezone(&ET).format("%b %-d, %-I:%M %p ET").to_string()
}

fn until(t: DateTime<Utc>) -> String {
    // e.g. "in 3h 5m"
    let m = (t - Utc::now()).num_minutes().max(0);
    if m >= 60 * 24 {
        format!("in {}d {}h", m / 1440, (m % 1440) / 60)
    } else if m >= 60 {
        format!("in {}h {}m", m / 60, m % 60)
    } else {
        format!("in {m}m")
    }
}

// ---- icons (24px, stroke) ------------------------------------------------------------

fn icon(name: &str) -> String {
    let p = match name {
        "home" => r##"<path d="M3 10.5 12 3l9 7.5V21h-6v-6H9v6H3z"/>"##,
        "chart" => r##"<path d="M3 3v18h18"/><path d="m7 15 4-4 3 3 5-6"/>"##,
        "wallet" => r##"<rect x="3" y="6" width="18" height="14" rx="2"/><path d="M3 10h18"/><path d="M16 15h2"/>"##,
        "signal" => r##"<circle cx="12" cy="12" r="9"/><path d="M3.5 14h4l2.5-4 4 6 2.5-4h4"/>"##,
        "receipt" => r##"<path d="M5 3h14v18l-3-2-2 2-2-2-2 2-2-2-3 2z"/><path d="M9 8h6M9 12h6M9 16h3"/>"##,
        "bell" => r##"<path d="M6 8a6 6 0 1 1 12 0c0 7 3 8 3 8H3s3-1 3-8"/><path d="M10 20a2 2 0 0 0 4 0"/>"##,
        "terminal" => r##"<path d="m4 17 6-5-6-5"/><path d="M12 19h8"/>"##,
        "sliders" => r##"<path d="M4 6h9M17 6h3M4 12h3M11 12h9M4 18h11M19 18h1"/><circle cx="15" cy="6" r="2"/><circle cx="9" cy="12" r="2"/><circle cx="17" cy="18" r="2"/>"##,
        "play" => r##"<path d="M7 4v16l13-8z"/>"##,
        "eye" => r##"<path d="M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7S2 12 2 12z"/><circle cx="12" cy="12" r="3"/>"##,
        "stop" => r##"<path d="M8 2h8l6 6v8l-6 6H8l-6-6V8z"/><path d="M9 12h6"/>"##,
        "logout" => r##"<path d="M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4"/><path d="m16 17 5-5-5-5"/><path d="M21 12H9"/>"##,
        "arrow" => r##"<path d="M5 12h14M13 6l6 6-6 6"/>"##,
        "send" => r##"<path d="m22 2-7 20-4-9-9-4z"/><path d="M22 2 11 13"/>"##,
        "check" => r##"<path d="m5 12 5 5L20 7"/>"##,
        "x" => r##"<path d="M6 6l12 12M18 6 6 18"/>"##,
        "alert" => r##"<path d="M12 3 2 21h20z"/><path d="M12 10v4M12 17.5v.5"/>"##,
        "zap" => r##"<path d="M13 2 4 14h7l-1 8 9-12h-7z"/>"##,
        "trend" => r##"<path d="m3 17 6-6 4 4 8-8"/><path d="M15 7h6v6"/>"##,
        "gear" => r##"<circle cx="12" cy="12" r="3"/><path d="M12 2v3M12 19v3M2 12h3M19 12h3M4.9 4.9l2.1 2.1M17 17l2.1 2.1M4.9 19.1 7 17M17 7l2.1-2.1"/>"##,
        "dice" => r##"<rect x="3" y="3" width="18" height="18" rx="4"/><circle cx="8.5" cy="8.5" r=".6"/><circle cx="12" cy="12" r=".6"/><circle cx="15.5" cy="15.5" r=".6"/>"##,
        "refresh" => r##"<path d="M21 12a9 9 0 1 1-2.6-6.4"/><path d="M21 4v5h-5"/>"##,
        "file" => r##"<path d="M14 3H6v18h12V7z"/><path d="M14 3v4h4"/>"##,
        _ => r##"<circle cx="12" cy="12" r="9"/>"##,
    };
    format!(r##"<svg class="icon" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">{p}</svg>"##)
}

fn kind_icon(kind: &str) -> &'static str {
    match kind {
        "order" => "send",
        "fill" => "check",
        "trend" => "trend",
        "drawdown" | "failure" => "alert",
        "summary" => "file",
        "day-trade" => "zap",
        "service" | "test" => "gear",
        _ => "bell",
    }
}

// ---- page chrome ---------------------------------------------------------------------

fn head(title: &str) -> String {
    format!(
        r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover">
<meta name="robots" content="noindex">
<meta name="theme-color" content="#090c11">
<title>{} · Trader</title>
<link rel="icon" href="/logo.svg?v={v}" type="image/svg+xml">
<link rel="apple-touch-icon" href="/logo.svg?v={v}">
<link rel="manifest" href="/manifest.webmanifest">
<link rel="stylesheet" href="/app.css?v={v}">
<script src="/htmx.min.js?v={v}" defer></script>
<script src="/app.js?v={v}" defer></script>
</head>
"##,
        esc(title),
        v = crate::server::asset_version()
    )
}

const NAV: [(&str, &str, &str); 8] = [
    ("/", "Overview", "home"),
    ("/performance", "Performance", "chart"),
    ("/positions", "Positions", "wallet"),
    ("/signals", "Signals", "signal"),
    ("/projections", "Projections", "dice"),
    ("/taxes", "Taxes", "receipt"),
    ("/activity", "Activity", "bell"),
    ("/runs", "Runs", "terminal"),
];

fn nav_link(path: &str, href: &str, label: &str, ic: &str) -> String {
    let cur = if path == href { r##" aria-current="page""## } else { "" };
    format!(r##"<a href="{href}"{cur}>{}<span>{label}</span></a>"##, icon(ic))
}

fn wordmark() -> &'static str {
    r##"<span class="wordmark"><span class="wm-prompt">bangasser</span><span class="wm-sep">/</span><span class="wm-app">trader</span></span>"##
}

struct Page<'a> {
    path: &'a str,
    title: &'a str,
    eyebrow: &'a str,
    sub: String,
    actions: String,
    body: String,
}

fn shell(app: &App, p: Page) -> String {
    let mut nav = String::new();
    for (href, label, ic) in NAV {
        nav += &nav_link(p.path, href, label, ic);
    }
    let mode = if app.live { r##"<span class="mode mode-live">Live</span>"## } else { r##"<span class="mode mode-paper">Paper</span>"## };
    let logout = if app.password.is_some() {
        format!(r##"<button class="btn btn-ghost btn-icon" hx-post="/logout" title="Sign out">{}<span class="sr-only">Sign out</span></button>"##, icon("logout"))
    } else {
        String::new()
    };
    format!(
        r##"{head}<body>
<div class="shell">
  <aside class="sidebar">
    <a class="brand" href="/"><img class="brand-mark" src="/logo.svg" alt="" width="32" height="32">{wm}</a>
    <nav class="nav" aria-label="Main">{nav}</nav>
    <nav class="nav nav-bottom" aria-label="Settings">{settings}</nav>
    <div class="side-status" hx-get="/p/status" hx-trigger="load, every 30s, refresh from:body"><div class="skel"></div></div>
    <div class="sidebar-foot">{mode}{logout}</div>
  </aside>
  <main class="main">
  <div class="ticker" hx-get="/p/ticker" hx-trigger="load, every 60s" aria-label="Market prices"></div>
  <div class="content">
    <header class="page-head">
      <div><p class="eyebrow">// {eyebrow}</p><h1>{title}</h1>{sub}</div>
      <div class="actions">{actions}</div>
    </header>
    <div id="run-out"></div>
    {body}
  </div></main>
</div>
<div id="toasts" aria-live="polite"></div>
<dialog id="confirm-dialog" aria-labelledby="confirm-title">
  <div class="dialog-head"><h2 id="confirm-title" data-confirm-title>Are you sure?</h2><p data-confirm-body></p></div>
  <div class="dialog-foot"><button type="button" class="btn" data-confirm-cancel>Cancel</button><button type="button" class="btn btn-primary" data-confirm-ok>Confirm</button></div>
</dialog>
</body>
</html>"##,
        head = head(p.title),
        wm = wordmark(),
        settings = nav_link(p.path, "/settings", "Settings", "sliders"),
        eyebrow = esc(p.eyebrow),
        title = esc(p.title),
        sub = if p.sub.is_empty() { String::new() } else { format!(r##"<p class="sub">{}</p>"##, p.sub) },
        actions = p.actions,
        body = p.body,
    )
}

/// A panel that loads from `/p/...` and reloads after any action.
fn lazy(url: &str, every: Option<&str>, lines: usize) -> String {
    let every = every.map(|e| format!(", every {e}")).unwrap_or_default();
    let skel = (0..lines.max(1)).map(|_| r##"<div class="skel"></div>"##).collect::<String>();
    format!(r##"<div class="lazy" hx-get="{}" hx-trigger="load, refresh from:body{every}">{skel}</div>"##, esc(url))
}

fn card(title: &str, link: Option<(&str, &str)>, body: &str) -> String {
    let link = link.map(|(href, label)| format!(r##"<a class="card-link" href="{href}">{label} {}</a>"##, icon("arrow"))).unwrap_or_default();
    format!(r##"<section class="card"><div class="card-head"><h2>{}</h2>{link}</div>{body}</section>"##, esc(title))
}

fn empty(title: &str, text: &str) -> String {
    format!(r##"<div class="empty"><h3>{}</h3><p>{}</p></div>"##, esc(title), esc(text))
}

pub fn error_box(msg: &str) -> String {
    format!(r##"<div class="alert alert-error">{}<span>{}</span></div>"##, icon("alert"), esc(msg))
}

pub fn terminal(title: &str, out: &str) -> String {
    format!(
        r##"<section class="term"><div class="term-head"><span class="term-dots"><i></i><i></i><i></i></span><span>{}</span><button class="btn btn-ghost btn-icon" data-dismiss title="Close">{}</button></div><pre>{}</pre></section>"##,
        esc(title),
        icon("x"),
        esc(out)
    )
}

fn action_buttons(halt: bool) -> String {
    let mut s = format!(
        r##"<button class="btn" hx-post="/action/plan" hx-target="#run-out" hx-disabled-elt="this">{} Preview plan</button><button class="btn btn-primary" hx-post="/action/manage" hx-target="#run-out" hx-disabled-elt="this" hx-confirm="The manager will check the signals and place any orders the plan calls for." data-confirm-title="Run the manager now?" data-confirm-ok="Run now">{} Run now</button>"##,
        icon("eye"),
        icon("play")
    );
    if halt {
        s += &format!(
            r##"<button class="btn btn-danger" hx-post="/action/halt" hx-target="#run-out" hx-confirm="Cancels open orders and blocks new ones until you resume. Holdings stay as they are." data-confirm-title="Halt trading?" data-confirm-ok="Halt" data-confirm-danger>{} Halt</button>"##,
            icon("stop")
        );
    }
    s
}

pub fn login_page(err: Option<&str>) -> String {
    let err = err.map(error_box).unwrap_or_default();
    format!(
        r##"{}<body class="login-body">
<main class="login">
  <div class="login-card card">
    <div class="brand"><img class="brand-mark" src="/logo.svg" alt="" width="40" height="40">{}</div>
    <p class="eyebrow">// sign in</p>
    <h1>Welcome back</h1>
    <p class="sub">Enter the dashboard password.</p>
    {err}
    <form method="post" action="/login">
      <label class="label" for="pw">Password</label>
      <input id="pw" type="password" name="password" autocomplete="current-password" required autofocus>
      <button class="btn btn-primary btn-block btn-lg" type="submit">Sign in</button>
    </form>
  </div>
</main>
</body>
</html>"##,
        head("Sign in"),
        wordmark()
    )
}

pub fn manifest() -> String {
    json!({
        "name": "Trader",
        "short_name": "Trader",
        "start_url": "/",
        "display": "standalone",
        "background_color": "#090c11",
        "theme_color": "#090c11",
        "icons": [{ "src": "/logo.svg", "sizes": "any", "type": "image/svg+xml", "purpose": "any" }]
    })
    .to_string()
}

pub fn not_found(app: &App, path: &str) -> String {
    shell(
        app,
        Page {
            path,
            title: "Not found",
            eyebrow: "404",
            sub: String::new(),
            actions: String::new(),
            body: format!(r##"<section class="card">{}</section>"##, empty("Nothing here", "That page doesn't exist.")),
        },
    )
}

// ---- pages ---------------------------------------------------------------------------

pub fn page(app: &App, path: &str, q: &HashMap<String, String>) -> Result<Option<String>> {
    let m = &app.manager();
    let strategy = format!(
        "{} while {} is above its {}-day average, cash otherwise{}",
        esc(&m.funds.first().cloned().unwrap_or_default()),
        esc(&m.signal),
        m.sma,
        if m.crypto.enabled { format!(" · crypto trend sleeve {:.0}%", m.crypto.allocation * 100.0) } else { String::new() }
    );
    let p = match path {
        "/" => Page {
            path,
            title: "Overview",
            eyebrow: "overview",
            sub: strategy,
            actions: action_buttons(true),
            body: format!(
                r##"<div class="stats-row">{stats}</div>
<div class="grid-main">
  <section class="card" id="perf">{chart}</section>
  <div class="stack">{regime}{outlook}{holdings}</div>
</div>
{activity}"##,
                stats = lazy("/p/stats", Some("60s"), 1),
                chart = lazy("/p/chart?range=3M", None, 6),
                regime = card("Market regime", Some(("/signals", "Signals")), &lazy("/p/regime", Some("300s"), 3)),
                holdings = card("Holdings", Some(("/positions", "Positions")), &lazy("/p/holdings", Some("60s"), 3)),
                outlook = card("1-year outlook", Some(("/projections", "Projections")), &lazy("/p/outlook", None, 3)),
                activity = card("Recent activity", Some(("/activity", "All activity")), &lazy("/p/activity?n=6", Some("60s"), 3)),
            ),
        },
        "/performance" => Page {
            path,
            title: "Performance",
            eyebrow: "performance",
            sub: "The account against buy-and-hold SPY (dividends included), after every deposit and withdrawal.".into(),
            actions: String::new(),
            body: format!(
                r##"<section class="card" id="perf">{}</section>{}"##,
                lazy("/p/chart?range=1Y&detail=1", None, 8),
                card("Monthly returns", None, &lazy("/p/monthly", None, 4)),
            ),
        },
        "/positions" => Page {
            path,
            title: "Positions",
            eyebrow: "positions",
            sub: "What the account holds, orders waiting to fill, and the tax lots behind each holding.".into(),
            actions: String::new(),
            body: format!(
                "{}{}{}",
                card("Holdings", None, &lazy("/p/positions", Some("60s"), 3)),
                card("Open orders", None, &lazy("/p/orders", Some("60s"), 2)),
                card("Tax lots", Some(("/taxes", "Taxes")), &lazy("/p/lots", None, 3)),
            ),
        },
        "/signals" => {
            let mut body = format!(r##"<section class="card">{}</section>"##, lazy(&format!("/p/trend?sym={}", m.signal), Some("600s"), 6));
            if m.crypto.enabled {
                body += r##"<div class="grid-2">"##;
                for s in &m.crypto.symbols {
                    body += &format!(r##"<section class="card">{}</section>"##, lazy(&format!("/p/trend?sym={}", s.replace('/', "%2F")), Some("600s"), 5));
                }
                body += "</div>";
            }
            body += &card("Regime changes", None, &lazy("/p/switches", None, 3));
            body += &card("The rule", None, &rule_text(app));
            Page { path, title: "Signals", eyebrow: "signals", sub: "The trend checks that decide what the account holds.".into(), actions: action_buttons(false), body }
        }
        "/projections" => {
            let pc = &app.settings.projection;
            Page {
                path,
                title: "Projections",
                eyebrow: "projections",
                sub: format!(
                    "{} simulated futures for this strategy, each built from real market history and starting from today's prices and trend. Not a forecast: the spread is the answer.",
                    grouped(pc.paths as f64, 0)
                ),
                actions: String::new(),
                body: format!(
                    r##"<section class="card">{}</section><section class="card">{}</section>{}"##,
                    lazy("/p/projection?h=252", None, 8),
                    lazy("/p/compare?h=252", None, 6),
                    card("How the simulation works", None, &sim_text(app))
                ),
            }
        }
        "/taxes" => {
            let this = Utc::now().with_timezone(&ET).year();
            let year: i32 = q.get("year").and_then(|y| y.parse().ok()).filter(|y| (2000..=this).contains(y)).unwrap_or(this);
            let tabs: String = (this - 2..=this)
                .rev()
                .map(|y| format!(r##"<a href="/taxes?year={y}"{}>{y}</a>"##, if y == year { r##" aria-current="page""## } else { "" }))
                .collect();
            Page {
                path,
                title: "Taxes",
                eyebrow: "taxes",
                sub: format!(
                    "Estimates from your fills, first-in first-out, at {:.0}% short-term and {:.0}% long-term. Not tax advice.",
                    m.short_term_rate * 100.0,
                    m.long_term_rate * 100.0
                ),
                actions: format!(r##"<nav class="segmented">{tabs}</nav>"##),
                body: lazy(&format!("/p/taxes?year={year}"), None, 6),
            }
        }
        "/activity" => {
            let f = q.get("f").map(String::as_str).unwrap_or("all");
            let f = if FILTERS.iter().any(|(k, _, _)| *k == f) { f } else { "all" };
            let tabs: String = FILTERS
                .iter()
                .map(|(k, label, _)| format!(r##"<a href="/activity?f={k}"{}>{label}</a>"##, if *k == f { r##" aria-current="page""## } else { "" }))
                .collect();
            Page {
                path,
                title: "Activity",
                eyebrow: "activity",
                sub: if notify::PUSH_BUILT {
                    "Every alert the bot raised. The ones you've enabled are also pushed to your phone.".into()
                } else {
                    "Every alert the bot raised. Push notifications aren't built in (cargo feature <code>push</code>).".into()
                },
                actions: format!(r##"<nav class="segmented">{tabs}</nav>"##),
                body: format!(r##"<section class="card">{}</section>"##, lazy(&format!("/p/activity?n=300&f={f}"), Some("60s"), 6)),
            }
        }
        "/runs" => {
            let mut body = card("Last run", None, &lazy("/p/lastrun", None, 4));
            if let Some(name) = q.get("report") {
                body = match read_report(name) {
                    Some(text) => terminal(&format!("Report · {name}"), &text),
                    None => error_box("No such report."),
                } + &body;
            }
            body += &card("Saved reports", None, &lazy("/p/reports", None, 4));
            Page {
                path,
                title: "Runs",
                eyebrow: "runs",
                sub: format!("The manager runs every day at {} ET. Each run's summary is saved as a report.", esc(&app.cfg().manage_at)),
                actions: action_buttons(false),
                body,
            }
        }
        "/settings" => Page { path, title: "Settings", eyebrow: "settings", sub: "Set in config/settings.toml and .env on the server. Restart the service after changing them.".into(), actions: String::new(), body: settings_body(app)? },
        _ => return Ok(None),
    };
    Ok(Some(shell(app, p)))
}

const FILTERS: [(&str, &str, &[&str]); 5] = [
    ("all", "All", &[]),
    ("trades", "Trades", &["order", "fill", "day-trade"]),
    ("signals", "Signals", &["trend", "summary"]),
    ("problems", "Problems", &["failure", "drawdown"]),
    ("system", "System", &["service", "test"]),
];

fn rule_text(app: &App) -> String {
    let m = &app.manager();
    let fund = m.funds.first().cloned().unwrap_or_default();
    let twin = m.funds.get(1).cloned().unwrap_or_default();
    let mut s = format!(
        r##"<div class="card-body prose"><p>Every day at {at} ET the manager checks whether <b>{sig}</b> closed above its <b>{n}-day average</b>.</p>
<ul><li><b>Above:</b> hold {fund} with {alloc:.0}% of the stock money.</li>
<li><b>Below:</b> sell and hold cash, which earns interest.</li>
<li>{twin} is {fund}'s twin: a losing {fund} position can be swapped into it to bank a tax loss (at least {minl} and {minp:.0}% of cost), never buying back within {wash} days.</li>"##,
        at = esc(&app.cfg().manage_at),
        sig = esc(&m.signal),
        n = m.sma,
        fund = esc(&fund),
        twin = esc(&twin),
        alloc = m.allocation * 100.0,
        minl = money0(m.harvest_min_loss),
        minp = m.harvest_min_pct * 100.0,
        wash = tax::WASH_DAYS,
    );
    if m.crypto.enabled {
        s += &format!(
            "<li><b>Crypto:</b> {:.0}% of the account, split across {}, each held only while above its {}-day average.</li>",
            m.crypto.allocation * 100.0,
            esc(&m.crypto.symbols.join(" and ")),
            m.crypto.sma
        );
    }
    s + &format!("<li>An alert fires if the account falls {:.0}% below its peak.</li></ul></div>", m.drawdown_alert * 100.0)
}

fn settings_body(app: &App) -> Result<String> {
    let m = &app.manager();
    let c = app.cfg();
    let n = &app.settings.notify;
    let yes = |b: bool| if b { r##"<span class="badge badge-green">On</span>"## } else { r##"<span class="badge">Off</span>"## };
    let strategy = format!(
        r##"<dl class="dl card-body">
<dt>Signal</dt><dd>{} vs its {}-day average</dd>
<dt>Fund / twin</dt><dd>{}</dd>
<dt>Allocation</dt><dd>{:.0}% of stock money</dd>
<dt>Smallest trade</dt><dd>{} or {:.0}% of target</dd>
<dt>Tax-loss harvesting</dt><dd>{}</dd>
<dt>Crypto sleeve</dt><dd>{}</dd>
<dt>Drawdown alert</dt><dd>{:.0}% below peak</dd>
</dl>"##,
        esc(&m.signal),
        m.sma,
        esc(&m.funds.join(" / ")),
        m.allocation * 100.0,
        money0(m.min_trade),
        m.top_up * 100.0,
        yes(m.harvest),
        if m.crypto.enabled { format!("{:.0}% across {}", m.crypto.allocation * 100.0, esc(&m.crypto.symbols.join(", "))) } else { "Off".into() },
        m.drawdown_alert * 100.0,
    );
    let service = format!(
        r##"<dl class="dl card-body">
<dt>Mode</dt><dd>{}</dd>
<dt>Daily run</dt><dd>{} ET, every day</dd>
<dt>Fill checks</dt><dd>every {}s</dd>
<dt>Paper day trader</dt><dd>{}</dd>
<dt>Public URL</dt><dd>{}</dd>
<dt>Sign-in</dt><dd>{}</dd>
<dt>Running since</dt><dd>{}</dd>
</dl>"##,
        if app.live { r##"<span class="badge badge-red">Live money</span>"## } else { r##"<span class="badge badge-blue">Paper</span>"## },
        esc(&c.manage_at),
        c.fill_poll_secs,
        yes(c.day_trader),
        if c.public_url.is_empty() { "<span class=\"faint\">not set</span>".into() } else { esc(&c.public_url) },
        if app.password.is_some() { "Password required" } else { "Off (localhost only)" },
        et_time(app.started),
    );
    let push_state = match (notify::PUSH_BUILT, notify::push_configured()) {
        (false, _) => r##"<span class="badge">Not built</span> <span class="faint">rebuild with <code>--features push</code></span>"##.to_string(),
        (true, None) => r##"<span class="badge badge-amber">No topic</span> <span class="faint">set NTFY_TOPIC in .env</span>"##.to_string(),
        (true, Some(t)) => format!(r##"<span class="badge badge-green">On</span> <span class="mono faint">{}</span>"##, esc(&t)),
    };
    let notifications = format!(
        r##"<dl class="dl card-body">
<dt>Push</dt><dd>{push_state}</dd>
<dt>Orders placed</dt><dd>{}</dd><dt>Fills</dt><dd>{}</dd><dt>Trend changes</dt><dd>{}</dd><dt>Drawdown</dt><dd>{}</dd>
<dt>Failures</dt><dd>{}</dd><dt>Daily summary</dt><dd>{}</dd><dt>Day trades</dt><dd>{}</dd><dt>Service</dt><dd>{}</dd>
</dl><div class="card-foot"><button class="btn" hx-post="/action/test-push" hx-swap="none">{} Send a test</button></div>"##,
        yes(n.orders),
        yes(n.fills),
        yes(n.trend_changes),
        yes(n.drawdown),
        yes(n.failures),
        yes(n.daily_summary),
        yes(n.day_trades),
        yes(n.service),
        icon("send"),
    );
    let halted = manager::halted(&app.store()?)?;
    let kill = format!(
        r##"<div class="card-body"><p>{}</p></div><div class="card-foot">
<button class="btn btn-danger" hx-post="/action/halt" hx-target="#run-out" hx-confirm="Cancels open orders and blocks new ones until you resume. Holdings stay as they are." data-confirm-title="Halt trading?" data-confirm-ok="Halt" data-confirm-danger>{} Halt</button>
<button class="btn btn-danger-solid" hx-post="/action/halt-flatten" hx-target="#run-out" hx-confirm="Cancels open orders, blocks new ones, and sells everything the manager holds at market." data-confirm-title="Halt and sell everything?" data-confirm-ok="Halt and sell" data-confirm-danger>{} Halt and sell</button>
<button class="btn" hx-post="/action/resume" hx-swap="none" hx-confirm="The next run will trade normally." data-confirm-title="Resume trading?" data-confirm-ok="Resume"{}>{} Resume</button>
</div>"##,
        match &halted {
            Some(r) => format!(r##"<span class="badge badge-red">Halted</span> {}"##, esc(r)),
            None => r##"<span class="badge badge-green">Trading allowed</span> Halting cancels open orders and blocks new ones until you resume."##.into(),
        },
        icon("stop"),
        icon("x"),
        if halted.is_none() { " disabled" } else { "" },
        icon("play"),
    );
    Ok(format!(
        r##"<div class="grid-2">{}{}</div><div class="grid-2">{}<section class="card card-danger"><div class="card-head"><h2>Kill switch</h2></div>{kill}</section></div>"##,
        card("Strategy", None, &strategy),
        card("Service", None, &service),
        card("Notifications", None, &notifications),
    ))
}

// ---- panels --------------------------------------------------------------------------

pub fn partial(app: &App, name: &str, q: &HashMap<String, String>) -> Result<Option<String>> {
    let g = |k: &str| q.get(k).map(String::as_str).unwrap_or("");
    let res: Result<String> = match name {
        "status" => app.cached("status", 30, || status(app)),
        "stats" => app.cached("stats", 30, || stats(app)),
        "chart" => {
            let r = RANGES.iter().find(|(k, _)| *k == g("range")).map(|(k, _)| *k).unwrap_or("3M");
            let detail = g("detail") == "1";
            app.cached(&format!("chart:{r}:{detail}"), 300, || perf_panel(app, r, detail))
        }
        "monthly" => app.cached("monthly", 600, || monthly(app)),
        "regime" => app.cached("regime", 300, || regime_panel(app)),
        "holdings" => app.cached("holdings", 30, || holdings(app)),
        "positions" => app.cached("positions", 30, || positions(app)),
        "orders" => app.cached("orders", 30, || orders(app)),
        "lots" => app.cached("lots", 120, || lots(app)),
        "trend" => {
            let m = &app.manager();
            let sym = g("sym");
            if sym != m.signal && !m.crypto.symbols.iter().any(|s| s == sym) {
                return Ok(None);
            }
            app.cached(&format!("trend:{sym}"), 600, || trend_panel(app, sym))
        }
        "switches" => app.cached("switches", 600, || switches(app)),
        "ticker" => app.cached("ticker", 30, || ticker(app)),
        "outlook" => outlook(app),
        "compare" => compare_panel(app, if g("h") == "126" { 126 } else { 252 }),
        "projection" => {
            let h = if g("h") == "126" { 126 } else { 252 };
            let seed = match g("seed") {
                "new" => Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64,
                v => v.parse().unwrap_or_else(|_| day_seed()),
            };
            projection_panel(app, h, seed)
        }
        "taxes" => {
            let year: i32 = g("year").parse().unwrap_or_else(|_| Utc::now().year());
            app.cached(&format!("taxes:{year}"), 120, || taxes(app, year))
        }
        "activity" => activity(app, g("n").parse().unwrap_or(6).clamp(1, 1000), g("f")),
        "lastrun" => Ok(lastrun(app)),
        "reports" => Ok(reports()),
        _ => return Ok(None),
    };
    // A panel that fails shows the error in place (no toast: panels refresh on a timer).
    Ok(Some(res.unwrap_or_else(|e| error_box(&format!("{e:#}")))))
}

fn status(app: &App) -> Result<String> {
    let clock = app.client()?.clock()?;
    let halted = manager::halted(&app.store()?)?;
    let next = app.next_run()?;
    let market = if clock.is_open {
        format!(r##"<div class="st"><span class="dot dot-live"></span>Open<span class="faint">closes {}</span></div>"##, until(clock.next_close))
    } else {
        format!(r##"<div class="st"><span class="dot"></span>Closed<span class="faint">opens {}</span></div>"##, until(clock.next_open))
    };
    let halt = halted.map(|_| r##"<div class="st st-halt"><span class="dot dot-red"></span>Trading halted</div>"##.to_string()).unwrap_or_default();
    Ok(format!(r##"{market}<div class="st"><span class="dot dot-accent"></span>Next run<span class="faint">{}</span></div>{halt}"##, until(next)))
}

const RANGES: [(&str, &str); 5] = [("1M", "1M"), ("3M", "3M"), ("6M", "6M"), ("1Y", "1A"), ("ALL", "5A")];

struct Perf {
    dates: Vec<NaiveDate>,
    equity: Vec<f64>,
    /// Growth of $1 (deposits and withdrawals removed).
    acct: Vec<f64>,
    spy: Vec<Option<f64>>,
}

fn perf(app: &App, period: &str) -> Result<Option<Perf>> {
    let client = app.client()?;
    let h = client.portfolio_history(period)?;
    let arr = |k: &str| h[k].as_array().cloned().unwrap_or_default();
    let ts: Vec<i64> = arr("timestamp").iter().filter_map(Value::as_i64).collect();
    let eq: Vec<f64> = arr("equity").iter().map(|v| v.as_f64().unwrap_or(0.0)).collect();
    let pl: Vec<f64> = arr("profit_loss_pct").iter().map(|v| v.as_f64().unwrap_or(0.0)).collect();
    if ts.len() != eq.len() || ts.len() != pl.len() {
        return Ok(None);
    }
    let Some(first) = eq.iter().position(|e| *e > 0.0) else { return Ok(None) };
    if ts.len() - first < 2 {
        return Ok(None);
    }
    let dates: Vec<NaiveDate> = ts[first..].iter().map(|t| DateTime::from_timestamp(*t, 0).unwrap_or_default().with_timezone(&ET).date_naive()).collect();
    let acct: Vec<f64> = pl[first..].iter().map(|p| (1.0 + p) / (1.0 + pl[first])).collect();
    let start = dates[0].and_hms_opt(0, 0, 0).unwrap_or_default().and_utc() - Duration::days(7);
    let bars = client.bars_adjusted(&["SPY".to_string()], "1Day", start, Utc::now() - Duration::minutes(16), "sip", "all")?;
    let spy_closes: Vec<(NaiveDate, f64)> = bars.get("SPY").map(|b| b.iter().map(|x| (x.ts.date_naive(), x.close)).collect()).unwrap_or_default();
    Ok(Some(Perf { spy: align(&dates, &spy_closes), equity: eq[first..].to_vec(), acct, dates }))
}

/// Each date's last known close (on or before it), as growth of $1 from the first date.
fn align(dates: &[NaiveDate], closes: &[(NaiveDate, f64)]) -> Vec<Option<f64>> {
    let mut j = 0;
    let mut last: Option<f64> = None;
    let mut raw = Vec::with_capacity(dates.len());
    for d in dates {
        while j < closes.len() && closes[j].0 <= *d {
            last = Some(closes[j].1);
            j += 1;
        }
        raw.push(last);
    }
    let base = raw.iter().flatten().next().copied();
    raw.into_iter().map(|v| Some(v? / base?)).collect()
}

fn max_drawdown(idx: &[f64]) -> (f64, f64) {
    let (mut peak, mut worst) = (f64::MIN, 0.0f64);
    for v in idx {
        peak = peak.max(*v);
        worst = worst.max(1.0 - v / peak);
    }
    let now = idx.last().map(|v| 1.0 - v / peak).unwrap_or(0.0);
    (worst, now)
}

fn stats(app: &App) -> Result<String> {
    let client = app.client()?;
    let a = client.account()?;
    let (equity, last) = (num(&a["equity"]), num(&a["last_equity"]));
    let cash = num(&a["cash"]);
    let invested = num(&a["long_market_value"]);
    let day = equity - last;
    let day_pct = if last > 0.0 { day / last * 100.0 } else { 0.0 };
    let p = perf(app, "1A")?;
    let tile = |href: &str, label: &str, value: String, cls: &str, sub: String| {
        format!(r##"<a class="stat card" href="{href}"><div class="stat-label">{label}</div><div class="stat-value {cls}">{value}</div><div class="stat-sub">{sub}</div></a>"##)
    };
    let mut s = tile("/performance", "Equity", money(equity), "", format!(r##"<span class="{}">{} ({})</span> today"##, tone(day), smoney(day), pct(day_pct)));
    match &p {
        Some(p) => {
            let ours = (p.acct.last().copied().unwrap_or(1.0) - 1.0) * 100.0;
            let spy = p.spy.last().copied().flatten().map(|v| (v - 1.0) * 100.0).unwrap_or(0.0);
            let diff = ours - spy;
            s += &tile("/performance", "vs SPY", format!("{diff:+.1} pts"), tone(diff), format!("{} vs SPY {} · {}d", pct(ours), pct(spy), p.dates.len()));
            let (worst, now) = max_drawdown(&p.acct);
            s += &tile(
                "/performance",
                "From peak",
                if now < 0.0005 { "At peak".into() } else { drop(now) },
                if now > app.settings.manager.drawdown_alert * 0.5 { "down" } else { "" },
                format!("worst {} · alert at -{:.0}%", drop(worst), app.settings.manager.drawdown_alert * 100.0),
            );
        }
        None => {
            s += &tile("/performance", "vs SPY", "—".into(), "", "needs a few days of history".into());
            s += &tile("/performance", "From peak", "—".into(), "", "needs a few days of history".into());
        }
    }
    let exposure = if equity > 0.0 { invested / equity * 100.0 } else { 0.0 };
    s += &tile("/positions", "Invested", format!("{exposure:.0}%"), "", format!("{} in cash", money0(cash)));
    Ok(format!(r##"<div class="stats">{s}</div>"##))
}

fn perf_panel(app: &App, range: &str, detail: bool) -> Result<String> {
    let period = RANGES.iter().find(|(k, _)| *k == range).map(|(_, p)| *p).unwrap_or("3M");
    let seg: String = RANGES
        .iter()
        .map(|(k, _)| {
            format!(
                r##"<button class="{}" hx-get="/p/chart?range={k}{}" hx-target="closest .card" hx-swap="innerHTML">{k}</button>"##,
                if *k == range { "on" } else { "" },
                if detail { "&detail=1" } else { "" }
            )
        })
        .collect();
    let head = |extra: &str| format!(r##"<div class="card-head"><h2>Account vs SPY</h2>{extra}<div class="segmented seg-sm">{seg}</div></div>"##);
    let Some(p) = perf(app, period)? else {
        return Ok(head("") + &empty("Not enough history yet", "The chart appears after the account has a couple of days of history."));
    };
    let ours = (p.acct.last().copied().unwrap_or(1.0) - 1.0) * 100.0;
    let spy = p.spy.last().copied().flatten().map(|v| (v - 1.0) * 100.0).unwrap_or(0.0);
    let summary = format!(r##"<span class="head-figs"><b class="{}">{}</b><span class="faint">SPY {}</span></span>"##, tone(ours), pct(ours), pct(spy));
    let lines = [
        Line { name: "Account".into(), values: p.acct.iter().map(|v| Some((v - 1.0) * 100.0)).collect(), class: "s-acct", area: true, dashed: false, band: None },
        Line { name: "SPY".into(), values: p.spy.iter().map(|v| v.map(|x| (x - 1.0) * 100.0)).collect(), class: "s-spy", area: false, dashed: true, band: None },
    ];
    let mut out = head(&summary) + &format!(r##"<div class="card-body chart-body">{}{}</div>"##, legend(&lines), chart(&p.dates, &lines, Unit::Pct, 800, if detail { 320 } else { 240 }));
    if detail {
        out += &perf_table(&p);
    }
    Ok(out)
}

fn daily_returns(idx: &[f64]) -> Vec<f64> {
    idx.windows(2).map(|w| w[1] / w[0] - 1.0).collect()
}

fn perf_table(p: &Perf) -> String {
    let spy: Vec<f64> = p.spy.iter().map(|v| v.unwrap_or(1.0)).collect();
    let row = |label: &str, a: String, b: String| format!("<tr><td>{label}</td><td class=\"num\">{a}</td><td class=\"num\">{b}</td></tr>");
    let ret = |i: &[f64]| (i.last().copied().unwrap_or(1.0) - 1.0) * 100.0;
    let vol = |i: &[f64]| {
        let r = daily_returns(i);
        if r.len() < 2 {
            return 0.0;
        }
        let m = r.iter().sum::<f64>() / r.len() as f64;
        (r.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (r.len() - 1) as f64).sqrt() * 252f64.sqrt() * 100.0
    };
    let best = |i: &[f64]| daily_returns(i).into_iter().fold(f64::MIN, f64::max) * 100.0;
    let worst = |i: &[f64]| daily_returns(i).into_iter().fold(f64::MAX, f64::min) * 100.0;
    let up_days = |i: &[f64]| {
        let r = daily_returns(i);
        if r.is_empty() { 0.0 } else { r.iter().filter(|x| **x > 0.0).count() as f64 / r.len() as f64 * 100.0 }
    };
    let span = (*p.dates.last().unwrap_or(&p.dates[0]) - p.dates[0]).num_days();
    let mut rows = String::new();
    rows += &row("Return", pct(ret(&p.acct)), pct(ret(&spy)));
    rows += &row("Worst drop", drop(max_drawdown(&p.acct).0), drop(max_drawdown(&spy).0));
    rows += &row("Volatility (yearly)", format!("{:.1}%", vol(&p.acct)), format!("{:.1}%", vol(&spy)));
    rows += &row("Best day", pct(best(&p.acct)), pct(best(&spy)));
    rows += &row("Worst day", pct(worst(&p.acct)), pct(worst(&spy)));
    rows += &row("Up days", format!("{:.0}%", up_days(&p.acct)), format!("{:.0}%", up_days(&spy)));
    rows += &row(
        "Equity",
        format!("{} → {}", money0(p.equity[0]), money0(*p.equity.last().unwrap_or(&p.equity[0]))),
        format!("{span} days"),
    );
    format!(r##"<div class="table-wrap"><table class="table"><thead><tr><th></th><th class="num">Account</th><th class="num">SPY</th></tr></thead><tbody>{rows}</tbody></table></div>"##)
}

fn monthly(app: &App) -> Result<String> {
    let Some(p) = perf(app, "5A")? else {
        return Ok(empty("Not enough history yet", "Monthly returns appear once the account has history."));
    };
    // Last value of each month, and the value before the first month.
    let mut ends: BTreeMap<(i32, u32), f64> = BTreeMap::new();
    for (d, v) in p.dates.iter().zip(&p.acct) {
        ends.insert((d.year(), d.month()), *v);
    }
    let mut prev = p.acct[0];
    let mut rets: BTreeMap<(i32, u32), f64> = BTreeMap::new();
    for (k, v) in &ends {
        rets.insert(*k, (v / prev - 1.0) * 100.0);
        prev = *v;
    }
    let years: Vec<i32> = rets.keys().map(|k| k.0).collect::<std::collections::BTreeSet<_>>().into_iter().rev().collect();
    let mut rows = String::new();
    for y in years {
        let mut tr = format!("<tr><th>{y}</th>");
        let mut year = 1.0;
        for m in 1..=12 {
            match rets.get(&(y, m)) {
                Some(r) => {
                    year *= 1.0 + r / 100.0;
                    let a = (r.abs() / 8.0).min(1.0) * 0.55 + 0.08;
                    tr += &format!(r##"<td class="heat {}" style="--a:{a:.2}">{r:+.1}</td>"##, tone(*r));
                }
                None => tr += r##"<td class="heat"></td>"##,
            }
        }
        let yr = (year - 1.0) * 100.0;
        tr += &format!(r##"<td class="num {}"><b>{yr:+.1}%</b></td></tr>"##, tone(yr));
        rows += &tr;
    }
    let months: String = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().map(|m| format!("<th>{m}</th>")).collect();
    Ok(format!(r##"<div class="table-wrap"><table class="table heatmap"><thead><tr><th></th>{months}<th class="num">Year</th></tr></thead><tbody>{rows}</tbody></table></div>"##))
}

/// Daily closes, oldest first: crypto pairs (BTC/USD) or stocks (split- and dividend-adjusted).
fn closes(app: &App, sym: &str, days: i64) -> Result<Vec<(NaiveDate, f64)>> {
    let client = app.client()?;
    let start = Utc::now() - Duration::days(days);
    let bars = if sym.contains('/') {
        client.crypto_daily(&[sym.to_string()], start, Utc::now())?
    } else {
        client.bars_adjusted(&[sym.to_string()], "1Day", start, Utc::now() - Duration::minutes(16), "sip", "all")?
    };
    Ok(bars.get(sym).map(|b| b.iter().map(|x| (x.ts.date_naive(), x.close)).collect()).unwrap_or_default())
}

pub fn sma(v: &[f64], n: usize) -> Vec<Option<f64>> {
    let mut out = vec![None; v.len()];
    if n == 0 {
        return out;
    }
    let mut sum = 0.0;
    for i in 0..v.len() {
        sum += v[i];
        if i >= n {
            sum -= v[i - n];
        }
        if i + 1 >= n {
            out[i] = Some(sum / n as f64);
        }
    }
    out
}

#[derive(Debug, PartialEq)]
pub struct Regime {
    pub up: bool,
    pub last: f64,
    pub avg: f64,
    /// Consecutive closes on the current side of the average.
    pub days: usize,
}

pub fn regime(closes: &[f64], n: usize) -> Option<Regime> {
    let avg = sma(closes, n);
    let (last, a) = (*closes.last()?, (*avg.last()?)?);
    let up = last > a;
    let days = closes.iter().zip(&avg).rev().take_while(|(c, a)| a.is_some_and(|a| (**c > a) == up)).count();
    Some(Regime { up, last, avg: a, days })
}

/// Days where the close crossed to the other side of its average: (index, now above).
pub fn crossings(closes: &[f64], n: usize) -> Vec<(usize, bool)> {
    let avg = sma(closes, n);
    let mut out = vec![];
    let mut prev: Option<bool> = None;
    for (i, (c, a)) in closes.iter().zip(&avg).enumerate() {
        let Some(a) = a else { continue };
        let up = *c > *a;
        if prev.is_some_and(|p| p != up) {
            out.push((i, up));
        }
        prev = Some(up);
    }
    out
}

fn regime_badge(up: bool) -> &'static str {
    if up { r##"<span class="badge badge-green">Uptrend</span>"## } else { r##"<span class="badge badge-red">Downtrend</span>"## }
}

/// A gauge of how far price is from its average, -10%..+10%.
fn gauge(dist: f64) -> String {
    let pos = ((dist + 10.0) / 20.0).clamp(0.0, 1.0) * 100.0;
    format!(r##"<div class="gauge" title="{dist:+.1}% from the average"><span class="gauge-mid"></span><span class="gauge-pin {}" style="left:{pos:.1}%"></span></div><div class="gauge-scale"><span>-10%</span><span>average</span><span>+10%</span></div>"##, tone(dist))
}

fn regime_panel(app: &App) -> Result<String> {
    let m = &app.manager();
    let c: Vec<f64> = closes(app, &m.signal, m.sma as i64 * 2 + 40)?.into_iter().map(|x| x.1).collect();
    let Some(r) = regime(&c, m.sma) else { return Ok(empty("Not enough history", "Waiting for price history.")) };
    let dist = (r.last / r.avg - 1.0) * 100.0;
    let fund = m.funds.first().cloned().unwrap_or_default();
    let mut s = format!(
        r##"<div class="card-body regime">
<div class="regime-top">{badge}<span class="faint">{days} day{plural}</span></div>
<div class="regime-fig"><span class="big {t}">{dist:+.1}%</span><span class="faint">{sig} {last:.2} vs {n}-day {avg:.2}</span></div>
{gauge}
<div class="regime-target">Target: <b>{target}</b></div>"##,
        badge = regime_badge(r.up),
        days = r.days,
        plural = if r.days == 1 { "" } else { "s" },
        t = tone(dist),
        sig = esc(&m.signal),
        last = r.last,
        n = m.sma,
        avg = r.avg,
        gauge = gauge(dist),
        target = if r.up { esc(&fund) } else { "Cash".into() },
    );
    if m.crypto.enabled {
        s += r##"<div class="mini-rows">"##;
        for sym in &m.crypto.symbols {
            let c: Vec<f64> = closes(app, sym, m.crypto.sma as i64 * 2 + 40)?.into_iter().map(|x| x.1).collect();
            match regime(&c, m.crypto.sma) {
                Some(r) => {
                    let d = (r.last / r.avg - 1.0) * 100.0;
                    s += &format!(r##"<div class="mini-row"><span class="sym">{}</span><span class="{}">{d:+.1}%</span>{}</div>"##, esc(sym), tone(d), regime_badge(r.up));
                }
                None => s += &format!(r##"<div class="mini-row"><span class="sym">{}</span><span class="faint">no data</span></div>"##, esc(sym)),
            }
        }
        s += "</div>";
    }
    Ok(s + "</div>")
}

fn trend_panel(app: &App, sym: &str) -> Result<String> {
    let m = &app.manager();
    let n = if sym == m.signal { m.sma } else { m.crypto.sma };
    let data = closes(app, sym, 365 + n as i64 * 2)?;
    let v: Vec<f64> = data.iter().map(|x| x.1).collect();
    let Some(r) = regime(&v, n) else {
        return Ok(format!(r##"<div class="card-head"><h2>{}</h2></div>{}"##, esc(sym), empty("Not enough history", "Waiting for price history.")));
    };
    let avg = sma(&v, n);
    let keep = data.len().saturating_sub(if sym.contains('/') { 365 } else { 252 });
    let dates: Vec<NaiveDate> = data[keep..].iter().map(|x| x.0).collect();
    let lines = [
        Line { name: sym.into(), values: v[keep..].iter().map(|x| Some(*x)).collect(), class: "s-acct", area: false, dashed: false, band: None },
        Line { name: format!("{n}-day average"), values: avg[keep..].to_vec(), class: "s-spy", area: false, dashed: true, band: None },
    ];
    let dist = (r.last / r.avg - 1.0) * 100.0;
    Ok(format!(
        r##"<div class="card-head"><h2>{} trend</h2><span class="head-figs">{}<b class="{}">{dist:+.1}%</b><span class="faint">{} day{} · {:.2} vs {:.2}</span></span></div><div class="card-body chart-body">{}{}</div>"##,
        esc(sym),
        regime_badge(r.up),
        tone(dist),
        r.days,
        if r.days == 1 { "" } else { "s" },
        r.last,
        r.avg,
        legend(&lines),
        if sym.contains('/') { chart(&dates, &lines, Unit::Usd, 520, 250) } else { chart(&dates, &lines, Unit::Usd, 800, 260) },
    ))
}

fn switches(app: &App) -> Result<String> {
    let m = &app.manager();
    let data = closes(app, &m.signal, 365 * 3)?;
    let v: Vec<f64> = data.iter().map(|x| x.1).collect();
    let avg = sma(&v, m.sma);
    let cut = Utc::now().with_timezone(&ET).date_naive() - Duration::days(730);
    let xs: Vec<(usize, bool)> = crossings(&v, m.sma).into_iter().filter(|(i, _)| data[*i].0 >= cut).collect();
    if xs.is_empty() {
        return Ok(empty("No changes in two years", "The trend has stayed on one side of its average."));
    }
    let mut rows = String::new();
    for (k, (i, up)) in xs.iter().enumerate().rev() {
        let held = xs.get(k + 1).map(|(j, _)| (data[*j].0 - data[*i].0).num_days()).unwrap_or_else(|| (Utc::now().with_timezone(&ET).date_naive() - data[*i].0).num_days());
        rows += &format!(
            r##"<tr><td>{}</td><td>{}</td><td class="num">{:.2}</td><td class="num">{:.2}</td><td class="num">{held}d{}</td></tr>"##,
            data[*i].0.format("%b %-d, %Y"),
            regime_badge(*up),
            v[*i],
            avg[*i].unwrap_or(0.0),
            if k + 1 == xs.len() { " · now" } else { "" },
        );
    }
    Ok(format!(
        r##"<div class="card-body"><p class="faint">{} changes in the last two years. Each one is a trade on the next run.</p></div><div class="table-wrap"><table class="table"><thead><tr><th>Date</th><th>Turned</th><th class="num">{}</th><th class="num">Average</th><th class="num">Lasted</th></tr></thead><tbody>{rows}</tbody></table></div>"##,
        xs.len(),
        esc(&m.signal)
    ))
}

fn holdings(app: &App) -> Result<String> {
    let client = app.client()?;
    let a = client.account()?;
    let equity = num(&a["equity"]);
    let pos = client.positions()?;
    let mut s = String::from(r##"<div class="holdings">"##);
    let row = |sym: &str, value: f64, sub: String| {
        let w = if equity > 0.0 { value / equity * 100.0 } else { 0.0 };
        format!(r##"<div class="hold"><div class="hold-top"><span class="sym">{}</span><span class="num">{}</span></div><div class="bar"><span style="width:{:.1}%"></span></div><div class="hold-sub"><span>{sub}</span><span>{w:.0}%</span></div></div>"##, esc(sym), money0(value), w.clamp(0.0, 100.0))
    };
    for p in &pos {
        let pl = num(&p["unrealized_plpc"]) * 100.0;
        s += &row(p["symbol"].as_str().unwrap_or("?"), num(&p["market_value"]), format!(r##"<span class="{}">{}</span> unrealized"##, tone(pl), pct(pl)));
    }
    s += &row("Cash", num(&a["cash"]), "earning interest".into());
    Ok(s + "</div>")
}

fn positions(app: &App) -> Result<String> {
    let client = app.client()?;
    let equity = num(&client.account()?["equity"]);
    let pos = client.positions()?;
    if pos.is_empty() {
        return Ok(empty("No positions", "The account is all cash right now."));
    }
    let book = manager::load_book(&client).ok();
    let today = Utc::now().with_timezone(&ET).date_naive();
    let mut rows = String::new();
    for p in &pos {
        let sym = p["symbol"].as_str().unwrap_or("?");
        let (pl, plpc, day) = (num(&p["unrealized_pl"]), num(&p["unrealized_plpc"]) * 100.0, num(&p["change_today"]) * 100.0);
        let lt = book.as_ref().and_then(|b| b.days_to_long_term(sym, today)).map(|d| if d == 0 { "now".into() } else { format!("{d}d") }).unwrap_or_else(|| "—".into());
        rows += &format!(
            r##"<tr><td><span class="primary">{}</span><div class="secondary">{}</div></td><td class="num">{}</td><td class="num">{}</td><td class="num">{}</td><td class="num">{}</td><td class="num {}">{}<div class="secondary">{}</div></td><td class="num {}">{}</td><td class="num">{:.0}%</td><td class="num">{lt}</td></tr>"##,
            esc(sym),
            esc(p["asset_class"].as_str().unwrap_or("")).replace('_', " "),
            qty(num(&p["qty"])),
            money(num(&p["avg_entry_price"])),
            money(num(&p["current_price"])),
            money(num(&p["market_value"])),
            tone(pl),
            smoney(pl),
            pct(plpc),
            tone(day),
            pct(day),
            if equity > 0.0 { num(&p["market_value"]) / equity * 100.0 } else { 0.0 },
        );
    }
    Ok(format!(
        r##"<div class="table-wrap"><table class="table"><thead><tr><th>Symbol</th><th class="num">Qty</th><th class="num">Avg cost</th><th class="num">Price</th><th class="num">Value</th><th class="num">Unrealized</th><th class="num">Today</th><th class="num">Weight</th><th class="num">Long-term in</th></tr></thead><tbody>{rows}</tbody></table></div>"##
    ))
}

fn orders(app: &App) -> Result<String> {
    let os = app.client()?.all_open_orders()?;
    if os.is_empty() {
        return Ok(empty("No open orders", "Orders the manager places show here until they fill."));
    }
    let mut rows = String::new();
    for o in &os {
        let side = o["side"].as_str().unwrap_or("?");
        let amount = if o["qty"].is_null() { money(num(&o["notional"])) } else { qty(num(&o["qty"])) };
        let submitted = o["submitted_at"].as_str().and_then(|s| s.parse::<DateTime<Utc>>().ok()).map(et_time).unwrap_or_default();
        rows += &format!(
            r##"<tr><td class="primary">{}</td><td><span class="badge {}">{}</span></td><td class="num">{amount}</td><td>{}</td><td>{}</td><td class="faint">{submitted}</td></tr>"##,
            esc(o["symbol"].as_str().unwrap_or("?")),
            if side == "buy" { "badge-green" } else { "badge-red" },
            esc(side),
            esc(o["type"].as_str().unwrap_or("")),
            esc(o["status"].as_str().unwrap_or("")).replace('_', " "),
        );
    }
    Ok(format!(r##"<div class="table-wrap"><table class="table"><thead><tr><th>Symbol</th><th>Side</th><th class="num">Amount</th><th>Type</th><th>Status</th><th>Submitted</th></tr></thead><tbody>{rows}</tbody></table></div>"##))
}

fn lots(app: &App) -> Result<String> {
    let client = app.client()?;
    let book = manager::load_book(&client)?;
    let prices: HashMap<String, f64> = client.positions()?.iter().map(|p| (norm(p["symbol"].as_str().unwrap_or("")), num(&p["current_price"]))).collect();
    let today = Utc::now().with_timezone(&ET).date_naive();
    let mut rows = String::new();
    for (sym, lots) in &book.open {
        for l in lots {
            let price = prices.get(sym).copied();
            let gain = price.map(|p| (p - l.price) * l.qty);
            let lt = l.opened + Duration::days(LONG_TERM_DAYS + 1);
            rows += &format!(
                r##"<tr><td class="primary">{}</td><td>{}</td><td class="num">{}</td><td class="num">{}</td><td class="num {}">{}</td><td>{}</td></tr>"##,
                esc(sym),
                l.opened.format("%b %-d, %Y"),
                qty(l.qty),
                money(l.price),
                gain.map(tone).unwrap_or(""),
                gain.map(smoney).unwrap_or_else(|| "—".into()),
                if lt <= today { r##"<span class="badge badge-green">Long-term</span>"##.to_string() } else { format!(r##"<span class="badge">Short-term</span> <span class="faint">until {}</span>"##, lt.format("%b %-d, %Y")) },
            );
        }
    }
    if rows.is_empty() {
        return Ok(empty("No open lots", "Each purchase becomes a tax lot here until it's sold."));
    }
    Ok(format!(r##"<div class="table-wrap"><table class="table"><thead><tr><th>Symbol</th><th>Bought</th><th class="num">Qty</th><th class="num">Cost</th><th class="num">Unrealized</th><th>Holding period</th></tr></thead><tbody>{rows}</tbody></table></div>"##))
}

fn taxes(app: &App, year: i32) -> Result<String> {
    let m = &app.manager();
    let book = manager::load_book(&app.client()?)?;
    let t = book.year(year);
    let est = t.estimate(m.short_term_rate, m.long_term_rate);
    let tile = |label: &str, v: f64, sub: &str| format!(r##"<div class="stat card"><div class="stat-label">{label}</div><div class="stat-value {}">{}</div><div class="stat-sub">{sub}</div></div>"##, tone(v), smoney(v));
    let mut s = String::from(r##"<div class="stats">"##);
    s += &tile("Short-term gains", t.short_term, "held a year or less");
    s += &tile("Long-term gains", t.long_term, "held over a year");
    s += &tile("Interest & dividends", t.income, "taxed as income");
    s += &format!(r##"<div class="stat card"><div class="stat-label">Estimated tax</div><div class="stat-value">{}</div><div class="stat-sub">federal estimate</div></div></div>"##, money(est));
    let mut rows = String::new();
    for r in book.realized.iter().filter(|r| r.closed.year() == year).rev() {
        rows += &format!(
            r##"<tr><td>{}</td><td class="primary">{}</td><td>{}</td><td class="num">{}d</td><td>{}</td><td class="num {}">{}</td></tr>"##,
            r.closed.format("%b %-d"),
            esc(&r.symbol),
            r.opened.format("%b %-d, %Y"),
            (r.closed - r.opened).num_days(),
            if r.long_term() { r##"<span class="badge badge-green">Long</span>"## } else { r##"<span class="badge">Short</span>"## },
            tone(r.gain),
            smoney(r.gain),
        );
    }
    let table = if rows.is_empty() {
        empty("No sales this year", "Gains and losses show here when a position is sold.")
    } else {
        format!(r##"<div class="table-wrap"><table class="table"><thead><tr><th>Sold</th><th>Symbol</th><th>Bought</th><th class="num">Held</th><th>Term</th><th class="num">Gain</th></tr></thead><tbody>{rows}</tbody></table></div>"##)
    };
    Ok(s + &card(&format!("Realized in {year}"), None, &table))
}

fn activity(app: &App, n: usize, filter: &str) -> Result<String> {
    let kinds: &[&str] = FILTERS.iter().find(|(k, _, _)| *k == filter).map(|(_, _, ks)| *ks).unwrap_or(&[]);
    let rows = app.store()?.recent_notifications(if kinds.is_empty() { n } else { n * 4 })?;
    let mut s = String::from(r##"<ul class="events">"##);
    let mut shown = 0;
    for (_, ts, kind, title, body, priority) in rows {
        if !kinds.is_empty() && !kinds.contains(&kind.as_str()) {
            continue;
        }
        if shown == n {
            break;
        }
        shown += 1;
        let first = body.lines().next().unwrap_or("");
        let more = body.lines().count() > 1;
        let detail = if more { format!(r##"<details><summary>{}</summary><pre>{}</pre></details>"##, esc(first), esc(&body)) } else { format!(r##"<div class="event-text">{}</div>"##, esc(first)) };
        s += &format!(
            r##"<li class="event k-{k}{hot}"><span class="event-icon">{ic}</span><div class="event-body"><div class="event-title">{t}<span class="event-time" title="{when}">{ago}</span></div>{detail}</div></li>"##,
            k = esc(&kind),
            hot = if priority >= 5 { " hot" } else { "" },
            ic = icon(kind_icon(&kind)),
            t = esc(&title),
            when = DateTime::from_timestamp(ts, 0).map(et_time).unwrap_or_default(),
            ago = ago(ts),
        );
    }
    if shown == 0 {
        return Ok(empty("Nothing yet", "Orders, fills, trend changes and problems show up here."));
    }
    Ok(s + "</ul>")
}

fn lastrun(app: &App) -> String {
    let r = lock(&app.last).clone();
    let Some(at) = r.at else { return empty("No runs yet", "The first scheduled run happens at the set time, or press Run now.") };
    format!(
        r##"<div class="card-body run-meta">{} <span>{}</span><span class="faint">{} · {}</span></div><pre class="log">{}</pre>"##,
        if r.ok { r##"<span class="badge badge-green">OK</span>"## } else { r##"<span class="badge badge-red">Failed</span>"## },
        esc(&r.kind),
        et_time(at),
        ago(at.timestamp()),
        esc(&r.output)
    )
}

fn valid_report(name: &str) -> bool {
    name.ends_with(".txt") && !name.starts_with('.') && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')) && !name.contains("..")
}

fn read_report(name: &str) -> Option<String> {
    valid_report(name).then(|| std::fs::read_to_string(format!("reports/{name}")).ok()).flatten()
}

fn reports() -> String {
    let mut names: Vec<String> = std::fs::read_dir("reports")
        .map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| valid_report(n)).collect())
        .unwrap_or_default();
    if names.is_empty() {
        return empty("No reports yet", "Each manager run saves a summary here.");
    }
    names.sort();
    names.reverse();
    let items: String = names
        .iter()
        .take(60)
        .map(|n| {
            let label = NaiveDate::parse_from_str(&n[..10.min(n.len())], "%Y-%m-%d").map(|d| d.format("%a, %b %-d %Y").to_string()).unwrap_or_else(|_| n.clone());
            let time = n.get(11..15).map(|t| format!("{}:{} UTC", &t[..2], &t[2..])).unwrap_or_default();
            format!(r##"<li><a href="/runs?report={}">{}<span>{label}</span><span class="faint">{time}</span></a></li>"##, esc(n), icon("file"))
        })
        .collect();
    format!(r##"<ul class="files">{items}</ul>"##)
}

// ---- projections -------------------------------------------------------------------

type ProjCache = Option<(std::time::Instant, u64, Arc<Projection>)>;
static HISTORY: Mutex<Option<(std::time::Instant, Arc<History>)>> = Mutex::new(None);
static PROJ: Mutex<ProjCache> = Mutex::new(None);

/// Today's seed (so the overview and the page agree all day) unless asked for a fresh run.
fn day_seed() -> u64 {
    let d = Utc::now().with_timezone(&ET).date_naive();
    (d.year() as u64) * 10_000 + d.month() as u64 * 100 + d.day() as u64
}

fn projection(app: &App, seed: u64) -> Result<Arc<Projection>> {
    let fresh = |t: &std::time::Instant| t.elapsed() < std::time::Duration::from_secs(3600);
    if let Some((t, s, p)) = lock(&PROJ).as_ref()
        && *s == seed
        && fresh(t)
    {
        return Ok(p.clone());
    }
    let (hist, start) = sim_inputs(app)?;
    let p = Arc::new(sim::project(&hist, &app.manager(), &app.projection(), start, &[126, 252], seed)?);
    *lock(&PROJ) = Some((std::time::Instant::now(), seed, p.clone()));
    Ok(p)
}

/// Price history (downloaded at most hourly) and the starting amount (the account's equity).
fn sim_inputs(app: &App) -> Result<(Arc<History>, f64)> {
    let client = app.client()?;
    let cached = match lock(&HISTORY).as_ref() {
        Some((t, h)) if t.elapsed() < std::time::Duration::from_secs(3600) => Some(h.clone()),
        _ => None,
    };
    let hist = match cached {
        Some(h) => h,
        None => {
            let h = Arc::new(sim::load(&client, &app.settings.manager, &app.settings.projection)?);
            *lock(&HISTORY) = Some((std::time::Instant::now(), h.clone()));
            h
        }
    };
    let equity = num(&client.account()?["equity"]);
    Ok((hist, if equity > 0.0 { equity } else { 10_000.0 }))
}

static COMPARE: Mutex<Option<(std::time::Instant, Arc<Comparison>)>> = Mutex::new(None);

/// Today's variant comparison (cached for an hour). Also used by the daily advice check.
pub fn comparison(app: &App) -> Result<Arc<Comparison>> {
    if let Some((t, c)) = lock(&COMPARE).as_ref()
        && t.elapsed() < std::time::Duration::from_secs(3600)
    {
        return Ok(c.clone());
    }
    let (hist, start) = sim_inputs(app)?;
    let (m, p) = (&app.manager(), &app.projection());
    let c = Arc::new(sim::compare(&hist, m, p, &Variant::standard(m, p), start, &[126, 252], day_seed())?);
    *lock(&COMPARE) = Some((std::time::Instant::now(), c.clone()));
    Ok(c)
}

/// Drop cached simulations (after the leverage changes).
pub fn clear_sim_cache() {
    *lock(&COMPARE) = None;
    *lock(&PROJ) = None;
}

/// One line for alerts and the dashboard.
pub fn advice_text(a: &sim::Advice, p: &sim::ProjectionConfig) -> String {
    let lim = a.limit * 100.0;
    let cap = p.leverage;
    match a.leverage.map(|l| l.min(cap)) {
        Some(l) if (l - a.active).abs() < 1e-9 => format!("{l:.0}x keeps a 1-in-10 bad year within {lim:.0}%."),
        Some(l) if !p.auto_leverage => format!("The simulations suggest {l:.0}x instead of {:.0}x to keep a 1-in-10 bad year within {lim:.0}% (automatic switching is off).", a.active),
        Some(l) if l < a.active => format!("{:.0}x no longer keeps a 1-in-10 bad year within {lim:.0}%: the bot steps down to {l:.0}x before the next daily run.", a.active),
        Some(l) => format!(
            "{l:.0}x is back within {lim:.0}%: the bot steps up after the advice holds for {} daily checks in a row.",
            p.confirm_days
        ),
        None => format!("No leverage keeps a 1-in-10 bad year within {lim:.0}%: the bot steps down to 1x."),
    }
}

fn compare_panel(app: &App, days: usize) -> Result<String> {
    let c = comparison(app)?;
    let hi = c.horizons.iter().position(|&d| d == days).unwrap_or(0);
    let seg: String = [(126, "6 months"), (252, "1 year")]
        .iter()
        .map(|(d, label)| format!(r##"<button class="{}" hx-get="/p/compare?h={d}" hx-target="closest .card">{label}</button>"##, if *d == days { "on" } else { "" }))
        .collect();
    let cell = |x: sim::Spread| {
        format!(
            r##"<td class="num {}" title="lowest run {:+.1}%, highest {:+.1}%">{:+.0}%</td>"##,
            tone(x.mean),
            x.lo * 100.0,
            x.hi * 100.0,
            x.mean * 100.0
        )
    };
    let pc = |x: sim::Spread| format!(r##"<td class="num">{:.0}%</td>"##, x.mean * 100.0);
    let mut rows = String::new();
    for (i, r) in c.rows.iter().enumerate() {
        let o = &r.outcomes[hi];
        let tag = if i == 0 { r#" <span class="badge badge-blue">current</span>"# } else { "" };
        rows += &format!(
            r##"<tr{}><td>{}{tag}</td>{}{}{}{}{}{}</tr>"##,
            if i == 0 { r#" class="hl""# } else { "" },
            esc(&r.variant.name),
            cell(o.bad),
            cell(o.median),
            cell(o.good),
            pc(o.p_loss),
            pc(o.p_beat_spy),
            pc(o.p_drop20),
        );
    }
    let a = &c.advice;
    let pc = app.settings.projection.clone();
    let ok = a.leverage.is_some_and(|l| (l.min(pc.leverage) - a.active).abs() < 1e-9);
    Ok(format!(
        r##"<div class="card-head"><h2>Compare variants</h2><div class="segmented seg-sm">{seg}</div></div>
<div class="table-wrap"><table class="table"><thead><tr><th>Variant</th><th class="num">Bad (1 in 10)</th><th class="num">Typical</th><th class="num">Good (1 in 10)</th><th class="num">Loss</th><th class="num">Beats SPY</th><th class="num">Falls 20%+</th></tr></thead><tbody>{rows}</tbody></table></div>
<div class="card-body"><div class="alert {cls}">{ic}<div><b>Risk check:</b> {txt} <span class="faint">{mode}</span></div></div></div>
<div class="card-foot foot-note"><span class="faint">{runs} independent runs × {paths} paths each, every variant on the same random history · hover a number for its lowest and highest run</span></div>"##,
        cls = if ok { "alert-ok" } else { "alert-warn" },
        ic = icon(if ok { "check" } else { "alert" }),
        txt = esc(&advice_text(a, &pc)),
        mode = if pc.auto_leverage {
            format!("Automatic: checked before each daily run; never above {:.0}x.", pc.leverage)
        } else {
            "Advice only: automatic switching is off.".to_string()
        },
        runs = c.runs,
        paths = grouped(c.paths as f64, 0),
    ))
}

fn rel(v: f64, start: f64) -> f64 {
    (v / start - 1.0) * 100.0
}

fn outlook(app: &App) -> Result<String> {
    let p = projection(app, day_seed())?;
    let Some(h) = p.horizons.iter().find(|h| h.days == 252) else { return Ok(String::new()) };
    let (lo, mid, hi) = (rel(h.p[1], p.start), rel(h.p[3], p.start), rel(h.p[5], p.start));
    // Where the median sits on a bar spanning the 10th to 90th percentile.
    let span = (hi - lo).max(1e-9);
    let zero = ((0.0 - lo) / span * 100.0).clamp(0.0, 100.0);
    let mpos = ((mid - lo) / span * 100.0).clamp(0.0, 100.0);
    Ok(format!(
        r##"<div class="card-body outlook">
<div class="regime-fig"><span class="big {t}">{mid:+.0}%</span><span class="faint">typical result of {paths} simulated years</span></div>
<div class="range"><span class="range-zero" style="left:{zero:.1}%"></span><span class="range-mid" style="left:{mpos:.1}%"></span></div>
<div class="gauge-scale"><span>{lo:+.0}%</span><span>8 in 10 land here</span><span>{hi:+.0}%</span></div>
<div class="mini-rows"><div class="mini-row"><span>Chance of a loss</span><b>{loss:.0}%</b></div><div class="mini-row"><span>Beats SPY</span><b>{beat:.0}%</b></div></div>
</div>"##,
        t = tone(mid),
        paths = grouped(p.paths as f64, 0),
        loss = h.p_loss * 100.0,
        beat = h.p_beat_spy * 100.0,
    ))
}

fn projection_panel(app: &App, days: usize, seed: u64) -> Result<String> {
    let p = projection(app, seed)?;
    let Some(h) = p.horizons.iter().find(|x| x.days == days) else { return Ok(empty("No result", "Try again.")) };
    let seg: String = [(126, "6 months"), (252, "1 year")]
        .iter()
        .map(|(d, label)| format!(r##"<button class="{}" hx-get="/p/projection?h={d}&seed={seed}" hx-target="closest .card">{label}</button>"##, if *d == days { "on" } else { "" }))
        .collect();
    let rerun = format!(r##"<button class="btn btn-sm" hx-get="/p/projection?h={days}&seed=new" hx-target="closest .card" hx-disabled-elt="this">{} Run again</button>"##, icon("refresh"));
    let start_state: String = p
        .start_up
        .iter()
        .map(|(sym, up)| format!(r##"<span class="chip">{} {}</span>"##, esc(sym), if *up { r#"<b class="up">up</b>"# } else { r#"<b class="down">down</b>"# }))
        .collect();
    let r = |v: f64| rel(v, p.start);
    let tile = |label: &str, value: String, cls: &str, sub: String| {
        format!(r##"<div class="stat"><div class="stat-label">{label}</div><div class="stat-value {cls}">{value}</div><div class="stat-sub">{sub}</div></div>"##)
    };
    let mut tiles = String::new();
    tiles += &tile("Typical", format!("{:+.0}%", r(h.p[3])), tone(r(h.p[3])), format!("{} · SPY {:+.0}%", money0(h.p[3]), r(h.spy[3])));
    tiles += &tile("Bad case (1 in 10)", format!("{:+.0}%", r(h.p[1])), tone(r(h.p[1])), format!("{} · SPY {:+.0}%", money0(h.p[1]), r(h.spy[1])));
    tiles += &tile("Good case (1 in 10)", format!("{:+.0}%", r(h.p[5])), tone(r(h.p[5])), format!("{} · SPY {:+.0}%", money0(h.p[5]), r(h.spy[5])));
    tiles += &tile("Chance of a loss", format!("{:.0}%", h.p_loss * 100.0), "", format!("beats SPY in {:.0}%", h.p_beat_spy * 100.0));
    tiles += &tile("Falls 20%+ on the way", format!("{:.0}%", h.p_drop20 * 100.0), "", format!("typical worst drop -{:.0}%", h.median_worst_drop * 100.0));
    let n = days.min(p.bands.len());
    let col = |k: usize| p.bands[..n].iter().map(|b| Some(r(b[k]))).collect::<Vec<_>>();
    let lines = [
        Line { name: "5–95%".into(), values: col(6), class: "s-band1", area: false, dashed: false, band: Some(col(0)) },
        Line { name: "25–75%".into(), values: col(4), class: "s-band2", area: false, dashed: false, band: Some(col(2)) },
        Line { name: "Typical".into(), values: col(3), class: "s-acct", area: false, dashed: false, band: None },
        Line { name: "SPY typical".into(), values: p.spy_median[..n].iter().map(|v| Some(r(*v))).collect(), class: "s-spy", area: false, dashed: true, band: None },
    ];
    let mut rows = String::new();
    for (k, label) in ["5th percentile", "10th", "25th", "Median", "75th", "90th", "95th percentile"].iter().enumerate() {
        rows += &format!(
            r##"<tr{}><td>{label}</td><td class="num">{}</td><td class="num {}">{:+.1}%</td><td class="num">{}</td><td class="num {}">{:+.1}%</td></tr>"##,
            if k == 3 { r#" class="hl""# } else { "" },
            money0(h.p[k]),
            tone(r(h.p[k])),
            r(h.p[k]),
            money0(h.spy[k]),
            tone(r(h.spy[k])),
            r(h.spy[k]),
        );
    }
    Ok(format!(
        r##"<div class="card-head"><h2>Simulated futures</h2><div class="segmented seg-sm">{seg}</div>{rerun}</div>
<div class="card-body proj-meta"><span class="faint">Starting today from {start} with trends</span>{start_state}<span class="faint">· in the fund {inv:.0}% of days on average</span></div>
<div class="stats stats-flat">{tiles}</div>
<div class="card-body chart-body">{legend}{chart}</div>
<div class="table-wrap"><table class="table"><thead><tr><th>Outcome</th><th class="num">Strategy</th><th class="num"></th><th class="num">Buy &amp; hold SPY</th><th class="num"></th></tr></thead><tbody>{rows}</tbody></table></div>
<div class="card-foot foot-note"><span class="faint">{paths} paths · {days} trading days · sampled from {sd} days since {from} · run {seed}</span></div>"##,
        start = money0(p.start),
        inv = h.invested * 100.0,
        legend = legend(&lines),
        chart = chart(&p.dates[..n], &lines, Unit::Pct, 800, 300),
        paths = grouped(p.paths as f64, 0),
        sd = grouped(p.sample_days as f64, 0),
        from = p.sample_from.format("%b %Y"),
    ))
}

fn sim_text(app: &App) -> String {
    let pc = &app.settings.projection;
    let m = &app.manager();
    format!(
        r##"<div class="card-body prose"><p>Each simulated future strings together random <b>{block}-day stretches of real history</b>, so streaks, calm spells and crashes stay intact, and stocks and crypto move together as they really did. Every path starts from today's real prices, so it starts in today's trend, and then follows the same rule as the manager day by day.</p>
<ul><li><b>The fund:</b> {lev:.0}× {sig}'s daily move, minus the cost of borrowing the leverage at {cash:.1}% a year and a {fee:.2}% fee.</li>
<li><b>Cash</b> earns {cash:.1}% a year. Each switch in or out costs {cost:.2}%.</li>
<li><b>Crypto</b> ({ca:.0}%) follows its own {csma}-day trend and is rebalanced every {reb} trading days.</li>
<li><b>History:</b> stocks are drawn from every trading day since {hs}. Crypto's history is shorter (late 2020 on): where a day has both, they move together; earlier stock days get crypto days from a separate draw.</li>
<li><b>Compare variants</b> runs each alternative {runs} times on the same random history, so the gaps come from the rules, not luck. The risk check names the highest leverage whose 1-in-10 bad year loses at most {lim:.0}% (<code>risk_limit</code>).</li>
<li><b>Left out:</b> taxes, tax-loss swaps, and any future unlike the sampled years.</li>
<li>Buy-and-hold SPY runs on the same random stretches, so the comparison is fair.</li></ul>
<p class="faint">Run it from the command line with <code>daytrader project</code>; settings are under <code>[projection]</code> in settings.toml.</p></div>"##,
        block = pc.block,
        lev = pc.leverage,
        sig = esc(&m.signal),
        cash = pc.cash_rate * 100.0,
        fee = pc.fund_fee * 100.0,
        cost = pc.switch_cost * 100.0,
        ca = if m.crypto.enabled { m.crypto.allocation * 100.0 } else { 0.0 },
        csma = m.crypto.sma,
        reb = pc.rebalance_days,
        hs = esc(&pc.history_start[..4.min(pc.history_start.len())]),
        runs = pc.runs,
        lim = pc.risk_limit * 100.0,
    )
}

// ---- ticker --------------------------------------------------------------------------

fn ticker(app: &App) -> Result<String> {
    let client = app.client()?;
    let mut syms: Vec<String> = app.cfg().ticker.clone();
    // Add whatever the account holds (stocks; crypto pairs are listed as BTC/USD already).
    if let Ok(pos) = client.positions() {
        for p in pos {
            let sym = p["symbol"].as_str().unwrap_or("").to_string();
            if p["asset_class"].as_str() == Some("us_equity") && !sym.is_empty() && !syms.contains(&sym) {
                syms.push(sym);
            }
        }
    }
    let (crypto, stocks): (Vec<String>, Vec<String>) = syms.iter().cloned().partition(|s| s.contains('/'));
    let mut quotes = client.stock_snapshots(&stocks)?;
    quotes.extend(client.crypto_snapshots(&crypto).unwrap_or_default());
    let mut items = String::new();
    for s in &syms {
        let Some((last, prev)) = quotes.get(s) else { continue };
        let ch = (last / prev - 1.0) * 100.0;
        let price = if *last >= 1000.0 { grouped(*last, 0) } else { format!("{last:.2}") };
        items += &format!(
            r##"<span class="tk"><b>{}</b><span>{price}</span><span class="{}">{} {:.2}%</span></span>"##,
            esc(s.trim_end_matches("/USD")),
            tone(ch),
            if ch > 0.0 { "▲" } else if ch < 0.0 { "▼" } else { "•" },
            ch.abs()
        );
    }
    if items.is_empty() {
        return Ok(String::new());
    }
    let n = quotes.len().max(1);
    // Two copies side by side so the loop is seamless; the second is hidden from screen readers.
    Ok(format!(r##"<div class="ticker-track" style="--dur:{}s"><div class="ticker-set">{items}</div><div class="ticker-set" aria-hidden="true">{items}</div></div>"##, n * 5))
}

// ---- charts --------------------------------------------------------------------------

pub struct Line {
    pub name: String,
    pub values: Vec<Option<f64>>,
    pub class: &'static str,
    pub area: bool,
    pub dashed: bool,
    /// A shaded band from these values up to `values` (drawn without a line).
    pub band: Option<Vec<Option<f64>>>,
}

#[derive(Clone, Copy)]
pub enum Unit {
    Pct,
    Usd,
}

fn legend(lines: &[Line]) -> String {
    let items: String = lines.iter().map(|l| format!(r##"<span class="lg {}{}">{}</span>"##, l.class, if l.dashed { " dashed" } else { "" }, esc(&l.name))).collect();
    format!(r##"<div class="legend">{items}</div>"##)
}

/// An SVG line chart. The data rides along in `data-chart` for the hover crosshair (app.js).
/// A round step (1, 2, 2.5 or 5 times a power of ten) at least `raw`.
fn nice_step(raw: f64) -> f64 {
    if raw <= 0.0 || !raw.is_finite() {
        return 1.0;
    }
    let mag = 10f64.powf(raw.log10().floor());
    [1.0, 2.0, 2.5, 5.0, 10.0].iter().map(|m| m * mag).find(|s| *s >= raw).unwrap_or(10.0 * mag)
}

/// `width` is the drawing's own width: smaller for half-width cards, so labels stay readable.
pub fn chart(dates: &[NaiveDate], lines: &[Line], unit: Unit, width: u32, height: u32) -> String {
    let n = dates.len();
    let vals: Vec<f64> = lines.iter().flat_map(|l| l.values.iter().chain(l.band.iter().flatten()).flatten().copied()).collect();
    if n < 2 || vals.is_empty() {
        return empty("Not enough data", "Check back after a few more trading days.");
    }
    let (w, h) = (width as f64, height as f64);
    let (pl, pr, pt, pb) = (6.0, 58.0, 14.0, 28.0);
    let (mut lo, mut hi) = vals.iter().fold((f64::MAX, f64::MIN), |(a, b), v| (a.min(*v), b.max(*v)));
    if (hi - lo).abs() < 1e-9 {
        lo -= 1.0;
        hi += 1.0;
    }
    let pad = (hi - lo) * 0.08;
    lo -= pad;
    hi += pad;
    let x = |i: usize| pl + i as f64 * (w - pl - pr) / (n - 1) as f64;
    let y = |v: f64| pt + (hi - v) / (hi - lo) * (h - pt - pb);
    let step = nice_step((hi - lo) / 4.0);
    let decimals = if step >= 1.0 { 0 } else if step >= 0.1 { 1 } else { 2 };
    let label = |v: f64| {
        let v = if v.abs() < step * 1e-6 { 0.0 } else { v };
        match unit {
            Unit::Pct => format!("{v:+.*}%", decimals),
            Unit::Usd if v.abs() >= 1000.0 => money0(v),
            Unit::Usd => format!("{v:.*}", decimals.max(2)),
        }
    };
    let mut s = format!(r##"<svg class="chart-svg" viewBox="0 0 {w} {h}" role="img" aria-label="Chart">"##);
    let mut v = (lo / step).ceil() * step;
    while v <= hi + step * 1e-9 {
        let yy = y(v);
        s += &format!(r##"<line class="grid" x1="{pl}" x2="{:.1}" y1="{yy:.1}" y2="{yy:.1}"/><text class="axis" x="{:.1}" y="{:.1}">{}</text>"##, w - pr, w - pr + 8.0, yy + 4.0, esc(&label(v)));
        v += step;
    }
    if matches!(unit, Unit::Pct) && lo < 0.0 && hi > 0.0 {
        s += &format!(r##"<line class="zero" x1="{pl}" x2="{:.1}" y1="{:.1}" y2="{:.1}"/>"##, w - pr, y(0.0), y(0.0));
    }
    let span = (dates[n - 1] - dates[0]).num_days();
    let fmt = if span > 400 { "%b %Y" } else { "%b %-d" };
    let mut ticks = vec![0, n / 3, 2 * n / 3, n - 1];
    ticks.dedup();
    if n < 6 {
        ticks = vec![0, n - 1];
    }
    let last_tick = ticks.len() - 1;
    for (k, i) in ticks.into_iter().enumerate() {
        let anchor = if k == 0 {
            "start"
        } else if k == last_tick {
            "end"
        } else {
            "middle"
        };
        s += &format!(r##"<text class="axis" x="{:.1}" y="{:.1}" text-anchor="{anchor}">{}</text>"##, x(i), h - 8.0, dates[i].format(fmt));
    }
    for l in lines.iter().filter(|l| l.band.is_some()) {
        let lo = l.band.as_deref().unwrap_or_default();
        let pts: Vec<usize> = (0..n).filter(|&i| l.values[i].is_some() && lo.get(i).copied().flatten().is_some()).collect();
        if pts.len() > 1 {
            let mut d = String::new();
            for (k, &i) in pts.iter().enumerate() {
                d += &format!("{}{:.1} {:.1}", if k == 0 { "M" } else { "L" }, x(i), y(l.values[i].unwrap_or(0.0)));
            }
            for &i in pts.iter().rev() {
                d += &format!("L{:.1} {:.1}", x(i), y(lo[i].unwrap_or(0.0)));
            }
            s += &format!(r##"<path class="band {}" d="{d}Z"/>"##, l.class);
        }
    }
    for l in lines.iter().filter(|l| l.band.is_none()) {
        let mut d = String::new();
        let mut pen = false;
        let (mut first, mut last) = (None, None);
        for (i, v) in l.values.iter().enumerate() {
            match v {
                Some(v) => {
                    d += &format!("{}{:.1} {:.1}", if pen { "L" } else { "M" }, x(i), y(*v));
                    pen = true;
                    first.get_or_insert(i);
                    last = Some(i);
                }
                None => pen = false,
            }
        }
        if l.area
            && let (Some(a), Some(b)) = (first, last)
        {
            s += &format!(r##"<path class="area {}" d="{d}L{:.1} {:.1}L{:.1} {:.1}Z"/>"##, l.class, x(b), h - pb, x(a), h - pb);
        }
        s += &format!(r##"<path class="line {}{}" d="{d}"/>"##, l.class, if l.dashed { " dashed" } else { "" });
    }
    s += &format!(r##"<line class="xh" x1="0" x2="0" y1="{pt}" y2="{:.1}" visibility="hidden"/>"##, h - pb);
    for l in lines {
        // Bands get an (invisible) placeholder so dots and series stay index-aligned.
        let hidden = if l.band.is_some() { " band-dot" } else { "" };
        s += &format!(r##"<circle class="xh-dot {}{hidden}" r="4" visibility="hidden"/>"##, l.class);
    }
    s += "</svg>";
    let data = json!({
        "d": dates.iter().map(|d| d.format("%a, %b %-d %Y").to_string()).collect::<Vec<_>>(),
        "s": lines.iter().map(|l| json!({ "n": l.name, "c": l.class, "v": l.values, "lo": l.band })).collect::<Vec<_>>(),
        "u": match unit { Unit::Pct => "pct", Unit::Usd => "usd" },
        "g": { "w": w, "x0": pl, "x1": w - pr, "y0": pt, "y1": h - pb, "lo": lo, "hi": hi },
    });
    format!(r##"<div class="chart" data-chart="{}">{s}<div class="tip" hidden></div></div>"##, esc(&data.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_money_and_numbers() {
        assert_eq!(money(1234567.891), "$1,234,567.89");
        assert_eq!(money(-12.5), "-$12.50");
        assert_eq!(money(0.0), "$0.00");
        assert_eq!(money0(999.6), "$1,000");
        assert_eq!(smoney(3.0), "+$3.00");
        assert_eq!(smoney(-0.001), "$0.00");
        assert_eq!(pct(1.234), "+1.23%");
        assert_eq!(qty(3.0), "3");
        assert_eq!(qty(0.012300), "0.0123");
        assert_eq!(esc(r##"<a href="x">'&'</a>"##), "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;");
    }

    #[test]
    fn moving_average_and_regime() {
        let v = [1.0, 2.0, 3.0, 4.0, 5.0];
        assert_eq!(sma(&v, 3), vec![None, None, Some(2.0), Some(3.0), Some(4.0)]);
        let r = regime(&v, 3).unwrap();
        assert!(r.up && r.days == 3 && r.avg == 4.0);
        // Falls below its average on the last two closes.
        let r = regime(&[10.0, 10.0, 10.0, 12.0, 8.0, 7.0], 3).unwrap();
        assert!(!r.up);
        assert_eq!(r.days, 2);
        assert!(regime(&[1.0], 3).is_none());
    }

    #[test]
    fn finds_trend_crossings() {
        let v = [10.0, 10.0, 10.0, 12.0, 8.0, 7.0, 11.0, 12.0];
        assert_eq!(crossings(&v, 3), vec![(3, true), (4, false), (6, true)]);
    }

    #[test]
    fn aligns_benchmark_to_account_dates() {
        let d = |m, day| NaiveDate::from_ymd_opt(2026, m, day).unwrap();
        let dates = [d(1, 2), d(1, 3), d(1, 6)];
        let closes = [(d(1, 1), 100.0), (d(1, 2), 100.0), (d(1, 5), 110.0)];
        let a = align(&dates, &closes);
        assert_eq!(a, vec![Some(1.0), Some(1.0), Some(1.1)]);
        assert_eq!(max_drawdown(&[1.0, 1.2, 0.9, 1.0]).0, 0.25);
    }

    #[test]
    fn chart_renders_lines_and_data() {
        let dates: Vec<NaiveDate> = (1..=5).map(|i| NaiveDate::from_ymd_opt(2026, 3, i).unwrap()).collect();
        let lines = [
            Line { name: "Account".into(), values: vec![Some(0.0), Some(1.0), None, Some(2.0), Some(1.5)], class: "s-acct", area: true, dashed: false, band: None },
            Line { name: "SPY".into(), values: vec![Some(0.0); 5], class: "s-spy", area: false, dashed: true, band: None },
        ];
        let c = chart(&dates, &lines, Unit::Pct, 800, 240);
        assert!(c.contains("<svg") && c.contains("data-chart=") && c.contains("class=\"area s-acct\""));
        assert_eq!(c.matches("<path class=\"line").count(), 2);
        assert!(c.contains("&quot;v&quot;:[0.0,1.0,null,2.0,1.5]"), "gaps survive as null");
        assert!(chart(&dates[..1], &lines, Unit::Pct, 800, 240).contains("Not enough data"));
    }

    #[test]
    fn axis_steps_are_round() {
        assert_eq!(nice_step(37.0), 50.0);
        assert_eq!(nice_step(0.07), 0.1);
        assert_eq!(nice_step(2.1), 2.5);
        assert_eq!(nice_step(1.0), 1.0);
    }

    #[test]
    fn report_names_cannot_escape_the_folder() {
        assert!(valid_report("2026-12-13_2052.txt"));
        assert!(!valid_report("../.env"));
        assert!(!valid_report("..txt"));
        assert!(!valid_report("a/b.txt"));
        assert!(!valid_report(".hidden.txt"));
    }
}
