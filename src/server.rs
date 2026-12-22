//! Always-on mode for a server: `daytrader serve` runs the daily manager on a schedule,
//! watches for fills, records (and with the `push` feature, pushes) alerts, optionally runs
//! the paper day trader, and serves the dashboard (pages in ui.rs).
//!
//! Security: with `DASHBOARD_PASSWORD` set, every page needs a login (session cookie:
//! HttpOnly, SameSite=Strict, Secure behind https). Listening beyond localhost without a
//! password is refused. Actions are POSTs that must carry htmx's `HX-Request` header,
//! which a cross-site request can't add, and Host is checked against `public_url`.
//! Put it behind a TLS reverse proxy (deploy/ has a Caddy setup) on a real server.

use std::collections::{HashMap, VecDeque};
use std::io::Read as _;
use std::sync::{Arc, Mutex};
use std::time::{Duration as StdDuration, Instant};

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{error, info, warn};

use crate::broker::alpaca::AlpacaClient;
use crate::config::Settings;
use crate::manager::{self, num, ManagerConfig};
use crate::sim;
use crate::models::ET;
use crate::notify::{self, Kind};
use crate::store::Store;
use crate::ui;

const HTMX: &str = include_str!("../web/htmx.min.js");
const APP_JS: &str = include_str!("../web/app.js");
const APP_CSS: &str = include_str!("../web/app.css");
const LOGO: &str = include_str!("../web/logo.svg");
pub const LAST_DAY_KEY: &str = "manage_last_day";
const LAST_RUN_KEY: &str = "manage_last_run";
const LAST_FILL_KEY: &str = "last_fill_time";
const SESSION_DAYS: i64 = 30;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Listen address. 127.0.0.1 behind a reverse proxy on the same machine; 0.0.0.0 in Docker.
    pub bind: String,
    pub port: u16,
    /// The dashboard's public address (https://trader.example.com): used for the Host check,
    /// Secure cookies, and the link in push notifications.
    pub public_url: String,
    /// Daily manager run, US/Eastern (every day: crypto trades on weekends too).
    pub manage_at: String,
    /// How often to check for new fills to alert on.
    pub fill_poll_secs: u64,
    /// Also run the paper day trader inside the service.
    pub day_trader: bool,
    /// Symbols in the scrolling ticker (crypto as BTC/USD). Holdings are added automatically.
    pub ticker: Vec<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self { bind: "127.0.0.1".into(), port: 8642, public_url: String::new(), manage_at: "16:25".into(), fill_poll_secs: 120, day_trader: false, ticker: default_ticker() }
    }
}

pub const ADVICE_KEY: &str = "risk_advice";

/// Before the daily run: re-run the variant simulations and, with `auto_leverage`, step the
/// manager's leverage (down at once, up after `confirm_days` checks in a row). Alerts when the
/// leverage or the advice changes. On any error the leverage stays as it is.
fn update_leverage(app: &App, store: &Store) {
    let c = match crate::ui::comparison(app) {
        Ok(c) => c,
        Err(e) => return warn!("simulation check failed, leverage unchanged: {e:#}"),
    };
    let p = &app.settings.projection;
    let advised = c.advice.leverage.map(|l| format!("{l:.0}")).unwrap_or_else(|| "none".into());
    let before = store.meta_get(ADVICE_KEY).ok().flatten();
    let _ = store.meta_set(ADVICE_KEY, &advised);
    if !p.auto_leverage {
        if before.is_some_and(|b| b != advised) {
            notify::send(Kind::Summary, "Risk check changed", &crate::ui::advice_text(&c.advice, p));
        }
        return;
    }
    let active = sim::active_leverage(store, p);
    let streak = store.meta_get(sim::STREAK_KEY).ok().flatten().and_then(|s| s.parse().ok()).unwrap_or(0);
    let (next, streak) = sim::next_leverage(active, c.advice.leverage, p.leverage, streak, p.confirm_days);
    let _ = store.meta_set(sim::STREAK_KEY, &streak.to_string());
    let _ = store.meta_set(sim::LEVERAGE_KEY, &next.to_string());
    if (next - active).abs() > 1e-9 {
        let (from, to) = (app.settings.manager.for_leverage(active), app.settings.manager.for_leverage(next));
        let msg = format!(
            "Risk check: switching from {active:.0}x ({}) to {next:.0}x ({}) to keep a 1-in-10 bad year within {:.0}%. If the trend is up, the switch trades at the next open.",
            from.funds.first().cloned().unwrap_or_default(),
            to.funds.first().cloned().unwrap_or_default(),
            p.risk_limit * 100.0
        );
        info!("{msg}");
        notify::send(Kind::Trend, &format!("Leverage {active:.0}x -> {next:.0}x"), &msg);
        crate::ui::clear_sim_cache();
    } else if streak > 0 {
        info!("risk check: {advised}x advised, now {active:.0}x ({streak}/{} checks toward stepping up)", p.confirm_days);
    }
}

fn default_ticker() -> Vec<String> {
    ["SPY", "QQQ", "DIA", "IWM", "UPRO", "SPXL", "TLT", "GLD", "NVDA", "AAPL", "MSFT", "BTC/USD", "ETH/USD"].map(String::from).to_vec()
}

#[derive(Default, Clone)]
pub struct RunRecord {
    pub at: Option<DateTime<Utc>>,
    pub kind: String,
    pub output: String,
    pub ok: bool,
}

pub struct App {
    pub settings: Settings,
    pub live: bool,
    pub at: NaiveTime,
    manage_lock: Mutex<()>,
    pub last: Mutex<RunRecord>,
    cache: Mutex<HashMap<String, (Instant, String)>>,
    sessions: Mutex<HashMap<String, DateTime<Utc>>>,
    failures: Mutex<VecDeque<Instant>>,
    pub started: DateTime<Utc>,
    pub password: Option<String>,
}

impl App {
    /// Projection settings with `leverage` set to what the manager trades now.
    pub fn projection(&self) -> sim::ProjectionConfig {
        let mut p = self.settings.projection.clone();
        if let Ok(store) = self.store() {
            p.leverage = sim::active_leverage(&store, &self.settings.projection);
        }
        p
    }

    /// The manager config for the current leverage level.
    pub fn manager(&self) -> ManagerConfig {
        self.settings.manager.for_leverage(self.projection().leverage)
    }

    pub fn client(&self) -> Result<AlpacaClient> {
        AlpacaClient::new(&self.settings.secrets.alpaca_key, &self.settings.secrets.alpaca_secret, self.live, &self.settings.data_feed)
    }
    pub fn store(&self) -> Result<Store> {
        Store::open(&self.settings.database)
    }
    pub fn cfg(&self) -> &ServerConfig {
        &self.settings.server
    }

    /// Cache a rendered fragment for `ttl` seconds (market data changes slowly).
    pub fn cached(&self, key: &str, ttl: u64, f: impl FnOnce() -> Result<String>) -> Result<String> {
        if let Some((t, v)) = lock(&self.cache).get(key)
            && t.elapsed() < StdDuration::from_secs(ttl)
        {
            return Ok(v.clone());
        }
        let v = f()?;
        lock(&self.cache).insert(key.to_string(), (Instant::now(), v.clone()));
        Ok(v)
    }

    pub fn run_manage(&self, kind: &str, dry_run: bool) -> (bool, String) {
        let _guard = lock(&self.manage_lock);
        let res = (|| -> Result<String> { manager::manage(&self.client()?, &self.store()?, &self.manager(), dry_run) })();
        let (ok, output) = match res {
            Ok(s) => (true, s),
            Err(e) => (false, format!("error: {e:#}")),
        };
        if !dry_run {
            let rec = RunRecord { at: Some(Utc::now()), kind: kind.into(), output: output.clone(), ok };
            if let Ok(store) = self.store() {
                let _ = store.meta_set(LAST_RUN_KEY, &json!({ "at": rec.at, "kind": rec.kind, "output": rec.output, "ok": ok }).to_string());
            }
            *lock(&self.last) = rec;
            lock(&self.cache).clear();
        }
        (ok, output)
    }

    /// When the next scheduled run happens.
    pub fn next_run(&self) -> Result<DateTime<Utc>> {
        let now = Utc::now().with_timezone(&ET);
        let last_day = self.store()?.meta_get(LAST_DAY_KEY)?.and_then(|s| s.parse::<NaiveDate>().ok());
        let day = if last_day != Some(now.date_naive()) { now.date_naive() } else { now.date_naive() + Duration::days(1) };
        Ok(day.and_time(self.at).and_local_timezone(ET).single().map(|t| t.to_utc()).unwrap_or_else(Utc::now))
    }
}

/// A short hash of the bundled assets, added to their URLs so browsers fetch new ones
/// after an upgrade (assets are cached for an hour).
pub fn asset_version() -> &'static str {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (APP_CSS, APP_JS, HTMX, LOGO).hash(&mut h);
        format!("{:08x}", h.finish() as u32)
    })
}

pub fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// True when the daily run is due: past `at` (ET) and not yet run today.
pub fn due(now_et: DateTime<chrono_tz::Tz>, last_day: Option<NaiveDate>, at: NaiveTime) -> bool {
    now_et.time() >= at && last_day != Some(now_et.date_naive())
}

// ---- background work -----------------------------------------------------------------

fn scheduler(app: Arc<App>) {
    info!("scheduler: manager runs daily at {} ET", app.at.format("%H:%M"));
    let mut last_fill_check = Instant::now() - StdDuration::from_secs(3600);
    loop {
        let tick = (|| -> Result<()> {
            let store = app.store()?;
            let last = store.meta_get(LAST_DAY_KEY)?.and_then(|s| s.parse::<NaiveDate>().ok());
            let now = Utc::now().with_timezone(&ET);
            if due(now, last, app.at) {
                store.meta_set(LAST_DAY_KEY, &now.date_naive().to_string())?;
                info!("scheduled manager run");
                update_leverage(&app, &store);
                let (ok, out) = app.run_manage("scheduled", false);
                if ok {
                    info!("manager run done:\n{out}");
                    notify::send(Kind::Summary, "Daily summary", &summary_text(&out));
                } else {
                    error!("manager run failed: {out}");
                    notify::send(Kind::Failure, "Scheduled run failed", &out);
                }
            }
            if last_fill_check.elapsed() >= StdDuration::from_secs(app.cfg().fill_poll_secs.max(30)) {
                last_fill_check = Instant::now();
                check_fills(&app, &store)?;
            }
            Ok(())
        })();
        if let Err(e) = tick {
            warn!("scheduler: {e:#}");
        }
        std::thread::sleep(StdDuration::from_secs(20));
    }
}

/// The signal lines and the account line of a manager run, for the daily summary alert.
pub fn summary_text(out: &str) -> String {
    let keep: Vec<&str> = out
        .lines()
        .filter(|l| {
            l.contains("average") || l.starts_with("order:") || l.starts_with("note:") || l.starts_with("account matches") || l.starts_with("equity") || l.starts_with("last ") || l.starts_with("ALERT")
        })
        .collect();
    keep.join("\n")
}

fn check_fills(app: &App, store: &Store) -> Result<()> {
    let client = app.client()?;
    let Some(since) = store.meta_get(LAST_FILL_KEY)?.and_then(|s| s.parse::<DateTime<Utc>>().ok()) else {
        // First run: start from now, don't replay history.
        store.meta_set(LAST_FILL_KEY, &Utc::now().to_rfc3339())?;
        return Ok(());
    };
    let mut newest = since;
    for f in client.activities("FILL", Some(since))? {
        let Some(t) = f["transaction_time"].as_str().and_then(|s| s.parse::<DateTime<Utc>>().ok()) else { continue };
        if t <= since {
            continue;
        }
        newest = newest.max(t);
        let (side, sym) = (f["side"].as_str().unwrap_or("?"), f["symbol"].as_str().unwrap_or("?"));
        let (qty, price) = (num(&f["qty"]), num(&f["price"]));
        notify::send(
            Kind::Fill,
            &format!("Filled: {} {} {}", side.to_uppercase(), ui::qty(qty), sym),
            &format!("{} at {:.2} = {}", ui::qty(qty), price, ui::money(qty * price)),
        );
    }
    if newest > since {
        store.meta_set(LAST_FILL_KEY, &newest.to_rfc3339())?;
    }
    Ok(())
}

fn day_trader(settings: Settings, live: bool) {
    loop {
        info!("starting the paper day trader");
        if let Err(e) = crate::live::run(settings.clone(), live) {
            error!("day trader stopped: {e:#}; restarting in 60s");
            notify::send(Kind::Failure, "Day trader stopped", &format!("{e:#}\nRestarting in 60s."));
        }
        std::thread::sleep(StdDuration::from_secs(60));
    }
}

fn load_last_run(settings: &Settings) -> Option<RunRecord> {
    let v: Value = serde_json::from_str(&Store::open(&settings.database).ok()?.meta_get(LAST_RUN_KEY).ok()??).ok()?;
    Some(RunRecord {
        at: v["at"].as_str().and_then(|s| s.parse().ok()),
        kind: v["kind"].as_str().unwrap_or("").into(),
        output: v["output"].as_str().unwrap_or("").into(),
        ok: v["ok"].as_bool().unwrap_or(false),
    })
}

fn is_loopback(bind: &str) -> bool {
    bind == "127.0.0.1" || bind == "localhost" || bind == "::1"
}

pub fn serve(settings: Settings, live: bool) -> Result<()> {
    let cfg = settings.server.clone();
    let at = NaiveTime::parse_from_str(&cfg.manage_at, "%H:%M").map_err(|_| anyhow!("[server] manage_at must look like 16:25"))?;
    let password = settings.secrets.dashboard_password.clone().filter(|p| !p.is_empty());
    if password.is_none() && !is_loopback(&cfg.bind) {
        bail!("set DASHBOARD_PASSWORD in .env before listening on {} (anyone who can reach it could trade)", cfg.bind);
    }
    if let Some(p) = &password
        && p.len() < 12
    {
        bail!("DASHBOARD_PASSWORD must be at least 12 characters");
    }
    let app = Arc::new(App {
        settings: settings.clone(),
        live,
        at,
        manage_lock: Mutex::new(()),
        last: Mutex::new(load_last_run(&settings).unwrap_or_default()),
        cache: Mutex::new(HashMap::new()),
        sessions: Mutex::new(HashMap::new()),
        failures: Mutex::new(VecDeque::new()),
        started: Utc::now(),
        password,
    });
    let server = tiny_http::Server::http((cfg.bind.as_str(), cfg.port)).map_err(|e| anyhow!("can't listen on {}:{}: {e}", cfg.bind, cfg.port))?;
    info!(
        "{} dashboard on http://{}:{}{} · push notifications {}",
        if live { "LIVE" } else { "PAPER" },
        cfg.bind,
        cfg.port,
        if cfg.public_url.is_empty() { String::new() } else { format!(" ({})", cfg.public_url) },
        if notify::PUSH_BUILT { "built in" } else { "not built (cargo feature `push`)" }
    );
    notify::send(Kind::Service, "Service started", &format!("Daily run at {} ET.", cfg.manage_at));
    {
        let a = app.clone();
        std::thread::Builder::new().name("scheduler".into()).spawn(move || scheduler(a))?;
    }
    if cfg.day_trader {
        let s = settings.clone();
        std::thread::Builder::new().name("day-trader".into()).spawn(move || day_trader(s, live))?;
    }
    for req in server.incoming_requests() {
        let a = app.clone();
        std::thread::spawn(move || handle(&a, req));
    }
    Ok(())
}

// ---- HTTP plumbing -------------------------------------------------------------------

pub struct Resp {
    status: u16,
    ctype: &'static str,
    body: String,
    headers: Vec<(String, String)>,
}

impl Resp {
    fn html(body: String) -> Self {
        Self { status: 200, ctype: "text/html; charset=utf-8", body, headers: vec![] }
    }
    fn asset(ctype: &'static str, body: &str) -> Self {
        Self { status: 200, ctype, body: body.to_string(), headers: vec![("Cache-Control".into(), "public, max-age=3600".into())] }
    }
    fn redirect(to: &str) -> Self {
        Self { status: 303, ctype: "text/plain", body: String::new(), headers: vec![("Location".into(), to.into())] }
    }
    fn status(status: u16, body: &str) -> Self {
        Self { status, ctype: "text/plain", body: body.into(), headers: vec![] }
    }
    /// Show a toast, and tell parts of the page that listen for `refresh` to reload.
    fn toast(mut self, msg: &str, kind: &str) -> Self {
        self.headers.push(("HX-Trigger".into(), json!({ "toast": { "msg": msg, "kind": kind }, "refresh": true }).to_string()));
        self
    }
}

pub struct Req {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub form: HashMap<String, String>,
    pub htmx: bool,
}

fn header(req: &tiny_http::Request, name: &str) -> Option<String> {
    req.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name)).map(|h| h.value.as_str().to_string())
}

/// Host header check: localhost, or the host of `public_url` when set.
pub fn host_allowed(host: Option<&str>, port: u16, public_url: &str, auth: bool) -> bool {
    let Some(h) = host else { return false };
    if h == format!("127.0.0.1:{port}") || h == format!("localhost:{port}") {
        return true;
    }
    match public_host(public_url) {
        Some(p) => h.eq_ignore_ascii_case(&p) || h.split(':').next().is_some_and(|x| x.eq_ignore_ascii_case(&p)),
        // Without a public URL only a password-protected server may be reached by other names.
        None => auth,
    }
}

fn public_host(url: &str) -> Option<String> {
    let rest = url.split("://").nth(1)?;
    let host = rest.split('/').next()?.to_string();
    (!host.is_empty()).then_some(host)
}

/// POSTs must come from htmx (same origin); the login form instead checks Origin.
pub fn post_allowed(path: &str, htmx: bool, origin: Option<&str>, host: Option<&str>) -> bool {
    if path == "/login" {
        return match (origin, host) {
            (Some(o), Some(h)) => public_host(o).is_some_and(|oh| oh.eq_ignore_ascii_case(h)),
            _ => true,
        };
    }
    htmx
}

fn parse_pairs(s: &str) -> HashMap<String, String> {
    s.split('&')
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (!k.is_empty()).then(|| (url_decode(k), url_decode(v)))
        })
        .collect()
}

pub fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => match std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok()) {
                Some(v) => {
                    out.push(v);
                    i += 2;
                }
                None => out.push(b'%'),
            },
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn random_token() -> String {
    let mut buf = [0u8; 32];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn session_of(req: &tiny_http::Request) -> Option<String> {
    let c = header(req, "Cookie")?;
    c.split(';').filter_map(|kv| kv.trim().strip_prefix("dt_session=")).next().map(str::to_string)
}

fn respond(raw: tiny_http::Request, r: Resp) {
    let mut resp = tiny_http::Response::from_string(r.body).with_status_code(r.status);
    let mut hs = r.headers;
    hs.push(("Content-Type".into(), r.ctype.into()));
    if !hs.iter().any(|(k, _)| k == "Cache-Control") {
        hs.push(("Cache-Control".into(), "no-store".into()));
    }
    hs.push(("X-Frame-Options".into(), "DENY".into()));
    hs.push(("X-Content-Type-Options".into(), "nosniff".into()));
    hs.push(("Referrer-Policy".into(), "same-origin".into()));
    hs.push(("Content-Security-Policy".into(), "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; frame-ancestors 'none'".into()));
    for (k, v) in hs {
        if let Ok(h) = tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()) {
            resp.add_header(h);
        }
    }
    let _ = raw.respond(resp);
}

fn handle(app: &App, mut raw: tiny_http::Request) {
    let host = header(&raw, "Host");
    let auth_on = app.password.is_some();
    if !host_allowed(host.as_deref(), app.cfg().port, &app.cfg().public_url, auth_on) {
        return respond(raw, Resp::status(403, "forbidden host"));
    }
    let url = raw.url().to_string();
    let (path, q) = url.split_once('?').unwrap_or((&url, ""));
    let mut body = String::new();
    let _ = raw.as_reader().take(16 * 1024).read_to_string(&mut body);
    let req = Req {
        method: raw.method().as_str().to_string(),
        path: path.to_string(),
        query: parse_pairs(q),
        form: parse_pairs(&body),
        htmx: header(&raw, "HX-Request").as_deref() == Some("true"),
    };
    if req.method == "POST" && !post_allowed(&req.path, req.htmx, header(&raw, "Origin").as_deref(), host.as_deref()) {
        return respond(raw, Resp::status(403, "forbidden"));
    }
    let public = matches!(req.path.as_str(), "/htmx.min.js" | "/app.js" | "/app.css" | "/logo.svg" | "/manifest.webmanifest" | "/login");
    let token = session_of(&raw);
    if auth_on && !public {
        let ok = token.as_ref().is_some_and(|t| lock(&app.sessions).get(t).is_some_and(|exp| *exp > Utc::now()));
        if !ok {
            let r = if req.htmx {
                let mut r = Resp::status(401, "login required");
                r.headers.push(("HX-Redirect".into(), "/login".into()));
                r
            } else {
                Resp::redirect("/login")
            };
            return respond(raw, r);
        }
    }
    let r = match route(app, &req, token.as_deref()) {
        Ok(Some(r)) => r,
        Ok(None) => Resp::html(ui::not_found(app, &req.path)).with_status(404),
        Err(e) => {
            let msg = format!("{e:#}");
            Resp::html(ui::error_box(&msg)).toast(&msg, "err")
        }
    };
    respond(raw, r)
}

impl Resp {
    fn with_status(mut self, s: u16) -> Self {
        self.status = s;
        self
    }
}

// ---- routes --------------------------------------------------------------------------

fn route(app: &App, req: &Req, token: Option<&str>) -> Result<Option<Resp>> {
    Ok(Some(match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/htmx.min.js") => Resp::asset("application/javascript", HTMX),
        ("GET", "/app.js") => Resp::asset("application/javascript", APP_JS),
        ("GET", "/app.css") => Resp::asset("text/css", APP_CSS),
        ("GET", "/logo.svg") => Resp::asset("image/svg+xml", LOGO),
        ("GET", "/manifest.webmanifest") => Resp::asset("application/manifest+json", &ui::manifest()),
        ("GET", "/login") => Resp::html(ui::login_page(None)),
        ("POST", "/login") => login(app, req),
        ("POST", "/logout") => {
            if let Some(t) = token {
                lock(&app.sessions).remove(t);
            }
            let mut r = Resp::status(200, "");
            r.headers.push(("HX-Redirect".into(), "/login".into()));
            r.headers.push(("Set-Cookie".into(), "dt_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict".into()));
            r
        }
        ("GET", p) if p.starts_with("/p/") => match ui::partial(app, &p[3..], &req.query)? {
            Some(html) => Resp::html(html),
            None => return Ok(None),
        },
        ("GET", p) => match ui::page(app, p, &req.query)? {
            Some(html) => Resp::html(html),
            None => return Ok(None),
        },
        ("POST", "/action/plan") => {
            let (ok, out) = app.run_manage("preview", true);
            Resp::html(ui::terminal("Plan preview · no orders sent", &out)).toast(if ok { "Plan ready (nothing sent)" } else { "Preview failed" }, if ok { "ok" } else { "err" })
        }
        ("POST", "/action/manage") => {
            let (ok, out) = app.run_manage("manual", false);
            Resp::html(ui::terminal("Manager run", &out)).toast(if ok { "Manager run complete" } else { "Manager run failed" }, if ok { "ok" } else { "err" })
        }
        ("POST", "/action/halt") => Resp::html(halt(app, false)?).toast("Trading halted", "warn"),
        ("POST", "/action/halt-flatten") => Resp::html(halt(app, true)?).toast("Halted · sell orders sent", "warn"),
        ("POST", "/action/resume") => {
            manager::set_halt(&app.store()?, None)?;
            notify::send(Kind::Service, "Trading resumed", "Orders allowed again.");
            lock(&app.cache).clear();
            Resp::html(String::new()).toast("Trading resumed", "ok")
        }
        ("POST", "/action/test-push") => {
            notify::send(Kind::Test, "Test notification", "If you can read this on your phone, push alerts work.");
            let msg = match (notify::PUSH_BUILT, notify::push_configured()) {
                (false, _) => "Recorded. Push isn't built in (cargo feature `push`)",
                (true, None) => "Recorded. Set NTFY_TOPIC to push it",
                (true, Some(_)) => "Test push sent",
            };
            Resp::html(String::new()).toast(msg, "ok")
        }
        _ => return Ok(None),
    }))
}

fn login(app: &App, req: &Req) -> Resp {
    let Some(pw) = &app.password else { return Resp::redirect("/") };
    {
        let mut f = lock(&app.failures);
        while f.front().is_some_and(|t| t.elapsed() > StdDuration::from_secs(900)) {
            f.pop_front();
        }
        if f.len() >= 10 {
            return Resp::html(ui::login_page(Some("Too many attempts. Try again in 15 minutes.")));
        }
    }
    let given = req.form.get("password").cloned().unwrap_or_default();
    if !ct_eq(given.as_bytes(), pw.as_bytes()) {
        lock(&app.failures).push_back(Instant::now());
        std::thread::sleep(StdDuration::from_secs(1));
        warn!("dashboard: failed login");
        return Resp::html(ui::login_page(Some("Wrong password.")));
    }
    let token = random_token();
    lock(&app.sessions).insert(token.clone(), Utc::now() + Duration::days(SESSION_DAYS));
    let secure = if app.cfg().public_url.starts_with("https://") { "; Secure" } else { "" };
    let mut r = Resp::redirect("/");
    r.headers.push(("Set-Cookie".into(), format!("dt_session={token}; Path=/; Max-Age={}; HttpOnly; SameSite=Strict{secure}", SESSION_DAYS * 86400)));
    r
}

fn halt(app: &App, flatten: bool) -> Result<String> {
    let _guard = lock(&app.manage_lock);
    let out = manager::halt(&app.client()?, &app.store()?, &app.manager(), flatten)?;
    lock(&app.cache).clear();
    Ok(ui::terminal("Kill switch", &out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn runs_once_a_day_after_the_set_time() {
        let at = NaiveTime::from_hms_opt(16, 25, 0).unwrap();
        let t = |h, m| ET.with_ymd_and_hms(2026, 12, 14, h, m, 0).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 14);
        let yesterday = NaiveDate::from_ymd_opt(2026, 12, 13);
        assert!(!due(t(16, 0), yesterday, at));
        assert!(due(t(16, 25), yesterday, at));
        assert!(due(t(23, 0), None, at), "missed run catches up when the service starts");
        assert!(!due(t(17, 0), today, at));
    }

    #[test]
    fn host_and_post_checks() {
        let p = 8642;
        assert!(host_allowed(Some("127.0.0.1:8642"), p, "", false));
        assert!(!host_allowed(Some("evil.example"), p, "", false), "no auth: localhost only");
        assert!(host_allowed(Some("anything:8642"), p, "", true), "auth on, no public URL");
        assert!(host_allowed(Some("trader.example.com"), p, "https://trader.example.com", true));
        assert!(!host_allowed(Some("evil.example"), p, "https://trader.example.com", true), "DNS rebinding");
        assert!(!host_allowed(None, p, "", true));
        assert!(!post_allowed("/action/halt", false, None, None), "cross-site form post");
        assert!(post_allowed("/action/halt", true, None, None));
        assert!(post_allowed("/login", false, Some("https://trader.example.com"), Some("trader.example.com")));
        assert!(!post_allowed("/login", false, Some("https://evil.example"), Some("trader.example.com")));
    }

    #[test]
    fn decoding_and_tokens() {
        assert_eq!(url_decode("a%20b+c%2Fd%"), "a b c/d%");
        assert_eq!(parse_pairs("password=p%40ss+w&x=")["password"], "p@ss w");
        let (a, b) = (random_token(), random_token());
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        assert!(ct_eq(b"secret", b"secret") && !ct_eq(b"secret", b"secreT") && !ct_eq(b"s", b"ss"));
    }

    #[test]
    fn summary_keeps_the_useful_lines() {
        let out = "SPY 700 vs 200-day average 710 (-1.4%): trend DOWN\naccount matches the plan: no orders\n\n== PAPER account summary ==\nequity $10000.00, cash $10000.00\n  UPRO 1 @ ...\nlast 30 days: account +1% vs SPY +2%";
        let s = summary_text(out);
        assert!(s.contains("trend DOWN") && s.contains("equity $10000") && s.contains("last 30 days"));
        assert!(!s.contains("UPRO 1 @"));
    }
}
