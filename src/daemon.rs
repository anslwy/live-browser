use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse},
    routing::{get, post},
};
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::page::Page;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::io::IsTerminal;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

use crate::cli::DaemonArgs;

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
struct HandoverState {
    active: bool,
    message: String,
    /// True when the human claimed control via UI/CLI (vs. agent requested it).
    #[serde(default)]
    claimed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
struct CursorState {
    x: f64,
    y: f64,
    kind: String,
    /// "human" or "agent" (default) — who triggered the action.
    #[serde(default)]
    by: String,
    at: i64,
}

const DEFAULT_VIEWPORT_W: u32 = 1280;
const DEFAULT_VIEWPORT_H: u32 = 900;

#[derive(Debug, Clone, PartialEq, Serialize)]
struct ViewportState {
    width: u32,
    height: u32,
    dpr: f64,
    mobile: bool,
}

impl Default for ViewportState {
    fn default() -> Self {
        Self {
            width: DEFAULT_VIEWPORT_W,
            height: DEFAULT_VIEWPORT_H,
            dpr: 1.0,
            mobile: false,
        }
    }
}

/// Per-tab state (a tab is one CDP target / Page).
struct TabState {
    page: Page,
    view_stream: crate::viewport_stream::ViewportStream,
    handover: HandoverState,
    zoom: f64,
    viewport: ViewportState,
    /// Decoded pixel dimensions of the most recent screenshot for this tab
    /// (cleared on viewport resize so `coord_space: "image"` never uses stale dims).
    last_screenshot_dims: Option<(u32, u32)>,
    cursor: CursorState,
    last_url: String,
    /// Last mutating action on this tab (e.g. "click", "open") — drives the
    /// live UI's background-activity pulse so it can indicate agent work
    /// without switching away from the tab the human is viewing.
    last_action: String,
    /// RFC3339 timestamp of `last_action` (None = never acted on).
    last_action_at: Option<String>,
    /// Agent session (MCP client) that owns this tab; `None` = shared
    /// (human / CLI / startup tab). Owned tabs are invisible to other
    /// sessions' defaults and refuse their explicit access.
    owner: Option<String>,
    /// Last time anything resolved this tab (drives cap + idle reaping).
    last_used: std::time::Instant,
}

struct Tabs {
    map: std::collections::HashMap<u32, TabState>,
    /// The UI's / CLI's current tab (unscoped requests).
    active: u32,
    next_id: u32,
    /// Each session's own current tab ("reuse the current tab" = this).
    owner_active: std::collections::HashMap<String, u32>,
    /// Isolated browser contexts (separate cookies) per session, when
    /// the session asked for one (`lb mcp --isolated`).
    contexts: std::collections::HashMap<String, chromiumoxide::cdp::browser_protocol::browser::BrowserContextId>,
}

impl Tabs {
    fn new(map: std::collections::HashMap<u32, TabState>) -> Self {
        Self { map, active: 1, next_id: 2, owner_active: Default::default(), contexts: Default::default() }
    }
}

/// Requesting agent session, set per request from the `X-LB-Session`
/// header (see [`session_scope`]). Task-local so every handler's tab
/// resolution ([`tab_page`]) is session-aware without new parameters.
#[derive(Clone, Default)]
struct Session {
    id: Option<String>,
    /// `X-LB-Isolated: 1` — new tabs go into a private browser context.
    isolated: bool,
}
tokio::task_local! {
    static SESSION: Session;
}
fn current_session() -> Session {
    SESSION.try_with(|s| s.clone()).unwrap_or_default()
}

impl TabState {
    fn new(page: Page, last_url: String) -> Self {
        Self {
            page,
            view_stream: Default::default(),
            handover: HandoverState { active: false, message: String::new(), claimed: false, requested_at: None },
            zoom: 1.0,
            viewport: ViewportState::default(),
            last_screenshot_dims: None,
            cursor: CursorState::default(),
            last_url,
            last_action: "open".to_string(),
            last_action_at: Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
            owner: None,
            last_used: std::time::Instant::now(),
        }
    }
}

#[derive(Clone)]
struct AppState {
    tabs: Arc<Mutex<Tabs>>,
    stream_shutdown: tokio::sync::watch::Receiver<bool>,
    browser: Arc<Mutex<Browser>>,
    log: Arc<Mutex<Vec<LogEntry>>>,
    /// Optional passcode guarding the HTTP API. `None`/empty = open server.
    passcode: Option<String>,
    /// HTTP port this daemon serves (for actionable restart hints).
    port: u16,
    /// Directory browser downloads are saved to (see `Browser.setDownloadBehavior`).
    download_dir: String,
    /// How the browser was launched — reused for in-process browser switches
    /// (Settings → Browser) without restarting the daemon process.
    launch: Arc<Mutex<LaunchConfig>>,
    /// Background CloakBrowser download progress (Settings → Browser).
    cloak_dl: Arc<Mutex<crate::cloak::DownloadState>>,
    /// Max tabs per session (and for the shared bucket); oldest idle
    /// tabs beyond it are closed.
    max_tabs: usize,
    /// Close tabs untouched for this long (0 = never).
    tab_idle: Duration,
    /// Close a session's tabs when it ends instead of sharing them.
    close_on_disconnect: bool,
    /// User lock (UI "Lock" button): while set, agents can't drive the browser.
    user_lock: UserLock,
    /// In-progress tab recordings, keyed by tab id.
    recordings: Arc<Mutex<std::collections::HashMap<u32, crate::record::Active>>>,
    /// Finished recordings, keyed by recording id (`GET /api/recording?id=`).
    recorded: Arc<Mutex<std::collections::HashMap<String, crate::record::Done>>>,
}

impl axum::extract::FromRef<AppState> for UserLock {
    fn from_ref(s: &AppState) -> UserLock {
        s.user_lock.clone()
    }
}

/// The knobs that define the running browser. Cloned out of [`DaemonArgs`]
/// at startup; [`api_browsers_use`] swaps `chrome` and relaunches.
#[derive(Debug, Clone)]
struct LaunchConfig {
    profile: String,
    headed: bool,
    no_sandbox: bool,
    chrome: Option<String>,
}

impl LaunchConfig {
    fn from_args(args: &DaemonArgs) -> Self {
        // Explicit --chrome / LB_CHROME wins; otherwise reuse the last
        // Settings → Browser choice, if any. Nothing is persisted here: the
        // choice is saved only after a successful launch (see run_daemon),
        // so a bad --chrome value can never poison later starts.
        let chrome = match args.chrome.clone().map(|c| c.trim().to_string()).filter(|c| !c.is_empty()) {
            Some(raw) => Some(resolve_chrome_path(&raw)),
            None => load_persisted_chrome(),
        };
        let base = args.profile.clone().unwrap_or_else(default_profile_dir);
        Self {
            // Same per-kind profile the Settings → Browser switch uses
            // (system <-> base, cloak <-> base-cloak): an older build
            // trap-crashes on a profile a newer one has touched, so a cloak
            // restart must NOT reuse the system profile dir.
            profile: launch_profile_for(&base, chrome.as_deref()),
            headed: !args.headless_mode(),
            no_sandbox: args.no_sandbox,
            chrome,
        }
    }
}

/// "cloak" for CloakBrowser paths, "system" for everything else (including
/// auto-detect). Same heuristic as the kind detection in [`api_browsers`].
fn chrome_kind(path: Option<&str>) -> &'static str {
    match path {
        Some(p) if p.contains(".cloakbrowser") || p.contains("cloak") => "cloak",
        _ => "system",
    }
}

/// Profile dir for `chrome` under `base`: the shared rule for startup and
/// the Settings → Browser switch (see [`kind_profile`] — stable, so repeated
/// switches and restarts land on the same dirs).
fn launch_profile_for(base: &str, chrome: Option<&str>) -> String {
    kind_profile(base, chrome_kind(chrome))
}

/// File holding the last browser-binary choice (`{"chrome": "<path>"}`).
/// Lives next to the pidfiles (`~/.cache/live-browser/browser.json`), so a
/// Settings → Browser switch (or an explicit `--chrome`) survives `lb web`
/// restarts that pass no `--chrome` flag. One file for all ports/profiles:
/// the binary choice is a user preference, not per-server state.
fn browser_prefs_path() -> std::path::PathBuf {
    cache_base().join("live-browser").join("browser.json")
}

/// Last persisted chrome path, if any. Best-effort: corrupt / missing files
/// and vanished binaries (uninstalled CloakBrowser) fall back to auto-detect
/// so startup never breaks because of a stale preference.
pub(crate) fn load_persisted_chrome() -> Option<String> {
    load_persisted_chrome_from(&browser_prefs_path())
}

fn load_persisted_chrome_from(path: &std::path::Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let raw = v.get("chrome")?.as_str()?.trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let resolved = resolve_chrome_path(&raw);
    if std::path::Path::new(&resolved).exists() {
        Some(resolved)
    } else {
        tracing::warn!(
            "persisted browser {resolved} is gone (uninstalled?) — falling back to auto-detect"
        );
        None
    }
}

/// Persist the browser choice (best-effort; a failure only logs).
/// `None` clears the file so the next start auto-detects.
fn save_persisted_chrome(chrome: Option<&str>) {
    save_persisted_chrome_to(&browser_prefs_path(), chrome);
}

fn save_persisted_chrome_to(path: &std::path::Path, chrome: Option<&str>) {
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let result = match chrome.map(|c| c.trim()).filter(|c| !c.is_empty()) {
        Some(c) => std::fs::write(path, format!("{{\"chrome\":{}}}\n", serde_json::Value::String(c.to_string()))),
        None => {
            // Clear: remove the file (missing file = auto-detect anyway).
            match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        }
    };
    if let Err(e) = result {
        tracing::warn!("could not persist browser choice to {}: {e:#}", path.display());
    }
}

/// Normalize a `--chrome` value into an absolute path for launch + storage:
/// trims, expands a leading `~/`, and resolves a single `*` glob segment
/// (so `~/.cloakbrowser/chromium-*/chrome` works quoted as well as expanded
/// by the shell — the resolved absolute path is what gets persisted).
fn resolve_chrome_path(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    if s.is_empty() {
        return s;
    }
    if s == "~" || s.starts_with("~/") {
        let home = home_dir().to_string_lossy().to_string();
        s = format!("{home}{}", &s[1..]);
    }
    if !s.contains('*') && !s.contains('?') && !s.contains('[') {
        return s;
    }
    match expand_glob_segment(&s) {
        Some(resolved) => resolved,
        None => s,
    }
}

/// Split a `--chrome` pattern on both `/` and `\` so native Windows patterns
/// (`C:\…\chromium-*\chrome.exe`) resolve as well as POSIX ones.
fn split_pattern(pattern: &str) -> Vec<&str> {
    pattern.split(['/', '\\']).collect()
}

/// Drive prefix (`C:`) of a pattern's first segment, if any.
fn drive_prefix(seg: &str) -> Option<&str> {
    let b = seg.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        Some(seg)
    } else {
        None
    }
}

/// Resolve the first path segment containing a glob metacharacter by listing
/// its parent dir and picking the newest (lexicographically last) match.
/// Enough for versioned layouts like `chromium-*/chrome`; returns `None`
/// when nothing matches (caller keeps the literal, launch reports it).
fn expand_glob_segment(pattern: &str) -> Option<String> {
    use std::path::PathBuf;
    let parts = split_pattern(pattern);
    let wild_idx = parts.iter().position(|p| p.contains('*') || p.contains('?') || p.contains('['))?;
    let parent_parts = &parts[..wild_idx];
    // Root: `/`, `\`, `C:` (drive), or empty (relative — resolved against
    // the working directory).
    let drive = parts.first().copied().and_then(drive_prefix);
    let rooted = pattern.starts_with('/') || pattern.starts_with('\\') || drive.is_some();
    let mut parent = PathBuf::new();
    if rooted {
        if let Some(d) = drive {
            parent.push(format!("{d}{}", std::path::MAIN_SEPARATOR));
        } else {
            parent.push(std::path::MAIN_SEPARATOR.to_string());
        }
    }
    for part in parent_parts.iter().skip(if drive.is_some() { 1 } else { 0 }) {
        if part.is_empty() {
            continue;
        }
        parent.push(part);
    }
    let entries = std::fs::read_dir(&parent).ok()?;
    let mut hits: Vec<String> = vec![];
    for e in entries.filter_map(|x| x.ok()) {
        let name = e.file_name().to_string_lossy().to_string();
        if segment_matches(parts[wild_idx], &name) {
            // Plain lexicographic max = newest version.
            hits.push(name);
        }
    }
    if hits.is_empty() {
        return None;
    }
    hits.sort();
    let best = hits.last().unwrap();
    let mut out = PathBuf::from(&parent);
    out.push(best);
    for part in &parts[wild_idx + 1..] {
        out.push(part);
    }
    Some(out.to_string_lossy().to_string())
}

/// `*` / `?` segment match (no character classes — enough for our patterns).
fn segment_matches(pattern: &str, name: &str) -> bool {
    fn rec(p: &[u8], n: &[u8]) -> bool {
        if p.is_empty() {
            return n.is_empty();
        }
        match p[0] {
            b'*' => {
                // Collapse consecutive stars, then try every split.
                let mut pi = 1;
                while pi < p.len() && p[pi] == b'*' {
                    pi += 1;
                }
                for ni in 0..=n.len() {
                    if rec(&p[pi..], &n[ni..]) {
                        return true;
                    }
                }
                false
            }
            b'?' => !n.is_empty() && rec(&p[1..], &n[1..]),
            c => !n.is_empty() && n[0] == c && rec(&p[1..], &n[1..]),
        }
    }
    rec(pattern.as_bytes(), name.as_bytes())
}

/// Default startup / fresh-tab URL: the New Tab page (not `about:blank`).
/// Chrome always opens one initial tab on launch (NTP — or the
/// `-third-party` variant on ungoogled-chromium), so creating a second tab
/// via `new_page` used to leave two tabs on every `lb web` start. Startup
/// now reuses that initial tab instead (see [`startup_page`]).
const DEFAULT_START_URL: &str = "chrome://new-tab-page/";

/// Major Chrome version from a `--version` line (`Google Chrome 145.0…` →
/// 145, `Chromium 146.0.7680.177` → 146). None when unparseable.
fn chrome_major_version(line: &str) -> Option<u32> {
    line.split_whitespace().find_map(|tok| {
        let major = tok.split('.').next()?;
        if !major.is_empty() && major.bytes().all(|b| b.is_ascii_digit()) {
            major.parse().ok()
        } else {
            None
        }
    })
}

/// True when the binary supports `--headless=new` (Chrome 112+). Probes
/// `<binary> --version` (bounded, ~100ms); unprobed/unparseable assumes
/// modern Chrome. Logs the detected version so headless mysteries ("a
/// Chrome window popped up — is automation really headless?") are answered
/// by the daemon log instead of guesswork.
async fn chrome_supports_new_headless(path: Option<&str>) -> bool {
    const MIN_NEW_HEADLESS: u32 = 112;
    let Some(path) = path else {
        return true;
    };
    match crate::cloak::binary_version(path).await {
        Some(line) => match chrome_major_version(&line) {
            Some(major) if major < MIN_NEW_HEADLESS => {
                tracing::info!("{path} is Chrome {major} (predates --headless=new) — using old --headless");
                false
            }
            Some(major) => {
                tracing::info!("{path} is Chrome {major} — using --headless=new");
                true
            }
            None => {
                tracing::info!("{path} reports {line:?} (unparseable version — assuming --headless=new)");
                true
            }
        },
        None => {
            tracing::info!("{path}: version probe failed — assuming --headless=new");
            true
        }
    }
}

/// Build the chromiumoxide config for `launch` (shared by startup and
/// in-process browser switches — keep them identical).
async fn build_browser_config(launch: &LaunchConfig) -> Result<BrowserConfig, String> {
    let mut cfg = BrowserConfig::builder()
        .user_data_dir(std::path::PathBuf::from(&launch.profile))
        .window_size(DEFAULT_VIEWPORT_W, DEFAULT_VIEWPORT_H)
        .viewport(chromiumoxide::handler::viewport::Viewport {
            width: DEFAULT_VIEWPORT_W,
            height: DEFAULT_VIEWPORT_H,
            ..Default::default()
        })
        .launch_timeout(Duration::from_secs(60))
        .request_timeout(Duration::from_secs(20));
    if let Some(chrome) = &launch.chrome {
        cfg = cfg.chrome_executable(chrome.as_str());
    } else if let Some(detected) = detect_chrome() {
        cfg = cfg.chrome_executable(detected);
    }
    if !launch.headed {
        // Headless is the default (no visible window); --headed opts out.
        // `--headless=new` is required on modern Chrome: the old `--headless`
        // flag was removed in Chrome 132 — newer Chrome ignores it and opens
        // a *visible* window (seen on Windows). But `--headless=new` only
        // exists since Chrome 112 (unknown flags are ignored → visible
        // window on frozen/old installs), so probe the binary and use old
        // `--headless` there. Unprobed (pure auto-detect) assumes modern.
        if chrome_supports_new_headless(launch_chrome_path(launch).as_deref()).await {
            cfg = cfg.new_headless_mode();
        }
        // else: the builder default is old `--headless` — leave it as is.
    } else {
        cfg = cfg.with_head();
    }
    if launch.no_sandbox {
        cfg = cfg.no_sandbox();
    }
    // Extra flags are *appended* to chromiumoxide's defaults (which already
    // include --headless/--no-sandbox handling). Do NOT use
    // disable_default_args() here — it would drop the --headless flag itself.
    // NOTE: no --disable-blink-features=AutomationControlled — it breaks
    // native mouse-drag behaviors (text selection, slider scrub).
    cfg = cfg.args(vec![
        "--no-first-run",
        "--no-default-browser-check",
        // Never restore a previous session on launch: a restored
        // `chrome://settings/help` (or any other leftover) tab plus our
        // startup tab is exactly the "two tabs on start" confusion. The
        // startup path additionally closes stray tabs (see `startup_page`),
        // these flags just keep Chrome from showing the restore bubble.
        "--disable-session-crashed-bubble",
        "--disable-infobars",
    ]);
    cfg.build().map_err(|e| anyhow::anyhow!(e).to_string())
}

// ---------------------------------------------------------------------------
// Failure helpers: timeouts + dead-browser detection
// ---------------------------------------------------------------------------

/// Bound for a single CDP round-trip. Without this, one wedged renderer
/// (JS dialog, crashed target) hangs the awaiting endpoint forever — and
/// because some endpoints fan out over tabs, one bad tab used to wedge
/// the whole daemon (`/api/tabs`, `/api/close`, …).
const CDP_TIMEOUT: Duration = Duration::from_secs(20);
/// Tighter bound for per-tab probes inside fan-out endpoints.
const TAB_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const NAVIGATION_TIMEOUT: Duration = Duration::from_secs(25);
const SELECTOR_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// True when `e` looks like a dead transport (covers chromiumoxide's
/// "send failed because receiver is gone"). Ambiguous on its own: a dropped
/// *session* (one closed tab) reports the same as a dead browser — callers
/// must consult [`browser_alive`] to tell them apart.
fn is_transport_gone_msg(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("receiver is gone")
        || m.contains("send failed")
        || m.contains("event loop is terminated")
        || m.contains("connection closed")
        || m.contains("broken pipe")
}

/// Whether the browser connection is up, as observed by the background
/// handler task. One process runs one daemon, so a process-global flag is
/// sufficient — and it is what lets error mapping distinguish "one tab died"
/// (close it, carry on) from "the browser died" (restart, tabs are lost).
static BROWSER_ALIVE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

fn browser_alive() -> bool {
    BROWSER_ALIVE.load(std::sync::atomic::Ordering::SeqCst)
}

fn mark_browser_dead() {
    BROWSER_ALIVE.store(false, std::sync::atomic::Ordering::SeqCst);
}

/// Generation counter for the browser handler watcher: each (re)launch bumps
/// it, and a watcher only marks the browser dead when its generation is still
/// current — so a stale watcher from a switched-out browser can't flag the
/// new one as dead.
static BROWSER_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Drive a browser's background handler; record death only while current.
/// Shared by startup and in-process browser switches.
fn spawn_browser_watcher(mut handler: chromiumoxide::handler::Handler) {
    let gen = BROWSER_GEN.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
    tokio::spawn(async move {
        while let Some(h) = handler.next().await {
            if h.is_err() {
                break;
            }
        }
        if BROWSER_GEN.load(std::sync::atomic::Ordering::SeqCst) == gen {
            mark_browser_dead();
            tracing::warn!("browser handler ended — the browser process is gone");
        }
    });
}

/// Recovery text for a dead tab: close it and carry on — with the escalation
/// in case the whole browser is actually down.
fn tab_gone_msg(port: u16) -> String {
    format!(
        "this tab's page is gone (renderer closed or crashed — Alt+F4 and window.close() do this) — \
         `lb close` it and `lb open` a fresh tab. \
         If every tab fails this way, the browser itself is down: restart with `lb web --port {port} restart`"
    )
}

/// True when `e` looks like a dead *tab* (renderer closed/crashed — e.g.
/// Alt+F4, `window.close()`), including dropped session channels while the
/// browser itself is still alive.
fn is_tab_gone_msg(msg: &str) -> bool {
    let m = msg.to_lowercase();
    m.contains("session with given id")
        || m.contains("no target with given id")
        || m.contains("target crashed")
        || m.contains("cannot find target")
        || m.contains("no such target")
        || m.contains("target closed")
        || (is_transport_gone_msg(&m) && browser_alive())
}

/// Old name kept for the explicit browser-death probe: true only for
/// transport errors observed while the browser is known to be down.
fn is_browser_gone_msg(msg: &str) -> bool {
    is_transport_gone_msg(msg) && !browser_alive()
}

/// Actionable replacement for raw transport errors: tells the user the
/// browser process is gone and exactly how to recover (instead of
/// `send failed because receiver is gone`, which means nothing).
fn gone_err(port: u16) -> serde_json::Value {
    serde_json::json!({ "ok": false,
        "error": format!("browser process died (common after macOS sleep) — relaunch it in place with `lb recover` or POST /api/recover, or restart with `lb web --port {port} restart` (open tabs will be lost)") })
}

/// Map a CDP failure into a user-facing error string: dead-tab errors name
/// the recovery (`lb close` + fresh tab), dead-browser errors point at
/// `lb web restart`, everything else passes through (truncated).
fn friendly_cdp_error(port: u16, context: &str, e: impl std::fmt::Display) -> String {
    let raw = format!("{e:#}");
    tracing::warn!("CDP failure ({context}): {}", raw.chars().take(300).collect::<String>());
    if is_tab_gone_msg(&raw) {
        return tab_gone_msg(port);
    }
    if is_browser_gone_msg(&raw) {
        return gone_err(port)
            .get("error")
            .and_then(|x| x.as_str())
            .unwrap_or("browser process died")
            .to_string();
    }
    let short: String = raw.chars().take(400).collect();
    format!("{context}: {short}")
}

// ---------------------------------------------------------------------------
// Passcode auth (optional, like `opencode web` + OPENCODE_SERVER_PASSWORD)
// ---------------------------------------------------------------------------

/// True when `req` carries the configured passcode, via any of:
/// - `Authorization: Bearer <code>`
/// - `Authorization: Basic <base64(user:code)>` (password part must match;
///   username is ignored, so browsers / curl `--user x:<code>` just work)
/// - `x-lb-passcode: <code>` header (what the `lb` CLI and web UI send)
/// - `?passcode=<code>` (or `?password=`) query (what `<img>` tags need,
///   since they can't set headers)
fn request_has_passcode(req: &axum::http::Request<axum::body::Body>, passcode: &str) -> bool {
    if let Some(v) = req.headers().get("x-lb-passcode") {
        if v.as_bytes() == passcode.as_bytes() {
            return true;
        }
    }
    if let Some(v) = req.headers().get(axum::http::header::AUTHORIZATION) {
        if let Ok(s) = v.to_str() {
            if let Some(token) = s.strip_prefix("Bearer ") {
                if token.trim() == passcode {
                    return true;
                }
            } else if let Some(b64) = s.strip_prefix("Basic ") {
                if let Ok(decoded) = base64::Engine::decode(
                    &base64::engine::general_purpose::STANDARD,
                    b64.trim(),
                ) {
                    // `user:password` — password may itself contain ':'.
                    if let Some(idx) = decoded.iter().rposition(|b| *b == b':') {
                        if &decoded[idx + 1..] == passcode.as_bytes() {
                            return true;
                        }
                    } else if decoded.as_slice() == passcode.as_bytes() {
                        return true;
                    }
                }
            }
        }
    }
    // Query fallback for <img src="/api/screenshot"> and quick curl checks.
    if let Some(q) = req.uri().query() {
        for pair in q.split('&') {
            let (k, v) = match pair.split_once('=') {
                Some(x) => x,
                None => continue,
            };
            if k == "passcode" || k == "password" {
                // Query values are percent-encoded; decode minimally.
                let decoded = percent_decode(v);
                if decoded == passcode {
                    return true;
                }
            }
        }
    }
    false
}

fn percent_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        if bytes[i] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Axum middleware guarding every `/api/*` route. Open server (no passcode
/// configured) lets everything through; otherwise missing/wrong credentials
/// get a 401 JSON (deliberately *without* `WWW-Authenticate`, so browsers
/// show our login form instead of a native dialog).
async fn require_passcode(
    State(s): State<AppState>,
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> impl IntoResponse {
    // Only gate the JSON API + screenshots; the static UI stays public so
    // it can render its own passcode form.
    if !req.uri().path().starts_with("/api/") {
        return next.run(req).await;
    }
    let configured = s.passcode.clone().unwrap_or_default();
    if configured.is_empty() {
        return next.run(req).await;
    }
    if request_has_passcode(&req, &configured) {
        return next.run(req).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        [(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-store")],
        axum::Json(serde_json::json!({
            "ok": false,
            "error": "unauthorized — wrong or missing passcode (set --passcode / LB_PASSCODE)",
        }))
        .to_string(),
    )
        .into_response()
}

/// Resolve a tab selector (None = active tab) to its id + a Page handle.
///
/// Session-scoped (agent) requests: "no tab" means *the session's own*
/// current tab, and another session's tab is refused — so concurrent
/// agents never act on each other's pages. Unscoped requests (UI, CLI)
/// keep the global active tab and may address any tab.
async fn tab_page(s: &AppState, tab: Option<u32>) -> anyhow::Result<(u32, Page)> {
    let me = current_session().id;
    let mut t = s.tabs.lock().await;
    let id = match (tab, &me) {
        (Some(id), _) => id,
        (None, Some(o)) => match t.owner_active.get(o) {
            Some(id) if t.map.contains_key(id) => *id,
            _ => anyhow::bail!("this session ({o}) has no tab yet — call open(url) first (each agent session gets its own tab)"),
        },
        (None, None) => t.active,
    };
    let ts = t
        .map
        .get_mut(&id)
        .ok_or_else(|| anyhow::anyhow!("no such tab: {id} — see `lb list`"))?;
    if let (Some(o), Some(owner)) = (&me, &ts.owner) {
        if o != owner {
            anyhow::bail!("tab {id} belongs to another agent session ({owner}) — sessions can't touch each other's tabs; use your own (open/list_tabs)");
        }
    }
    ts.last_used = std::time::Instant::now();
    let page = ts.page.clone();
    // Picking a shared tab by id (e.g. one a previous session left open for
    // a login) makes it this session's current tab too.
    let owned = me.is_some() && (ts.owner == me || (tab.is_some() && ts.owner.is_none()));
    if owned {
        t.owner_active.insert(me.unwrap(), id);
    }
    Ok((id, page))
}

macro_rules! tab {
    ($s:expr, $t:expr) => {
        match tab_page($s, $t).await {
            Ok(x) => x,
            Err(e) => return err(format!("{e:#}")),
        }
    };
}

/// Mutate one tab's state.
async fn with_tab<F>(s: &AppState, id: u32, f: F)
where
    F: FnOnce(&mut TabState),
{
    if let Some(ts) = s.tabs.lock().await.map.get_mut(&id) {
        f(ts);
    }
}

/// Adopt browser pages the page opened itself (`target=_blank` links,
/// `window.open` popups): they bypass our tab map, so without this a click
/// on an "open in new tab" link appears to do nothing in the live view.
/// The newest adopted tab becomes active (foreground-open semantics).
/// Cheap: `browser.pages()` is an in-memory handler query (no CDP round
/// trip), and inserts are re-checked under the tabs lock so concurrent
/// reconciles can't double-adopt the same target.
async fn reconcile_tabs(s: &AppState) {
    let pages = {
        let browser = s.browser.lock().await;
        match tokio::time::timeout(TAB_PROBE_TIMEOUT, browser.pages()).await {
            Ok(Ok(p)) => p,
            _ => return,
        }
    };
    if pages.is_empty() {
        return;
    }
    // Snapshot known targets (no CDP while holding the tabs lock).
    let known: Vec<_> = {
        let t = s.tabs.lock().await;
        t.map.values().map(|ts| ts.page.target_id().clone()).collect()
    };
    let strays: Vec<Page> = pages
        .into_iter()
        .filter(|p| !known.contains(p.target_id()))
        .collect();
    if strays.is_empty() {
        return;
    }
    // Resolve URLs before taking the tabs lock (bounded: a wedged renderer
    // must not stall tab bookkeeping).
    let mut fresh: Vec<(Page, String)> = vec![];
    for p in strays {
        let url = tokio::time::timeout(TAB_PROBE_TIMEOUT, p.url())
            .await
            .ok()
            .and_then(|r| r.ok())
            .flatten()
            .unwrap_or_default();
        fresh.push((p, url));
    }
    let mut adopted: Vec<(Page, u32, Option<String>)> = vec![];
    {
        let mut t = s.tabs.lock().await;
        for (page, url) in fresh {
            // Re-check under the lock: a concurrent reconcile may have
            // adopted this target after our snapshot.
            if t.map.values().any(|ts| ts.page.target_id() == page.target_id()) {
                continue;
            }
            // A popup belongs to the session whose tab opened it, and
            // becomes that session's current tab (foreground-open).
            let owner = page.opener_id().as_ref().and_then(|op| {
                t.map.values().find(|ts| ts.page.target_id() == op).and_then(|ts| ts.owner.clone())
            });
            let id = t.next_id;
            t.next_id += 1;
            let mut ts = TabState::new(page.clone(), url);
            ts.owner = owner.clone();
            t.map.insert(id, ts);
            match &owner {
                Some(o) => {
                    t.owner_active.insert(o.clone(), id);
                }
                None => t.active = id,
            }
            adopted.push((page, id, owner));
        }
    }
    for (page, id, owner) in adopted {
        spawn_dialog_guard(page, s.log.clone(), id);
        let who = owner.as_deref().unwrap_or("shared");
        s.push_log("open/tab", &format!("tab {id} [{who}] opened by the page (adopted)"));
        enforce_tab_cap(s, owner.as_deref(), id).await;
    }
}

#[derive(Debug, Clone, Serialize)]
struct LogEntry {
    at: String,
    action: String,
    detail: String,
}

/// Stepped zoom levels offered by the UI / CLI.
const ZOOM_LEVELS: &[f64] = &[0.5, 0.67, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5];

fn step_zoom(current: f64, dir: &str) -> f64 {
    match dir {
        "reset" => 1.0,
        "out" => ZOOM_LEVELS
            .iter()
            .copied()
            .rfind(|z| *z < current - 1e-9)
            .unwrap_or(0.5),
        _ => ZOOM_LEVELS
            .iter()
            .copied()
            .find(|z| *z > current + 1e-9)
            .unwrap_or(1.5), // "in" and anything else
    }
}

async fn apply_zoom(page: &Page, zoom: f64) {
    let js = format!("document.body && (document.body.style.zoom = {zoom})");
    let _ = page.evaluate(js.as_str()).await;
}

impl AppState {
    fn push_log(&self, action: &str, detail: &str) {
        let entry = LogEntry {
            at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            action: action.to_string(),
            detail: detail.chars().take(300).collect(),
        };
        let log = self.log.clone();
        tokio::spawn(async move {
            let mut l = log.lock().await;
            l.push(entry);
            if l.len() > 200 {
                let n = l.len() - 200;
                l.drain(..n);
            }
        });
    }

    async fn set_cursor(&self, id: u32, x: f64, y: f64, kind: &str, by: &str) {
        let by = if by == "human" { "human".into() } else { "agent".into() };
        with_tab(self, id, move |ts| {
            ts.cursor.x = x;
            ts.cursor.y = y;
            ts.cursor.kind = kind.to_string();
            ts.cursor.by = by;
            ts.cursor.at = chrono::Utc::now().timestamp_millis();
        })
        .await;
    }

    /// Record a mutating action on a tab for the UI's activity pulse.
    /// Cheap (one lock, no CDP). Call for actions that change page state —
    /// not for reads (status/snapshot/text) or high-frequency hover.
    async fn mark_action(&self, id: u32, action: &str) {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let action = action.to_string();
        with_tab(self, id, move |ts| {
            ts.last_action = action;
            ts.last_action_at = Some(now);
            ts.last_used = std::time::Instant::now();
        })
        .await;
    }
}

fn ok(msg: &str) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": true, "message": msg }))
}

fn err(msg: String) -> Json<serde_json::Value> {
    Json(serde_json::json!({ "ok": false, "error": msg }))
}

// ---------------------------------------------------------------------------
// JS-dialog guard: alert()/confirm()/prompt() used to wedge the tab (and,
// via fan-out endpoints, the whole daemon) with no recovery. Every page gets
// a background task that auto-dismisses dialogs and logs them, so automation
// can always proceed. Humans driving via `lb web --headed` see the dismissal
// in the action log.
// ---------------------------------------------------------------------------

/// Attach the auto-dismiss guard to `page`. Safe to call on every new tab.
fn spawn_dialog_guard(page: Page, log: Arc<Mutex<Vec<LogEntry>>>, tab_id: u32) {
    tokio::spawn(async move {
        use chromiumoxide::cdp::browser_protocol::page::EventJavascriptDialogOpening;
        let mut events = match page.event_listener::<EventJavascriptDialogOpening>().await {
            Ok(e) => e,
            Err(_) => return,
        };
        use futures::StreamExt;
        while let Some(ev) = events.next().await {
            let kind = format!("{:?}", ev.r#type).to_lowercase();
            // beforeunload is accepted (lets the pending navigation proceed);
            // alert/confirm/prompt are dismissed (equivalent to Cancel/Esc).
            let accept = kind.contains("beforeunload");
            let msg: String = ev.message.chars().take(200).collect();
            let params = chromiumoxide::cdp::browser_protocol::page::HandleJavaScriptDialogParams::new(accept);
            let _ = tokio::time::timeout(Duration::from_secs(5), page.execute(params)).await;
            let entry = LogEntry {
                at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                action: "dialog".into(),
                detail: format!(
                    "tab {tab_id}: auto-{} {kind} dialog: {msg}",
                    if accept { "accepted" } else { "dismissed" }
                )
                .chars()
                .take(300)
                .collect(),
            };
            let log = log.clone();
            tokio::spawn(async move {
                let mut l = log.lock().await;
                l.push(entry);
                if l.len() > 200 {
                    let n = l.len() - 200;
                    l.drain(..n);
                }
            });
        }
    });
}

// ---------------------------------------------------------------------------
// Snapshot / interaction JS
// ---------------------------------------------------------------------------

/// Snapshot collector, run once per document context:
/// `(start, max, dx, dy, label) => { elements, next, xo }`. Tags up to `max`
/// interactive elements with sequential `data-lb-ref`s from `start` (in this
/// document and its same-origin iframes), offsetting coordinates by
/// `(dx, dy)` — the frame's position in the top-level viewport. `xo` counts
/// iframes whose document is inaccessible (cross-origin): when non-zero the
/// daemon walks OOPIF sessions too (see `oopif.rs`).
const SNAPSHOT_FN: &str = r#"((start, max, dx0, dy0, label) => {
  document.querySelectorAll('[data-lb-ref]').forEach(e => e.removeAttribute('data-lb-ref'));
  // data-lb-* inside same-origin iframes is namespaced per frame so a ref
  // query can be resolved without collisions.
  try {
    document.querySelectorAll('iframe').forEach(f => {
      try {
        const d = f.contentDocument;
        if (d) d.querySelectorAll('[data-lb-ref]').forEach(e => e.removeAttribute('data-lb-ref'));
      } catch (e) { /* cross-origin: skip */ }
    });
  } catch (e) {}
  const SELECTOR = 'a, button, input, select, textarea, [role="button"], [role="link"], [role="textbox"], [onclick], summary';
  const out = [];
  let ref = start;
  let xo = 0;
  const push = (el, frame, dx, dy) => {
    if (out.length >= max) return;
    try {
      const rect = el.getBoundingClientRect();
      const style = (el.ownerDocument.defaultView || window).getComputedStyle(el);
      if (style.display === 'none' || style.visibility === 'hidden') return;
      if (rect.width === 0 && rect.height === 0 && rect.top === 0 && rect.left === 0) return;
      el.setAttribute('data-lb-ref', String(ref));
      let name = el.getAttribute('aria-label')
        || (el.innerText || '')
        || el.getAttribute('value')
        || el.getAttribute('placeholder')
        || el.getAttribute('name')
        || el.getAttribute('title')
        || '';
      name = String(name).trim().replace(/\s+/g, ' ').slice(0, 80);
      out.push({
        ref: ref,
        tag: el.tagName.toLowerCase(),
        type: el.getAttribute('type') || '',
        name: name,
        href: el.getAttribute('href') || '',
        placeholder: el.getAttribute('placeholder') || '',
        value: (el.value !== undefined ? String(el.value).slice(0, 80) : ''),
        frame: frame,
        x: Math.round((rect.left + rect.width / 2 + dx) * 10) / 10,
        y: Math.round((rect.top + rect.height / 2 + dy) * 10) / 10,
        options: (el.tagName === 'SELECT'
          ? Array.from(el.options).map(o => ({
              value: o.value,
              text: String(o.text || '').trim().replace(/\s+/g, ' ').slice(0, 40),
              selected: o.selected
            }))
          : [])
      });
      ref++;
    } catch (e) {}
  };
  document.querySelectorAll(SELECTOR).forEach(el => push(el, label, dx0, dy0));
  // Same-origin iframes: cross-origin frames throw on contentDocument access
  // and are counted in `xo` (the daemon reaches them via OOPIF sessions).
  try {
    document.querySelectorAll('iframe').forEach((f, i) => {
      try {
        const d = f.contentDocument;
        if (!d) { xo++; return; }
        const r = f.getBoundingClientRect();
        const ox = dx0 + r.left + f.clientLeft, oy = dy0 + r.top + f.clientTop;
        const sub = (label ? label + ' > ' : '') + 'iframe[' + i + ']';
        d.querySelectorAll(SELECTOR).forEach(el => push(el, sub, ox, oy));
        d.querySelectorAll('iframe').forEach(g => { try { if (!g.contentDocument) xo++; } catch (e) { xo++; } });
      } catch (e) { xo++; }
    });
  } catch (e) {}
  return { elements: out, next: ref, xo: xo };
})"#;

/// Max elements per snapshot (all frames together).
const SNAPSHOT_MAX: usize = 200;

/// Top-document snapshot call (refs from 1).
fn main_snapshot_js() -> String {
    format!("{SNAPSHOT_FN}(1, {SNAPSHOT_MAX}, 0, 0, '')")
}

/// Frame-local `(ref) => [x, y] | null`: scrolls the tagged element into
/// view (this document or a same-origin child iframe) and returns its center
/// in this frame's viewport. Used for refs inside OOPIFs.
const LOCATE_REF_JS: &str = r#"((want) => {
  const sel = '[data-lb-ref="' + want + '"]';
  const pick = () => {
    let el = document.querySelector(sel);
    if (el) return [el, null];
    for (const f of document.querySelectorAll('iframe')) {
      try { const d = f.contentDocument; const hit = d && d.querySelector(sel); if (hit) return [hit, f]; } catch (e) {}
    }
    return null;
  };
  const hit = pick();
  if (!hit) return null;
  const [el, f] = hit;
  if (f) f.scrollIntoView({ block: 'center', inline: 'center' });
  el.scrollIntoView({ block: 'center', inline: 'center' });
  const r = el.getBoundingClientRect();
  let dx = 0, dy = 0;
  if (f) { const fr = f.getBoundingClientRect(); dx = fr.left + f.clientLeft; dy = fr.top + f.clientTop; }
  return [r.left + r.width / 2 + dx, r.top + r.height / 2 + dy];
})"#;

/// `(sel, text, append) => { value } | { error }`: React-safe value set for
/// inputs/textareas (native prototype setter + input/change events). The
/// fallback when trusted text insertion didn't land inside an OOPIF.
const SET_VALUE_JS: &str = r#"((sel, text, append) => {
  let el = document.querySelector(sel);
  if (!el) for (const f of document.querySelectorAll('iframe')) { try { el = f.contentDocument && f.contentDocument.querySelector(sel); if (el) break; } catch (e) {} }
  if (!el) return { error: 'not-found' };
  if (el.isContentEditable) {
    el.focus();
    el.textContent = (append ? el.textContent : '') + text;
    el.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertText', data: text }));
    return { value: el.textContent };
  }
  if (!('value' in el)) return { error: 'not a text field' };
  const proto = Object.getPrototypeOf(el);
  const desc = Object.getOwnPropertyDescriptor(proto, 'value');
  const next = (append ? String(el.value) : '') + text;
  el.focus();
  if (desc && desc.set) desc.set.call(el, next); else el.value = next;
  el.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'insertText', data: text }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
  return { value: String(el.value) };
})"#;

/// `(sel) => string | null`: current value/text of a tagged field.
const READ_VALUE_JS: &str = r#"((sel) => {
  let el = document.querySelector(sel);
  if (!el) for (const f of document.querySelectorAll('iframe')) { try { el = f.contentDocument && f.contentDocument.querySelector(sel); if (el) break; } catch (e) {} }
  if (!el) return null;
  return 'value' in el ? String(el.value) : String(el.textContent || '');
})"#;

/// `(sel, want) => { value, text } | { error }`: choose a `<select>` option by
/// value or visible text (case-insensitive fallback) via the native setter,
/// firing input/change like a real pick — native popups never open.
const SELECT_SET_JS: &str = r#"((sel, want) => {
  let el = document.querySelector(sel);
  if (!el) for (const f of document.querySelectorAll('iframe')) { try { el = f.contentDocument && f.contentDocument.querySelector(sel); if (el) break; } catch (e) {} }
  if (!el || el.tagName !== 'SELECT') return { error: 'not a select element' };
  const wantLc = String(want).toLowerCase();
  const opt = Array.from(el.options).find(o =>
    o.value === want || o.text.trim() === want || o.value.toLowerCase() === wantLc || o.text.trim().toLowerCase() === wantLc);
  if (!opt) return { error: 'no such option: ' + want };
  const desc = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value');
  if (desc && desc.set) desc.set.call(el, opt.value); else el.value = opt.value;
  el.dispatchEvent(new Event('input', { bubbles: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
  return { value: opt.value, text: opt.text.trim() };
})"#;

/// Resolve a snapshot ref to viewport coordinates, searching the main
/// document *and* same-origin iframes. Used as the fallback when a
/// main-frame CSS lookup fails (iframe elements have their
/// `data-lb-ref` inside the frame document).
const REF_COORDS_JS: &str = r#"((want) => {
  const inDoc = (doc, dx, dy) => {
    const el = doc.querySelector('[data-lb-ref="' + want + '"]');
    if (!el) return null;
    const r = el.getBoundingClientRect();
    return [r.left + r.width / 2 + dx, r.top + r.height / 2 + dy];
  };
  const pt = inDoc(document, 0, 0);
  if (pt) return pt;
  const frames = document.querySelectorAll('iframe');
  for (let i = 0; i < frames.length; i++) {
    try {
      const d = frames[i].contentDocument;
      if (!d) continue;
      const r = frames[i].getBoundingClientRect();
      const hit = inDoc(d, r.left, r.top);
      if (hit) return hit;
    } catch (e) { /* cross-origin: skip */ }
  }
  return null;
})"#;

/// Focus the element behind a snapshot ref (main frame or same-origin
/// iframe), optionally clearing it first. Returns "ok", "not-found", or
/// an "error: …" string. Powers type/click fallbacks for framed elements.
const FOCUS_REF_JS: &str = r#"((want, clear) => {
  const inDoc = (doc) => doc.querySelector('[data-lb-ref="' + want + '"]');
  let el = inDoc(document);
  if (!el) {
    const frames = document.querySelectorAll('iframe');
    for (let i = 0; i < frames.length; i++) {
      try {
        const d = frames[i].contentDocument;
        if (!d) continue;
        el = inDoc(d);
        if (el) break;
      } catch (e) { /* cross-origin: skip */ }
    }
  }
  if (!el) return 'not-found';
  try {
    el.scrollIntoView({ block: 'center' });
    el.focus();
    if (clear && 'value' in el) {
      el.value = '';
      el.dispatchEvent(new Event('input', { bubbles: true }));
      el.dispatchEvent(new Event('change', { bubbles: true }));
    }
    return 'ok';
  } catch (e) { return 'error: ' + e; }
})"#;

/// Presence probe for `lb wait`: true when the target exists. Accepts a
/// snapshot ref ("12"), a `css=` selector, or plain CSS.
const WAIT_PROBE_PREFIX: &str = r#"((target) => {
  let sel = target.trim();
  if (!sel.startsWith('css=')) {
    if (/^\d+$/.test(sel)) sel = '[data-lb-ref="' + sel + '"]';
  } else {
    sel = sel.slice(4);
  }
  let xo = 0;
  if (document.querySelector(sel)) return { hit: true, xo: 0 };
  const frames = document.querySelectorAll('iframe');
  for (let i = 0; i < frames.length; i++) {
    try {
      const d = frames[i].contentDocument;
      if (!d) { xo++; continue; }
      if (d.querySelector(sel)) return { hit: true, xo: 0 };
    } catch (e) { xo++; }
  }
  return { hit: false, xo: xo };
})"#;

/// Resolve a CLI target to a CSS selector.
/// - `css:.foo` -> `.foo`
/// - `12`       -> `[data-lb-ref="12"]` (requires a fresh snapshot first)
/// - anything else -> treated as CSS selector
fn target_to_selector(target: &str) -> String {
    let t = target.trim();
    if let Some(rest) = t.strip_prefix("css=") {
        return rest.to_string();
    }
    if t.parse::<u32>().is_ok() {
        return format!("[data-lb-ref=\"{t}\"]");
    }
    t.to_string()
}

async fn page_url(page: &Page) -> String {
    page.url().await.unwrap_or(None).unwrap_or_default()
}

async fn page_title(page: &Page) -> String {
    page.get_title().await.unwrap_or(None).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// API handlers
// ---------------------------------------------------------------------------

/// `?tab=N` query shared by GET endpoints (default: active tab).
#[derive(Deserialize)]
struct TabQuery {
    #[serde(default)]
    tab: Option<u32>,
}

async fn api_viewport_stream(State(s): State<AppState>, Query(q): Query<TabQuery>) -> impl IntoResponse {
    let (tab_id, page) = match tab_page(&s, q.tab).await {
        Ok(tab) => tab,
        Err(e) => return (StatusCode::NOT_FOUND, format!("{e:#}")).into_response(),
    };
    let mut tabs = s.tabs.lock().await;
    let Some(tab) = tabs.map.get_mut(&tab_id).filter(|tab| tab.page.target_id() == page.target_id()) else {
        return (StatusCode::NOT_FOUND, "tab changed").into_response();
    };
    let body = tab.view_stream.subscribe(page, s.stream_shutdown.clone());
    ([
        (header::CONTENT_TYPE, "application/x-lb-frames"),
        (header::CACHE_CONTROL, "no-store, no-transform"),
        (header::HeaderName::from_static("x-accel-buffering"), "no"),
    ], body).into_response()
}

#[derive(Deserialize)]
struct ViewportFrameQuery {
    #[serde(default)]
    tab: Option<u32>,
    /// Last frame number the viewer has; answers with the next newer one.
    #[serde(default)]
    after: u64,
    /// Low-data viewer: capture drops to the low profile while every viewer
    /// of the tab is low.
    #[serde(default)]
    low: bool,
}

/// Viewer-paced frames: each response is one JPEG newer than `after`, or
/// `204` after a quiet wait. The viewer only asks again once it got the
/// previous frame, so frames never queue on a slow link. Every response
/// carries `x-lb-frame-api` so clients can tell this route from an older
/// daemon's 404 and fall back to `/api/viewport-stream`.
async fn api_viewport_frame(State(s): State<AppState>, Query(q): Query<ViewportFrameQuery>) -> axum::response::Response {
    const API: (header::HeaderName, &str) = (header::HeaderName::from_static("x-lb-frame-api"), "1");
    let (tab_id, page) = match tab_page(&s, q.tab).await {
        Ok(tab) => tab,
        Err(e) => return (StatusCode::NOT_FOUND, [API], format!("{e:#}")).into_response(),
    };
    let pull = {
        let mut tabs = s.tabs.lock().await;
        let Some(tab) = tabs.map.get_mut(&tab_id).filter(|tab| tab.page.target_id() == page.target_id()) else {
            return (StatusCode::NOT_FOUND, [API], "tab changed").into_response();
        };
        tab.view_stream.pull(page, s.stream_shutdown.clone(), q.after, q.low)
    };
    match pull.await {
        crate::viewport_stream::Pull::Frame(frame) => {
            let mut hm = axum::http::HeaderMap::new();
            hm.insert(header::CONTENT_TYPE, header::HeaderValue::from_static("image/jpeg"));
            hm.insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store, no-transform"));
            hm.insert(API.0.clone(), header::HeaderValue::from_static("1"));
            hm.insert(header::HeaderName::from_static("x-lb-frame-seq"), frame.seq.into());
            hm.insert(
                header::HeaderName::from_static("x-lb-frame-profile"),
                header::HeaderValue::from_static(if frame.low { "low" } else { "full" }),
            );
            (hm, frame.jpeg()).into_response()
        }
        crate::viewport_stream::Pull::Unchanged => (StatusCode::NO_CONTENT, [API]).into_response(),
        crate::viewport_stream::Pull::Gone => (StatusCode::GONE, [API], "capture ended").into_response(),
    }
}

async fn api_status(
    State(s): State<AppState>,
    Query(q): Query<TabQuery>,
) -> Json<serde_json::Value> {
    // Adopt page-opened tabs first so the live view follows target=_blank links.
    reconcile_tabs(&s).await;
    // Even a session with no tab yet must learn about the user lock.
    let (tab_id, page) = match tab_page(&s, q.tab).await {
        Ok(x) => x,
        Err(e) => {
            let locked = s.user_lock.is_locked();
            let error = if locked { format!("locked: true — {LOCKED_MSG} ({e:#})") } else { format!("{e:#}") };
            return Json(serde_json::json!({ "ok": false, "error": error, "locked": locked }));
        }
    };
    // Bounded reads: a wedged renderer must not hang even the status call.
    // Falls back to the last known URL so status stays useful.
    let url = match tokio::time::timeout(TAB_PROBE_TIMEOUT, page.url()).await {
        Ok(Ok(Some(u))) => u,
        _ => s.tabs.lock().await.map.get(&tab_id).map(|ts| ts.last_url.clone()).unwrap_or_default(),
    };
    let title = match tokio::time::timeout(TAB_PROBE_TIMEOUT, page.get_title()).await {
        Ok(Ok(Some(t))) => t,
        _ => String::new(),
    };
    let t = s.tabs.lock().await;
    let ts = t.map.get(&tab_id).unwrap();
    Json(serde_json::json!({
        "ok": true,
        "tab": tab_id,
        "active": tab_id == t.active,
        "url": url,
        "title": title,
        "handover": ts.handover,
        "zoom": ts.zoom,
        "viewport": ts.viewport,
        "cursor": ts.cursor,
        "locked": s.user_lock.is_locked(),
    }))
}

#[derive(Deserialize)]
struct OpenReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    url: String,
    /// Deprecated no-op: reusing the current tab is now the default.
    #[serde(default)]
    #[allow(dead_code)]
    here: bool,
    /// Open a new tab instead of navigating the current one.
    #[serde(default)]
    new_tab: bool,
}
/// Omnibox-style normalization: full URLs pass through, bare domains get
/// https://, and anything else becomes a Google search.
fn normalize_open_url(input: &str) -> Result<String, String> {
    let t = input.trim();
    if t.is_empty() {
        return Err("empty url".into());
    }
    // Anything with whitespace is free text, never a URL — even when it
    // contains "://" (e.g. `ht!tp://bad url`). The old code passed such
    // input straight to `page.goto`, which hung until the client timed out.
    if t.contains("://") {
        if t.chars().any(|c| c.is_whitespace()) {
            return Ok(format!("https://www.google.com/search?q={}", urlencode_query(t)));
        }
        let scheme = t.split("://").next().unwrap_or("");
        let scheme_ok =
            !scheme.is_empty() && scheme.chars().all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.');
        if !scheme_ok {
            return Err(format!(
                "malformed URL {t:?} — scheme {scheme:?} is invalid (need e.g. https://…)"
            ));
        }
        return Ok(t.to_string());
    }
    if t.starts_with("about:") || t.starts_with("data:") || t.starts_with("file:") {
        if t.chars().any(|c| c.is_whitespace()) {
            return Err(format!("malformed URL {t:?} — URLs cannot contain spaces"));
        }
        return Ok(t.to_string());
    }
    let single_token = !t.chars().any(|c| c.is_whitespace());
    if single_token && (t.contains('.') || t.starts_with("localhost") || t.contains(':')) {
        // `host:port` without a scheme still navigates; anything with a
        // colon that isn't host:port-shaped is almost certainly a typo.
        if t.contains(':') && !t.starts_with("localhost") {
            let parts: Vec<&str> = t.split(':').collect();
            let host_ok = !parts[0].is_empty() && parts.len() == 2 && !parts[1].is_empty();
            if !host_ok {
                return Err(format!("malformed URL {t:?} — did you mean https://{t}?"));
            }
        }
        return Ok(format!("https://{t}"));
    }
    Ok(format!("https://www.google.com/search?q={}", urlencode_query(t)))
}

fn urlencode_query(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Create a page for `me`: in the session's private browser context when
/// it asked for isolation, else in the shared (default) context.
async fn new_session_page(s: &AppState, me: &Session, url: &str) -> Result<Page, String> {
    use chromiumoxide::cdp::browser_protocol::target::{CreateBrowserContextParams, CreateTargetParams};
    let browser = s.browser.lock().await;
    let ctx = match (&me.id, me.isolated) {
        (Some(o), true) => {
            let existing = s.tabs.lock().await.contexts.get(o).cloned();
            match existing {
                Some(c) => Some(c),
                None => {
                    let c = tokio::time::timeout(CDP_TIMEOUT, browser.create_browser_context(CreateBrowserContextParams::default()))
                        .await
                        .map_err(|_| "creating an isolated browser context timed out".to_string())?
                        .map_err(|e| format!("creating an isolated browser context failed: {e:#}"))?;
                    s.tabs.lock().await.contexts.insert(o.clone(), c.clone());
                    Some(c)
                }
            }
        }
        _ => None,
    };
    let mut params = CreateTargetParams::new(url.to_string());
    params.browser_context_id = ctx;
    match tokio::time::timeout(CDP_TIMEOUT, browser.new_page(params)).await {
        Ok(Ok(p)) => Ok(p),
        Ok(Err(e)) => Err(friendly_cdp_error(s.port, "new tab failed", e)),
        Err(_) => Err(format!(
            "new tab timed out after {}s — the browser may be wedged (a JS dialog blocks it?); check `lb log`",
            CDP_TIMEOUT.as_secs()
        )),
    }
}

/// Keep each session (and the shared bucket) at most `max_tabs` tabs:
/// close the least recently used ones, never `keep`, a tab in handover, or
/// the UI's active shared tab.
async fn enforce_tab_cap(s: &AppState, owner: Option<&str>, keep: u32) {
    let victims: Vec<u32> = {
        let t = s.tabs.lock().await;
        let mut mine: Vec<(&u32, &TabState)> =
            t.map.iter().filter(|(_, ts)| ts.owner.as_deref() == owner).collect();
        if mine.len() <= s.max_tabs {
            return;
        }
        let excess = mine.len() - s.max_tabs;
        mine.sort_by_key(|(_, ts)| ts.last_used);
        mine.into_iter()
            .filter(|(id, ts)| **id != keep && !ts.handover.active && !(owner.is_none() && **id == t.active))
            .take(excess)
            .map(|(id, _)| *id)
            .collect()
    };
    for id in victims {
        let who = owner.unwrap_or("shared");
        if let Ok(m) = close_tab_id(s, id).await {
            s.push_log("close/cap", &format!("{m} — over {} tabs for [{who}]", s.max_tabs));
        }
    }
}

/// Background reaper: close tabs nobody touched for `tab_idle` (agents
/// that crashed without disconnecting, forgotten popups). The UI's active
/// shared tab and tabs in handover are kept.
fn spawn_idle_reaper(s: AppState) {
    if s.tab_idle.is_zero() {
        return;
    }
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            // The user is driving by hand: never yank a tab away mid-use.
            if s.user_lock.is_locked() {
                continue;
            }
            let victims: Vec<u32> = {
                let t = s.tabs.lock().await;
                t.map
                    .iter()
                    .filter(|(id, ts)| {
                        ts.last_used.elapsed() > s.tab_idle
                            && !ts.handover.active
                            && !(ts.owner.is_none() && **id == t.active)
                    })
                    .map(|(id, _)| *id)
                    .collect()
            };
            for id in victims {
                if let Ok(m) = close_tab_id(&s, id).await {
                    s.push_log("close/idle", &format!("{m} — idle > {}s", s.tab_idle.as_secs()));
                }
            }
        }
    });
}

#[derive(Deserialize, Default)]
struct SessionCloseReq {
    /// Session to end (default: the requesting session's header).
    #[serde(default)]
    session: Option<String>,
}
/// End an agent session (`lb mcp` calls this when its client disconnects).
/// Its tabs are handed to the shared bucket, kept open: an agent often
/// stops to let the user sign in, and closing the tab would throw the login
/// away. The idle reaper still reclaims them. Tabs in an isolated context
/// (the context dies with the session) or with `--close-on-disconnect`
/// are closed instead.
async fn api_session_close(State(s): State<AppState>, body: Option<Json<SessionCloseReq>>) -> Json<serde_json::Value> {
    let me = current_session().id;
    let Some(session) = body.and_then(|b| b.0.session).or(me.clone()) else {
        return err("no session given (X-LB-Session header or {\"session\": ...})".into());
    };
    if me.is_some() && me.as_deref() != Some(session.as_str()) {
        return err(format!("can't end another agent session ({session})"));
    }
    let isolated = s.tabs.lock().await.contexts.contains_key(&session);
    let (closing, kept) = if isolated || s.close_on_disconnect {
        let t = s.tabs.lock().await;
        let ids: Vec<u32> = t.map.iter().filter(|(_, ts)| ts.owner.as_deref() == Some(session.as_str())).map(|(id, _)| *id).collect();
        (ids, 0)
    } else {
        // Blank tabs (new_tab never navigated) hold no login worth keeping:
        // close them instead of parking empty tabs in the shared bucket
        // for the whole idle window.
        let owned: Vec<(u32, Page)> = {
            let t = s.tabs.lock().await;
            t.map
                .iter()
                .filter(|(_, ts)| ts.owner.as_deref() == Some(session.as_str()) && !ts.handover.active)
                .map(|(id, ts)| (*id, ts.page.clone()))
                .collect()
        };
        let mut blank = Vec::new();
        for (id, page) in owned {
            if let Ok(url) = tokio::time::timeout(TAB_PROBE_TIMEOUT, page_url(&page)).await {
                if is_blank_url(&url) {
                    blank.push(id);
                }
            }
        }
        let mut t = s.tabs.lock().await;
        for id in &blank {
            if let Some(ts) = t.map.get_mut(id) {
                ts.owner = None;
            }
        }
        (blank, release_session_tabs(&mut t, &session))
    };
    let n = closing.len();
    for id in closing {
        let _ = close_tab_id(&s, id).await;
    }
    let ctx = {
        let mut t = s.tabs.lock().await;
        t.owner_active.remove(&session);
        t.contexts.remove(&session)
    };
    if let Some(c) = ctx {
        let browser = s.browser.lock().await;
        let _ = tokio::time::timeout(Duration::from_secs(5), browser.dispose_browser_context(c)).await;
    }
    s.push_log("session/close", &format!("[{session}] closed {n} tab(s), kept {kept} as shared"));
    Json(serde_json::json!({ "ok": true, "session": session, "closed": n, "kept": kept }))
}

/// A tab that never left the start page (nothing to preserve on disconnect).
fn is_blank_url(url: &str) -> bool {
    let u = url.trim().trim_end_matches('/');
    u.is_empty()
        || u == "about:blank"
        || u == DEFAULT_START_URL.trim_end_matches('/')
        || u == "chrome://newtab"
}

#[cfg(test)]
mod blank_url_tests {
    use super::is_blank_url;
    #[test]
    fn blank_urls() {
        for u in ["", "about:blank", "chrome://new-tab-page/", "chrome://new-tab-page", "chrome://newtab/"] {
            assert!(is_blank_url(u), "{u}");
        }
        for u in ["https://example.com/", "chrome://settings/", "about:blank#x"] {
            assert!(!is_blank_url(u), "{u}");
        }
    }
}

/// Hand every tab `session` owns to the shared bucket, restarting their
/// idle clocks so the reaper gives the user the full idle window.
fn release_session_tabs(t: &mut Tabs, session: &str) -> usize {
    let mut n = 0;
    for ts in t.map.values_mut() {
        if ts.owner.as_deref() == Some(session) {
            ts.owner = None;
            ts.last_used = std::time::Instant::now();
            n += 1;
        }
    }
    n
}

// ---------------------------------------------------------------------------
// User lock
// ---------------------------------------------------------------------------

/// Error every agent-control call gets while the user holds the lock.
const LOCKED_MSG: &str = "Browser is locked by the user, who is controlling it manually. \
Do not retry in a loop; wait until the user unlocks it (check `status`, which reports locked: true/false), \
or ask the user to unlock it (Unlock button in the live-browser web UI).";

/// Header the bundled web UI sends on every API call. Its absence (or an
/// `X-LB-Session` header, which only agents send) marks an agent request.
const UI_CLIENT_HEADER: &str = "x-lb-client";

/// The UI's Lock/Unlock state. In memory only: a daemon restart starts
/// unlocked (the user who locked it is no longer mid-gesture by then, and a
/// stale persisted lock would silently wedge every agent).
#[derive(Clone, Default)]
struct UserLock(Arc<std::sync::atomic::AtomicBool>);

impl UserLock {
    fn is_locked(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn set(&self, locked: bool) {
        self.0.store(locked, std::sync::atomic::Ordering::SeqCst);
    }
}

/// POST routes that never change the page or browser, so agents keep them
/// while locked. Everything else that isn't a GET is blocked by default —
/// a newly added route is gated unless someone deliberately lists it here.
/// - wait/text/html: pure reads (agents can watch the user's progress).
/// - handover/request: only posts a message to the UI banner, letting an
///   agent ask the user for something (e.g. to unlock) without retrying.
/// - record: passive frame capture (recording the user driving is a key use).
const LOCK_EXEMPT_POSTS: &[&str] = &["/api/wait", "/api/text", "/api/html", "/api/handover/request", "/api/record"];

/// Is this request from the user's web UI (as opposed to an agent: MCP,
/// CLI, raw HTTP)? Agent sessions always carry `X-LB-Session`, which wins.
fn is_ui_request(h: &axum::http::HeaderMap) -> bool {
    h.get("x-lb-session").is_none()
        && h.get(UI_CLIENT_HEADER).and_then(|v| v.to_str().ok()).is_some_and(|v| v.eq_ignore_ascii_case("ui"))
}

/// Would this request be refused under the lock? Pure, for the middleware
/// and tests. `/api/lock` itself is UI-only regardless of lock state.
fn lock_blocks(method: &axum::http::Method, path: &str, ui: bool, locked: bool) -> bool {
    if ui {
        return false;
    }
    if path == "/api/lock" {
        return method != axum::http::Method::GET;
    }
    if !locked || !path.starts_with("/api/") {
        return false;
    }
    let read = matches!(*method, axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS);
    !read && !LOCK_EXEMPT_POSTS.contains(&path)
}

/// The one central gate: every `/api/*` route passes through here, so no
/// agent path (MCP tool, CLI command, raw HTTP) can drive the browser — or
/// unlock it — while the user holds the lock.
async fn user_lock_gate(
    State(lock): State<UserLock>,
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let ui = is_ui_request(req.headers());
    let locked = lock.is_locked();
    if !lock_blocks(req.method(), req.uri().path(), ui, locked) {
        return next.run(req).await;
    }
    let msg = if req.uri().path() == "/api/lock" {
        "Only the user can lock or unlock the browser, from the live-browser web UI. Agents cannot change the lock."
    } else {
        LOCKED_MSG
    };
    // 200 + `ok:false`, the API's usual error shape: MCP and CLI clients
    // surface `error` verbatim as a tool error.
    Json(serde_json::json!({ "ok": false, "locked": locked, "error": msg })).into_response()
}

#[derive(Deserialize)]
struct LockReq {
    locked: bool,
}
/// `GET /api/lock` → state; `POST /api/lock {"locked": bool}` → set it
/// (the gate admits only the web UI here).
async fn api_lock(State(lock): State<UserLock>, body: Option<Json<LockReq>>) -> Json<serde_json::Value> {
    if let Some(Json(b)) = body {
        lock.set(b.locked);
        tracing::info!("user lock {}", if b.locked { "ON" } else { "off" });
    }
    Json(serde_json::json!({ "ok": true, "locked": lock.is_locked() }))
}

/// Read `X-LB-Session` / `X-LB-Isolated` and run the request inside that
/// session scope (see [`SESSION`]).
async fn session_scope(
    req: axum::http::Request<axum::body::Body>,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let h = req.headers();
    let id = h
        .get("x-lb-session")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().chars().filter(|c| !c.is_control()).take(80).collect::<String>())
        .filter(|v| !v.is_empty());
    let isolated = h.get("x-lb-isolated").and_then(|v| v.to_str().ok()).is_some_and(|v| v == "1" || v == "true");
    SESSION.scope(Session { id, isolated }, next.run(req)).await
}

async fn api_open(State(s): State<AppState>, Json(b): Json<OpenReq>) -> Json<serde_json::Value> {
    let input = b.url.trim().to_string();
    if input.is_empty() {
        return err("empty url".into());
    }
    let url = match normalize_open_url(&input) {
        Ok(u) => u,
        Err(e) => return err(e),
    };
    // Default: navigate the current tab in place (the session's own tab
    // for agents, the active tab otherwise). A new tab only when asked
    // (`new_tab`) or when an agent session has no tab yet — opening a tab
    // per call is what used to leak dozens of renderers per agent session.
    let me = current_session();
    let tab_sel = match (b.tab, b.new_tab) {
        (Some(id), _) => Some(id),
        (None, true) => None,
        (None, false) => match &me.id {
            Some(o) => {
                let t = s.tabs.lock().await;
                t.owner_active.get(o).copied().filter(|id| t.map.contains_key(id))
            }
            None => Some(s.tabs.lock().await.active),
        },
    };
    let (tab_id, page) = match tab_sel {
        Some(id) => tab!(&s, Some(id)),
        None => {
            // Blank first, then one goto in open_navigate: creating the tab at
            // `url` and then goto-ing it again loaded every page twice, and a
            // `#fragment` URL hung the second (same-document) goto 3×25s.
            let new_page = match new_session_page(&s, &me, "about:blank").await {
                Ok(p) => p,
                Err(e) => return err(e),
            };
            // Scope the lock: it must be released before open_navigate,
            // which locks again (holding it across the call deadlocks).
            let id = {
                let mut t = s.tabs.lock().await;
                let id = t.next_id;
                t.next_id += 1;
                let mut ts = TabState::new(new_page.clone(), "about:blank".into());
                ts.owner = me.id.clone();
                t.map.insert(id, ts);
                match &me.id {
                    Some(o) => {
                        t.owner_active.insert(o.clone(), id);
                        // Follow in the live view unless the human is
                        // watching another agent's tab.
                        let watching_agent = t.map.get(&t.active).is_some_and(|x| x.owner.is_some());
                        if !watching_agent {
                            t.active = id;
                        }
                    }
                    None => t.active = id,
                }
                id
            };
            let who = me.id.as_deref().unwrap_or("shared");
            s.push_log("open/tab", &format!("tab {id} [{who}] <- {url}"));
            spawn_dialog_guard(new_page.clone(), s.log.clone(), id);
            enforce_tab_cap(&s, me.id.as_deref(), id).await;
            return open_navigate(&s, id, new_page, &url).await;
        }
    };
    s.push_log("open", &format!("tab {tab_id} <- {url}"));
    open_navigate(&s, tab_id, page, &url).await
}

/// Return the canonical destination when only the fragment can change.
fn fragment_destination(current: &str, target: &str) -> Option<reqwest::Url> {
    if !target.contains('#') || !healthy_url(current) {
        return None;
    }
    let current = reqwest::Url::parse(current).ok()?;
    let target = reqwest::Url::parse(target).ok()?;
    let (target_base, _) = target.as_str().split_once('#')?;
    let current_base = current.as_str().split('#').next().unwrap_or_default();
    (current_base == target_base).then_some(target)
}

fn healthy_url(url: &str) -> bool {
    !url.is_empty() && !url.starts_with("chrome-error:")
}

/// chromiumoxide's goto already waits for the navigation's load lifecycle.
/// Read the committed URL after it resolves, including any server redirect.
async fn navigate_loaded(page: &Page, url: &str, before: &str) -> Result<String, String> {
    tokio::time::timeout(NAVIGATION_TIMEOUT, async {
        let goto = page.goto(url).await;
        let landed = page_url(page).await;
        match goto {
            Ok(_) if healthy_url(&landed) => Ok(landed),
            Ok(_) => Err(format!("no healthy document after navigating to {url}")),
            // A reported network change can coincide with a completed load.
            // An unchanged URL may still be the previous document.
            Err(chromiumoxide::error::CdpError::ChromeMessage(ref e))
                if e.contains("ERR_NETWORK_CHANGED")
                    && !before.is_empty()
                    && landed != before
                    && healthy_url(&landed) => Ok(landed),
            Err(e) => Err(format!("{e:#}")),
        }
    })
    .await
    .map_err(|_| "goto timed out after 25s".to_string())?
}

/// Save the actual destination for reload recovery and refresh the reaper
/// clock. Confirm the tab still points to this target after a browser reset.
async fn record_navigation(s: &AppState, tab_id: u32, page: &Page, landed: &str) -> Option<f64> {
    let mut tabs = s.tabs.lock().await;
    let ts = tabs.map.get_mut(&tab_id)?;
    if ts.page.target_id() != page.target_id() {
        return None;
    }
    ts.last_url = landed.to_string();
    ts.last_used = std::time::Instant::now();
    Some(ts.zoom)
}

/// Shared goto-with-retry used by open (new or existing tab).
async fn open_navigate(s: &AppState, tab_id: u32, page: Page, url: &str) -> Json<serde_json::Value> {
    s.mark_action(tab_id, "open").await;
    // Preserve the existing blank-tab acknowledgement, including on a tab
    // that is already open. Its recovery URL should reflect the real page.
    if url == "about:blank" {
        return Json(serde_json::json!({ "ok": true, "tab": tab_id,
            "message": format!("tab {tab_id}: blank tab ready") }));
    }
    // The network here can flap (VPN/tailscale), so retry transient failures.
    let mut last_err = String::new();
    for attempt in 1..=3 {
        let before = tokio::time::timeout(TAB_PROBE_TIMEOUT, page_url(&page))
            .await.unwrap_or_default();
        let fragment = fragment_destination(&before, url);
        // Chrome may emit no navigation event when the fragment is already
        // current. Changed fragments go through CDP, including data URLs,
        // where Chrome can block a script's location assignment.
        let navigation = if fragment.as_ref().is_some_and(|target| target.as_str() == before) {
            Ok(before)
        } else {
            navigate_loaded(&page, url, &before).await
        };
        match navigation {
            Ok(landed) => {
                let zoom = record_navigation(s, tab_id, &page, &landed).await;
                if fragment.is_some() {
                    return Json(serde_json::json!({ "ok": true, "tab": tab_id,
                        "message": format!("tab {tab_id}: opened {url} (same-document)") }));
                }
                // New documents reset zoom. Restore the tab's stored level.
                if let Some(zoom) = zoom {
                    let _ = tokio::time::timeout(TAB_PROBE_TIMEOUT, apply_zoom(&page, zoom)).await;
                }
                let note = if attempt > 1 { format!(" (after {attempt} attempts)") } else { String::new() };
                return Json(serde_json::json!({ "ok": true, "tab": tab_id,
                    "message": format!("tab {tab_id}: opened {url} (now at {landed}){note}") }));
            }
            Err(e) => last_err = e,
        }
        s.push_log("open/retry", &format!("attempt {attempt}: {last_err}"));
        if attempt < 3 {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    err(format!("goto failed after 3 attempts (network flapping?): {last_err}"))
}

/// Budget for discovering + snapshotting cross-origin iframes.
const OOPIF_TIMEOUT: Duration = Duration::from_secs(10);

/// Result of a full snapshot: top document + same-origin iframes + OOPIFs.
struct Snap {
    elements: Vec<serde_json::Value>,
    /// Attached cross-origin frames (None when the page has none).
    oopifs: Option<crate::oopif::Oopifs>,
}

impl Snap {
    /// OOPIF index owning a numeric ref target (None for main-frame refs).
    fn oopif_owner(&self, target: &str) -> Option<(usize, u32)> {
        let r = target.trim().parse::<u32>().ok()?;
        let o = self.oopifs.as_ref()?;
        crate::oopif::owner_of(&o.frames, r).map(|i| (i, r))
    }
}

/// Tag and collect interactive elements across the top document, its
/// same-origin iframes and every cross-origin (OOPIF) iframe. Refs are one
/// sequence: main frame first, then OOPIFs in discovery (DFS) order.
async fn snapshot_all(s: &AppState, page: &Page) -> Result<Snap, String> {
    let js = main_snapshot_js();
    let v: serde_json::Value = match tokio::time::timeout(CDP_TIMEOUT, page.evaluate(js.as_str())).await {
        Ok(Ok(eval)) => eval.into_value().map_err(|e| format!("decode snapshot failed: {e:#}"))?,
        Ok(Err(e)) => return Err(friendly_cdp_error(s.port, "snapshot failed (page still loading?)", e)),
        Err(_) => return Err(format!("snapshot timed out after {}s", CDP_TIMEOUT.as_secs())),
    };
    let mut elements = v.get("elements").and_then(|e| e.as_array()).cloned().unwrap_or_default();
    let next = v.get("next").and_then(|n| n.as_u64()).unwrap_or(1) as u32;
    if v.get("xo").and_then(|n| n.as_u64()).unwrap_or(0) == 0 {
        return Ok(Snap { elements, oopifs: None });
    }
    let oopifs = match attach_oopifs(s, page).await {
        Some(mut o) => {
            let budget = SNAPSHOT_MAX.saturating_sub(elements.len());
            match tokio::time::timeout(OOPIF_TIMEOUT, o.snapshot(SNAPSHOT_FN, next, budget)).await {
                Ok(more) => elements.extend(more),
                Err(_) => tracing::warn!("cross-origin iframe snapshot timed out"),
            }
            Some(o)
        }
        None => None,
    };
    Ok(Snap { elements, oopifs })
}

/// Open a private CDP connection and attach to the tab's OOPIFs.
async fn attach_oopifs(s: &AppState, page: &Page) -> Option<crate::oopif::Oopifs> {
    let ws = s.browser.lock().await.websocket_address().clone();
    let target = page.target_id().as_ref().to_string();
    match tokio::time::timeout(OOPIF_TIMEOUT, crate::oopif::discover(&ws, &target)).await {
        Ok(Ok(o)) if !o.frames.is_empty() => Some(o),
        Ok(Ok(_)) => None,
        Ok(Err(e)) => {
            tracing::debug!("cross-origin iframe discovery failed: {e}");
            None
        }
        Err(_) => {
            tracing::warn!("cross-origin iframe discovery timed out");
            None
        }
    }
}

/// Top-level viewport point of OOPIF ref `r` (scrolled into view).
async fn oopif_point(o: &mut crate::oopif::Oopifs, idx: usize, r: u32) -> Result<(f64, f64), String> {
    match tokio::time::timeout(OOPIF_TIMEOUT, o.element_point(idx, LOCATE_REF_JS, r)).await {
        Ok(res) => res,
        Err(_) => Err("timed out locating element inside cross-origin iframe".into()),
    }
}

/// Click (single/double/right) at a top-level viewport point.
async fn click_point(page: &Page, kind: &str, point: chromiumoxide::layout::Point) -> Result<(), String> {
    if kind == "double" {
        page.click_with(point, chromiumoxide::types::ClickOptions::builder().click_count(2).build())
            .await
            .map(|_| ())
            .map_err(|e| format!("{e:#}"))
    } else if kind == "right" {
        right_click_point(page, point).await
    } else {
        page.click(point).await.map(|_| ()).map_err(|e| format!("{e:#}"))
    }
}

async fn api_snapshot(
    State(s): State<AppState>,
    Query(q): Query<TabQuery>,
) -> Json<serde_json::Value> {
    let (tab_id, page) = tab!(&s, q.tab);
    let url = page_url(&page).await;
    let title = page_title(&page).await;
    match snapshot_all(&s, &page).await {
        Ok(snap) => {
            let mut out = serde_json::json!({
                "ok": true, "tab": tab_id, "url": url, "title": title, "elements": snap.elements,
                "hint": "click with `lb click <ref>`, type with `lb type <ref> <text>`. Re-run snapshot after navigation."
            });
            if let Some(o) = &snap.oopifs {
                out["frames"] = o
                    .frames
                    .iter()
                    .enumerate()
                    .map(|(i, f)| serde_json::json!({
                        "frame": crate::oopif::frame_label(i, &f.url), "url": f.url,
                        "offset": [f.offset.0, f.offset.1],
                        "refs": if f.ref_count > 0 { serde_json::json!([f.first_ref, f.first_ref + f.ref_count - 1]) } else { serde_json::Value::Null },
                    }))
                    .collect();
            }
            Json(out)
        }
        Err(e) if e.contains("timed out") => err(format!(
            "snapshot timed out after {}s — the page may be stuck (heavy load, infinite loop). Try `lb reload --tab {tab_id}` (global --tab flag) or `lb eval` instead",
            CDP_TIMEOUT.as_secs()
        )),
        Err(e) => err(e),
    }
}

/// Stable, dependency-free 64-bit FNV-1a hash of screenshot bytes.
/// Used as the ETag / `?have=` value for conditional screenshot requests.
/// (std's DefaultHasher is not stable across processes; FNV-1a is.)
fn image_hash(bytes: &[u8]) -> String {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut h = OFFSET;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(PRIME);
    }
    format!("{h:016x}")
}

/// Strip `W/`, quotes and whitespace so `If-None-Match: "abc"` matches `abc`.
fn normalize_etag_value(s: &str) -> &str {
    let s = s.trim();
    let s = s.strip_prefix("W/").unwrap_or(s);
    s.trim_matches('"').trim()
}

#[derive(Deserialize)]
struct ScreenshotQuery {
    #[serde(default)]
    tab: Option<u32>,
    /// Client's last image hash (from `ETag` / `X-Image-Hash`). When it
    /// matches the freshly captured frame the server replies `304` with no
    /// body instead of re-sending ~47kB of JPEG.
    #[serde(default)]
    have: Option<String>,
    /// Low-data viewer: a smaller re-encoded JPEG. It never replaces the
    /// recorded screenshot size that image-space clicks rely on.
    #[serde(default)]
    low: bool,
}

/// Fit within 960x720 and re-encode at quality 40 (low-data fallback).
fn low_data_jpeg(bytes: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Jpeg).ok()?;
    let img = if img.width() > 960 || img.height() > 720 {
        img.resize(960, 720, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 40).encode_image(&img.to_rgb8()).ok()?;
    Some(out)
}

async fn api_screenshot(
    State(s): State<AppState>,
    headers: axum::http::HeaderMap,
    Query(q): Query<ScreenshotQuery>,
) -> impl IntoResponse {
    let (tab_id, page) = match tab_page(&s, q.tab).await {
        Ok(x) => x,
        Err(e) => {
            return (
                StatusCode::NOT_FOUND,
                [(header::CONTENT_TYPE, "text/plain")],
                format!("{e:#}").into_bytes(),
            )
                .into_response()
        }
    };
    // Never let a slow screenshot pile up: the UI polls every ~2s, so fail
    // fast (the UI just retries on the next tick).
    let params = chromiumoxide::page::ScreenshotParams::builder()
        .format(chromiumoxide::cdp::browser_protocol::page::CaptureScreenshotFormat::Jpeg)
        .quality(70)
        .build();
    let shot = tokio::time::timeout(Duration::from_secs(10), page.screenshot(params)).await;
    match shot {
        Ok(Ok(bytes)) => {
            let bytes = match q.low {
                true => tokio::task::spawn_blocking(move || low_data_jpeg(&bytes).unwrap_or(bytes)).await.unwrap_or_default(),
                false => bytes,
            };
            let img = match crate::screenshot::validate_with_dimensions(&bytes) {
                Ok(img) => img,
                Err(e) => return (
                    StatusCode::BAD_GATEWAY,
                    [(header::CONTENT_TYPE, "text/plain"), (header::CACHE_CONTROL, "no-store")],
                    format!("invalid browser screenshot: {e:#}").into_bytes(),
                ).into_response(),
            };
            let vp = {
                let mut tabs = s.tabs.lock().await;
                if let Some(ts) = tabs.map.get_mut(&tab_id) {
                    if !q.low {
                        ts.last_screenshot_dims = Some((img.width, img.height));
                    }
                    ts.viewport.clone()
                } else {
                    ViewportState::default()
                }
            };
            let hash = image_hash(&bytes);
            let etag = format!("\"{hash}\"");
            let insert_meta_headers = |hm: &mut axum::http::HeaderMap| {
                if let Ok(v) = axum::http::HeaderValue::from_str(&img.width.to_string()) {
                    hm.insert(axum::http::HeaderName::from_static("x-lb-image-width"), v);
                }
                if let Ok(v) = axum::http::HeaderValue::from_str(&img.height.to_string()) {
                    hm.insert(axum::http::HeaderName::from_static("x-lb-image-height"), v);
                }
                if let Ok(v) = axum::http::HeaderValue::from_str(&vp.width.to_string()) {
                    hm.insert(axum::http::HeaderName::from_static("x-lb-viewport-width"), v);
                }
                if let Ok(v) = axum::http::HeaderValue::from_str(&vp.height.to_string()) {
                    hm.insert(axum::http::HeaderName::from_static("x-lb-viewport-height"), v);
                }
                if let Ok(v) = axum::http::HeaderValue::from_str(&format!("{}", vp.dpr)) {
                    hm.insert(axum::http::HeaderName::from_static("x-lb-dpr"), v);
                }
            };
            // Conditional request? `?have=` (fetch flow) or standard
            // `If-None-Match` (browser / curl flow).
            let client_have = q.have.as_deref().map(normalize_etag_value).unwrap_or("");
            let inm_match = headers
                .get(axum::http::header::IF_NONE_MATCH)
                .and_then(|v| v.to_str().ok())
                .map(|v| {
                    v.split(',')
                        .any(|tag| normalize_etag_value(tag) == hash || tag.trim() == "*")
                })
                .unwrap_or(false);
            if client_have == hash || inm_match {
                let mut hm = axum::http::HeaderMap::new();
                if let Ok(v) = axum::http::HeaderValue::from_str(&etag) {
                    hm.insert(header::ETAG, v);
                }
                hm.insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
                insert_meta_headers(&mut hm);
                return (StatusCode::NOT_MODIFIED, hm, Vec::new()).into_response();
            }
            let mut hm = axum::http::HeaderMap::new();
            hm.insert(header::CONTENT_TYPE, header::HeaderValue::from_static(img.mime));
            hm.insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
            if let Ok(v) = axum::http::HeaderValue::from_str(&etag) {
                hm.insert(header::ETAG, v);
            }
            if let Ok(v) = axum::http::HeaderValue::from_str(&hash) {
                hm.insert(axum::http::HeaderName::from_static("x-image-hash"), v);
            }
            insert_meta_headers(&mut hm);
            (StatusCode::OK, hm, bytes).into_response()
        }
        Ok(Err(e)) => {
            let raw = format!("{e:#}");
            if is_transport_gone_msg(&raw) && !probe_browser(&s).await {
                mark_browser_dead();
            }
            (
                StatusCode::BAD_GATEWAY,
                [(header::CONTENT_TYPE, "text/plain"), (header::CACHE_CONTROL, "no-store")],
                format!("screenshot failed: {raw} (browser may be dead after sleep — POST /api/recover or run `lb recover` to relaunch)").into_bytes(),
            )
                .into_response()
        }
        Err(_) => (
            StatusCode::GATEWAY_TIMEOUT,
            [(header::CONTENT_TYPE, "text/plain"), (header::CACHE_CONTROL, "no-store")],
            b"screenshot timed out (page still loading?)".to_vec(),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct RecordReq {
    /// "start", "stop" or "status".
    action: String,
    #[serde(default)]
    tab: Option<u32>,
    /// Frames per second (0.5-15, default 5).
    #[serde(default)]
    fps: Option<f64>,
    /// Auto-stop after this many seconds (default 300, max 3600).
    #[serde(default)]
    max_secs: Option<u64>,
}

async fn api_record(State(s): State<AppState>, Json(b): Json<RecordReq>) -> Json<serde_json::Value> {
    match b.action.to_lowercase().as_str() {
        "start" => record_start(&s, b).await,
        "stop" => record_stop(&s, b.tab).await,
        "status" => {
            let recs = s.recordings.lock().await;
            let list: Vec<_> = recs
                .values()
                .map(|r| {
                    serde_json::json!({
                        "id": r.id, "tab": r.tab, "fps": r.fps,
                        "seconds": r.started.elapsed().as_secs_f64(),
                        "started_at": r.started_at,
                        "finished": r.task.is_finished(),
                    })
                })
                .collect();
            let message = if list.is_empty() { "no active recordings".to_string() } else { format!("{} active recording(s)", list.len()) };
            Json(serde_json::json!({ "ok": true, "recordings": list, "message": message }))
        }
        other => err(format!("unknown record action: {other:?} (use start, stop or status)")),
    }
}

async fn record_start(s: &AppState, b: RecordReq) -> Json<serde_json::Value> {
    let (tab_id, page) = tab!(s, b.tab);
    let mut recs = s.recordings.lock().await;
    if let Some(r) = recs.get(&tab_id) {
        return err(format!("tab {tab_id} is already recording ({}); stop it first", r.id));
    }
    let fps = crate::record::clamp_fps(b.fps);
    let max_secs = crate::record::clamp_max_secs(b.max_secs);
    let id = crate::record::new_id(tab_id);
    let dir = crate::record::root_dir().join(&id);
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return err(format!("cannot create {}: {e}", dir.display()));
    }
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let task = tokio::spawn(crate::record::capture_loop(page, dir.clone(), fps, Duration::from_secs(max_secs), stop.clone()));
    recs.insert(
        tab_id,
        crate::record::Active {
            id: id.clone(),
            tab: tab_id,
            fps,
            dir,
            started: std::time::Instant::now(),
            started_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            stop,
            task,
        },
    );
    drop(recs);
    s.push_log("record", &format!("tab {tab_id} start {fps}fps (max {max_secs}s)"));
    Json(serde_json::json!({
        "ok": true, "id": id, "tab": tab_id, "fps": fps, "max_secs": max_secs,
        "message": format!("recording tab {tab_id} at {fps} fps (auto-stops after {max_secs}s) — run `record stop` to finish"),
    }))
}

async fn record_stop(s: &AppState, tab: Option<u32>) -> Json<serde_json::Value> {
    let active = {
        let mut recs = s.recordings.lock().await;
        let key = match tab {
            Some(t) => Some(t),
            None if recs.len() == 1 => recs.keys().next().copied(),
            None => match tab_page(s, None).await {
                Ok((t, _)) => Some(t),
                Err(_) => None,
            },
        };
        match key.and_then(|k| recs.remove(&k)) {
            Some(r) => r,
            None => return err("no active recording for that tab (see `record status`)".into()),
        }
    };
    active.stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let end = match active.task.await {
        Ok(e) => e,
        Err(e) => return err(format!("recorder task failed: {e}")),
    };
    if end.frames.is_empty() {
        let _ = tokio::fs::remove_dir_all(&active.dir).await;
        return err(format!("no frames captured{}", end.reason.map(|r| format!(" ({r})")).unwrap_or_default()));
    }
    let seconds = end.frames.last().map(|f| f.t_ms).unwrap_or(0) as f64 / 1000.0 + 1.0 / active.fps;
    match crate::record::encode(&active.dir, &end.frames, active.fps).await {
        Ok((path, mime, encoder)) => {
            crate::record::cleanup_frames(&active.dir).await;
            let bytes = tokio::fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_string();
            s.recorded.lock().await.insert(active.id.clone(), crate::record::Done { path: path.clone(), mime });
            s.push_log("record", &format!("tab {} stop {:.1}s -> {}", active.tab, seconds, path.display()));
            Json(serde_json::json!({
                "ok": true, "id": active.id, "tab": active.tab,
                "path": path.to_string_lossy(), "mime": mime, "ext": ext, "bytes": bytes,
                "frames": end.frames.len(), "seconds": seconds, "encoder": encoder,
                "stopped_early": end.reason,
                "download": format!("/api/recording?id={}", active.id),
                "message": format!("recorded {seconds:.1}s ({} frames) -> {} [{encoder}]", end.frames.len(), path.display()),
            }))
        }
        Err(e) => err(format!("encode failed: {e:#} (frames kept in {})", active.dir.display())),
    }
}

#[derive(Deserialize)]
struct RecordingQuery {
    id: String,
}

async fn api_recording(State(s): State<AppState>, Query(q): Query<RecordingQuery>) -> impl IntoResponse {
    let done = s.recorded.lock().await.get(&q.id).cloned();
    let Some(done) = done else {
        return (StatusCode::NOT_FOUND, [(header::CONTENT_TYPE, "text/plain")], b"unknown recording id".to_vec()).into_response();
    };
    match tokio::fs::read(&done.path).await {
        Ok(bytes) => (StatusCode::OK, [(header::CONTENT_TYPE, done.mime), (header::CACHE_CONTROL, "no-store")], bytes).into_response(),
        Err(e) => (StatusCode::NOT_FOUND, [(header::CONTENT_TYPE, "text/plain")], format!("recording file gone: {e}").into_bytes()).into_response(),
    }
}

#[derive(Deserialize)]
struct ClickReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    target: String,
    /// "human" when triggered from the web UI; anything else = agent.
    #[serde(default)]
    by: String,
    /// "single" (default), "double" or "right".
    #[serde(default = "default_click_kind")]
    kind: String,
}
fn default_click_kind() -> String {
    "single".to_string()
}
async fn api_click(State(s): State<AppState>, Json(b): Json<ClickReq>) -> Json<serde_json::Value> {
    let sel = target_to_selector(&b.target);
    let (tab_id, page) = tab!(&s, b.tab);
    let kind = b.kind.to_lowercase();
    if kind != "single" && kind != "double" && kind != "right" {
        return err(format!("unknown click kind: {:?} (use single, double or right)", b.kind));
    }
    s.push_log("click", &format!("tab {tab_id} <- {sel} [{kind}]"));
    s.mark_action(tab_id, "click").await;
    let label = if kind == "single" { String::new() } else { format!(" [{kind}]") };
    // Ensure refs exist (snapshot tags elements) — but only for numeric refs.
    // Raw `css=` selectors don't need DOM re-tagging; skipping the full
    // snapshot scan here saves a costly layout-forcing evaluate.
    let snapshot_ref = b.target.trim().parse::<u32>().is_ok();
    let mut snap = if snapshot_ref { snapshot_all(&s, &page).await.ok() } else { None };
    let do_click = async {
        // Ref inside a cross-origin iframe: locate it in the frame's own
        // session, translate to top-level coordinates and click there
        // (Chrome hit-tests the click into the OOPIF).
        if let Some((idx, r)) = snap.as_ref().and_then(|sn| sn.oopif_owner(&b.target)) {
            let o = snap.as_mut().and_then(|sn| sn.oopifs.as_mut()).unwrap();
            let (x, y) = oopif_point(o, idx, r).await?;
            s.set_cursor(tab_id, x, y, "click", &b.by).await;
            click_point(&page, &kind, chromiumoxide::layout::Point::new(x, y))
                .await
                .map_err(|e| friendly_cdp_error(s.port, "click failed", e))?;
            tokio::time::sleep(Duration::from_millis(150)).await;
            return Ok(format!("clicked {sel}{label} (inside cross-origin iframe)"));
        }
        match page.find_element(&sel).await {
            Ok(el) => {
                // Report the click point for the UI's fake cursor.
                let center_js = format!(
                    "(() => {{ const el = document.querySelector({}); if (!el) return null; const r = el.getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; }})()",
                    serde_json::to_string(&sel).unwrap()
                );
                if let Ok(ev) = page.evaluate(center_js.as_str()).await {
                    if let Ok(pt) = ev.into_value::<Vec<f64>>() {
                        if pt.len() == 2 {
                            s.set_cursor(tab_id, pt[0], pt[1], "click", &b.by).await;
                        }
                    }
                }
                let res: Result<(), String> = if kind == "double" {
                    el.click_with(chromiumoxide::types::ClickOptions::builder().click_count(2).build()).await.map(|_| ()).map_err(|e| format!("{e:#}"))
                } else if kind == "right" {
                    right_click_element(&page, &el).await
                } else {
                    el.click().await.map(|_| ()).map_err(|e| format!("{e:#}"))
                };
                match res {
                    Ok(_) => {
                        // Keep the grace period for the UI's ref-click flow.
                        // CSS clicks return after dispatch. Use wait for an
                        // asynchronous DOM postcondition.
                        if snapshot_ref {
                            tokio::time::sleep(Duration::from_millis(150)).await;
                        }
                        Ok(format!("clicked {sel}{label}"))
                    }
                    Err(e) => Err(friendly_cdp_error(s.port, "click failed", e)),
                }
            }
            Err(_) => {
                // Main-frame lookup failed: the element may live in a
                // same-origin iframe (snapshot tags those too). Resolve its
                // viewport coordinates and click there instead.
                match ref_coords(&page, &b.target).await {
                    Some((x, y)) => {
                        s.set_cursor(tab_id, x, y, "click", &b.by).await;
                        let point = chromiumoxide::layout::Point::new(x, y);
                        match click_point(&page, &kind, point).await {
                            Ok(_) => {
                                tokio::time::sleep(Duration::from_millis(150)).await;
                                Ok(format!("clicked {sel}{label} (via coordinates — element is inside an iframe)"))
                            }
                            Err(e) => Err(friendly_cdp_error(s.port, "click failed", e)),
                        }
                    }
                    None => Err(format!(
                        "element not found for `{sel}` (run `lb snapshot` first)"
                    )),
                }
            }
        }
    };
    match tokio::time::timeout(CDP_TIMEOUT, do_click).await {
        Ok(Ok(msg)) => ok(&msg),
        Ok(Err(e)) => err(e),
        Err(_) => err(format!(
            "click timed out after {}s — the page may be stuck; retry or reload",
            CDP_TIMEOUT.as_secs()
        )),
    }
}

/// Viewport coordinates of a snapshot ref (main frame or same-origin
/// iframe), or None when the ref doesn't exist.
async fn ref_coords(page: &Page, target: &str) -> Option<(f64, f64)> {
    let t = target.trim();
    if t.starts_with("css=") {
        return None;
    }
    let js = format!("{REF_COORDS_JS}({})", serde_json::to_string(t).unwrap());
    let ev = tokio::time::timeout(CDP_TIMEOUT, page.evaluate(js.as_str())).await.ok()?.ok()?;
    let pt: Vec<f64> = ev.into_value().ok()?;
    if pt.len() == 2 && pt[0].is_finite() && pt[1].is_finite() {
        Some((pt[0], pt[1]))
    } else {
        None
    }
}

/// Right-click at a viewport point via raw CDP mouse events.
async fn right_click_point(page: &Page, point: chromiumoxide::layout::Point) -> Result<(), String> {
    use chromiumoxide::cdp::browser_protocol::input::{DispatchMouseEventParams, DispatchMouseEventType, MouseButton};
    page.execute(
        DispatchMouseEventParams::builder()
            .r#type(DispatchMouseEventType::MousePressed)
            .x(point.x)
            .y(point.y)
            .button(MouseButton::Right)
            .buttons(2)
            .build()
            .unwrap(),
    )
    .await
    .map(|_| ())
    .map_err(|e| format!("{e:#}"))?;
    page.execute(
        DispatchMouseEventParams::builder()
            .r#type(DispatchMouseEventType::MouseReleased)
            .x(point.x)
            .y(point.y)
            .button(MouseButton::Right)
            .buttons(0)
            .build()
            .unwrap(),
    )
    .await
    .map(|_| ())
    .map_err(|e| format!("{e:#}"))?;
    Ok(())
}

/// Right-click an element: resolve its clickable point, then dispatch.
async fn right_click_element(page: &Page, el: &chromiumoxide::Element) -> Result<(), String> {
    el.scroll_into_view().await.map_err(|e| format!("{e:#}"))?;
    let pt = el.clickable_point().await.map_err(|e| format!("{e:#}"))?;
    right_click_point(page, chromiumoxide::layout::Point::new(pt.x, pt.y)).await
}

#[derive(Deserialize)]
struct TypeReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    target: String,
    text: String,
    #[serde(default)]
    submit: bool,
    /// Keep existing content and append (default clears the field first).
    #[serde(default)]
    append: bool,
}
async fn api_type(State(s): State<AppState>, Json(b): Json<TypeReq>) -> Json<serde_json::Value> {
    let sel = target_to_selector(&b.target);
    let (tab_id, page) = tab!(&s, b.tab);
    s.push_log("type", &format!("{sel} <- {:?}", b.text));
    s.mark_action(tab_id, "type").await;
    let run = async {
        if b.target.trim().parse::<u32>().is_ok() {
            if let Ok(mut snap) = snapshot_all(&s, &page).await {
                if let Some((idx, r)) = snap.oopif_owner(&b.target) {
                    let o = snap.oopifs.as_mut().unwrap();
                    return type_in_oopif(&s, tab_id, &page, o, idx, r, &b).await;
                }
            }
        }
        match page.find_element(&sel).await {
            Ok(el) => type_into_element(&page, &el, &sel, &b.text, b.submit, b.append).await,
            Err(_) => {
                // Main-frame lookup failed — the element may live in a
                // same-origin iframe. Focus it via JS, then drive it with
                // trusted input (works across frame boundaries).
                let focus_js = format!(
                    "{FOCUS_REF_JS}({}, {})",
                    serde_json::to_string(b.target.trim()).unwrap(),
                    if b.append { "false" } else { "true" }
                );
                let focused = tokio::time::timeout(CDP_TIMEOUT, page.evaluate(focus_js.as_str())).await;
                match focused {
                    Ok(Ok(ev)) => match ev.into_value::<String>() {
                        Ok(which) if which == "ok" => {
                            insert_text(&page, &b.text).await?;
                            if b.submit {
                                press_enter(&page).await?;
                            }
                            tokio::time::sleep(Duration::from_millis(150)).await;
                            Ok(format!("typed into {sel} (inside an iframe)"))
                        }
                        _ => Err(format!("element not found for `{sel}` (run `lb snapshot` first)")),
                    },
                    _ => Err(format!("element not found for `{sel}` (run `lb snapshot` first)")),
                }
            }
        }
    };
    match tokio::time::timeout(CDP_TIMEOUT, run).await {
        Ok(Ok(msg)) => ok(&msg),
        Ok(Err(e)) => err(e),
        Err(_) => err(format!(
            "type timed out after {}s — the page may be stuck; retry or reload",
            CDP_TIMEOUT.as_secs()
        )),
    }
}

/// Type into ref `r` inside cross-origin iframe `idx`: a trusted click
/// focuses the frame + field, the field is cleared in the frame's JS
/// context, then text goes in as trusted `Input.insertText` (real `input`
/// events, so React/controlled inputs see it). If the value didn't land
/// (e.g. a widget swallowing synthetic focus), fall back to the native value
/// setter + input/change events inside the frame.
async fn type_in_oopif(
    s: &AppState,
    tab_id: u32,
    page: &Page,
    o: &mut crate::oopif::Oopifs,
    idx: usize,
    r: u32,
    b: &TypeReq,
) -> Result<String, String> {
    let (x, y) = oopif_point(o, idx, r).await?;
    s.set_cursor(tab_id, x, y, "click", "").await;
    page.click(chromiumoxide::layout::Point::new(x, y))
        .await
        .map_err(|e| friendly_cdp_error(s.port, "focus failed", e))?;
    let sel = format!("[data-lb-ref=\"{r}\"]");
    let sel_js = serde_json::to_string(&sel).unwrap();
    let before = if b.append {
        o.eval(idx, &format!("{READ_VALUE_JS}({sel_js})")).await.ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default()
    } else {
        String::new()
    };
    let focus = o
        .eval(idx, &format!("{FOCUS_REF_JS}({}, {})", serde_json::to_string(&r.to_string()).unwrap(), !b.append))
        .await?;
    if focus.as_str() != Some("ok") {
        return Err(format!("element not found for `{sel}` inside cross-origin iframe (run `lb snapshot` first)"));
    }
    let mut how = "";
    if insert_text(page, &b.text).await.is_err() {
        how = " (value set)";
    }
    let now = o
        .eval(idx, &format!("{READ_VALUE_JS}({sel_js})"))
        .await
        .ok()
        .and_then(|v| v.as_str().map(String::from));
    let want = format!("{before}{}", b.text);
    if matches!(&now, Some(v) if *v != want) || !how.is_empty() {
        let res = o
            .eval(idx, &format!("{SET_VALUE_JS}({sel_js}, {}, {})", serde_json::to_string(&b.text).unwrap(), b.append))
            .await?;
        if let Some(e) = res.get("error").and_then(|e| e.as_str()) {
            return Err(format!("type failed inside cross-origin iframe: {e}"));
        }
        how = " (value set)";
    }
    if b.submit {
        press_enter(page).await?;
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    Ok(format!("typed into {sel} (inside cross-origin iframe){how}"))
}

/// Core keystroke path for an already-resolved main-frame element.
async fn type_into_element(
    page: &Page,
    el: &chromiumoxide::Element,
    sel: &str,
    text: &str,
    submit: bool,
    append: bool,
) -> Result<String, String> {
    if let Err(e) = el.click().await {
        return Err(format!("focus failed: {e:#}"));
    }
    if !append {
        // Clear existing content via JS, then type (typing triggers real key events).
        let clear_js = format!(
            "(() => {{ const el = document.querySelector({}); if (el) {{ el.focus(); if ('value' in el) {{ el.value=''; el.dispatchEvent(new Event('input', {{bubbles:true}})); }} }} }})()",
            serde_json::to_string(&sel).unwrap()
        );
        let _ = page.evaluate(clear_js.as_str()).await;
    }
    // Type line-by-line: '\n' has no key definition, so press Enter between
    // lines. Leading whitespace is stripped and left to the editor's
    // auto-indent (typing it verbatim would double-indent); electric
    // characters like `}` re-indent themselves in code editors.
    // Single-line text keeps its exact spacing.
    if !text.contains('\n') {
        if let Err(e) = el.type_str(text).await {
            return Err(format!("type failed: {e:#}"));
        }
    } else {
        let mut first = true;
        for line in text.replace('\t', "    ").split('\n') {
            if !first {
                if let Err(e) = el.press_key("Enter").await {
                    return Err(format!("newline failed: {e:#}"));
                }
            }
            first = false;
            let content = line.trim_start();
            if !content.is_empty() {
                if let Err(e) = el.type_str(content).await {
                    return Err(format!("type failed: {e:#}"));
                }
            }
        }
    }
    if submit {
        press_enter(page).await?;
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    Ok(format!("typed into {sel}"))
}

/// Trusted bulk-text insertion at the current cursor (survives newlines and
/// any characters; also drives the frame-focused fallback path).
async fn insert_text(page: &Page, text: &str) -> Result<(), String> {
    use chromiumoxide::cdp::browser_protocol::input::InsertTextParams;
    if text.is_empty() {
        return Ok(());
    }
    page.execute(InsertTextParams::new(text.to_string()))
        .await
        .map(|_| ())
        .map_err(|e| format!("type failed: {e:#}"))
}

async fn press_enter(page: &Page) -> Result<(), String> {
    use chromiumoxide::cdp::browser_protocol::input::{DispatchKeyEventParams, DispatchKeyEventType};
    let params = DispatchKeyEventParams::builder()
        .r#type(DispatchKeyEventType::RawKeyDown)
        .key("Enter".to_string())
        .code("Enter".to_string())
        .windows_virtual_key_code(13)
        .native_virtual_key_code(13)
        .build()
        .unwrap();
    page.execute(params)
        .await
        .map(|_| ())
        .map_err(|e| format!("submit (Enter) failed: {e:#}"))
}

#[derive(Deserialize)]
struct PressReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    key: String,
}
async fn api_press(State(s): State<AppState>, Json(b): Json<PressReq>) -> Json<serde_json::Value> {
    let (tab_id, page) = tab!(&s, b.tab);
    s.push_log("press", &b.key);
    s.mark_action(tab_id, "press").await;
    let run = async {
        // Modifier chords ("ctrl+c", "ctrl+shift+t", "alt+F4", "cmd+v"):
        // split into modifiers + final key and dispatch raw CDP key events.
        if b.key.contains('+') {
            return press_chord(&page, &b.key)
                .await
                .map_err(|e| friendly_cdp_error(s.port, "press failed", e));
        }
        match tokio::time::timeout(CDP_TIMEOUT, page.find_element("body")).await {
            Ok(Ok(el)) => match tokio::time::timeout(CDP_TIMEOUT, el.press_key(b.key.as_str())).await {
                Ok(Ok(_)) => {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    Ok(format!("pressed {}", b.key))
                }
                Ok(Err(e)) => Err(friendly_cdp_error(s.port, "press failed", e)),
                Err(_) => Err(press_timeout()),
            },
            _ => Err(press_timeout()),
        }
    };
    match tokio::time::timeout(CDP_TIMEOUT, run).await {
        Ok(Ok(msg)) => ok(&msg),
        Ok(Err(e)) => err(e),
        Err(_) => err(press_timeout()),
    }
}

fn press_timeout() -> String {
    format!(
        "press timed out after {}s — the page may be stuck; retry or reload",
        CDP_TIMEOUT.as_secs()
    )
}

/// (CDP key, code, Windows virtual-key code) for keys usable in chords and
/// single presses. Letters/digits are derived programmatically; this covers
/// the named non-printables.
fn named_key(key: &str) -> Option<(&'static str, &'static str, i64)> {
    Some(match key {
        "Enter" => ("Enter", "Enter", 13),
        "Tab" => ("Tab", "Tab", 9),
        "Escape" | "Esc" => ("Escape", "Escape", 27),
        "Backspace" => ("Backspace", "Backspace", 8),
        "Delete" | "Del" => ("Delete", "Delete", 46),
        " " | "Space" | "Spacebar" => (" ", "Space", 32),
        "ArrowLeft" | "Left" => ("ArrowLeft", "ArrowLeft", 37),
        "ArrowUp" | "Up" => ("ArrowUp", "ArrowUp", 38),
        "ArrowRight" | "Right" => ("ArrowRight", "ArrowRight", 39),
        "ArrowDown" | "Down" => ("ArrowDown", "ArrowDown", 40),
        "Home" => ("Home", "Home", 36),
        "End" => ("End", "End", 35),
        "PageUp" => ("PageUp", "PageUp", 33),
        "PageDown" => ("PageDown", "PageDown", 34),
        "F1" => ("F1", "F1", 112),
        "F2" => ("F2", "F2", 113),
        "F3" => ("F3", "F3", 114),
        "F4" => ("F4", "F4", 115),
        "F5" => ("F5", "F5", 116),
        "F6" => ("F6", "F6", 117),
        "F7" => ("F7", "F7", 118),
        "F8" => ("F8", "F8", 119),
        "F9" => ("F9", "F9", 120),
        "F10" => ("F10", "F10", 121),
        "F11" => ("F11", "F11", 122),
        "F12" => ("F12", "F12", 123),
        _ => return None,
    })
}

/// Resolve a single key to (key, code, key_code, text): printable ASCII
/// first (letters/digits/punctuation via US layout rules), then named keys.
fn resolve_key(key: &str) -> Option<(String, String, i64, Option<String>)> {
    if key.chars().count() == 1 {
        let c = key.chars().next().unwrap();
        if c.is_ascii_alphabetic() {
            let upper = c.to_ascii_uppercase();
            return Some((upper.to_string(), format!("Key{upper}"), upper as i64, Some(key.to_string())));
        }
        if c.is_ascii_digit() {
            return Some((key.to_string(), format!("Digit{key}"), c as i64, Some(key.to_string())));
        }
        if c.is_ascii_graphic() || c == ' ' {
            return Some((key.to_string(), String::new(), 0, Some(key.to_string())));
        }
        return None;
    }
    named_key(key).map(|(k, code, kc)| (k.to_string(), code.to_string(), kc, None))
}

/// Press a modifier chord: e.g. "ctrl+c", "ctrl+shift+t", "alt+F4".
/// Modifier names: ctrl/control, alt, shift, meta/cmd/command/win.
async fn press_chord(page: &Page, chord: &str) -> Result<String, String> {
    use chromiumoxide::cdp::browser_protocol::input::{DispatchKeyEventParams, DispatchKeyEventType};
    let parts: Vec<&str> = chord.split('+').map(|p| p.trim()).filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return Err(format!("malformed chord {chord:?} — use e.g. ctrl+c"));
    }
    let mut mask: i64 = 0;
    let mut mods: Vec<(&str, &str, i64)> = vec![];
    for m in &parts[..parts.len() - 1] {
        let lower = m.to_lowercase();
        let def = match lower.as_str() {
            "ctrl" | "control" => {
                mask |= 2;
                ("Control", "ControlLeft", 17)
            }
            "alt" | "option" => {
                mask |= 1;
                ("Alt", "AltLeft", 18)
            }
            "shift" => {
                mask |= 8;
                ("Shift", "ShiftLeft", 16)
            }
            "meta" | "cmd" | "command" | "win" | "super" => {
                mask |= 4;
                ("Meta", "MetaLeft", 91)
            }
            _ => return Err(format!("unknown modifier {m:?} in {chord:?} (use ctrl, alt, shift, meta)")),
        };
        mods.push(def);
    }
    let key_part = parts[parts.len() - 1];
    // A trailing modifier ("ctrl+shift") just taps the modifiers together.
    let key_def = match parts[parts.len() - 1].to_lowercase().as_str() {
        "ctrl" | "control" | "alt" | "option" | "shift" | "meta" | "cmd" | "command" | "win" | "super" => {
            let lower = parts[parts.len() - 1].to_lowercase();
            let def = match lower.as_str() {
                "alt" | "option" => {
                    mask |= 1;
                    ("Alt", "AltLeft", 18)
                }
                "ctrl" | "control" => {
                    mask |= 2;
                    ("Control", "ControlLeft", 17)
                }
                "meta" | "cmd" | "command" | "win" | "super" => {
                    mask |= 4;
                    ("Meta", "MetaLeft", 91)
                }
                _ => {
                    mask |= 8;
                    ("Shift", "ShiftLeft", 16)
                }
            };
            mods.push(def);
            None
        }
        _ => Some(resolve_key(key_part).ok_or_else(|| {
            format!("unknown key {key_part:?} in {chord:?} (letters, digits, Enter, Tab, F1–F12, arrows, …)")
        })?),
    };
    let down = |key: &str, code: &str, kc: i64, modifiers: i64, text: Option<String>| {
        let mut cmd = DispatchKeyEventParams::builder()
            .r#type(DispatchKeyEventType::RawKeyDown)
            .modifiers(modifiers)
            .key(key.to_string())
            .windows_virtual_key_code(kc)
            .native_virtual_key_code(kc);
        if !code.is_empty() {
            cmd = cmd.code(code.to_string());
        }
        if let Some(t) = text {
            cmd = cmd.text(t.clone()).unmodified_text(t);
        }
        cmd.build().unwrap()
    };
    let up = |key: &str, code: &str, kc: i64, modifiers: i64| {
        let mut cmd = DispatchKeyEventParams::builder()
            .r#type(DispatchKeyEventType::KeyUp)
            .modifiers(modifiers)
            .key(key.to_string())
            .windows_virtual_key_code(kc)
            .native_virtual_key_code(kc);
        if !code.is_empty() {
            cmd = cmd.code(code.to_string());
        }
        cmd.build().unwrap()
    };
    // Modifier key-downs first (each sees the modifiers pressed so far).
    let mut seen: i64 = 0;
    for (k, code, kc) in &mods {
        seen |= match *k {
            "Alt" => 1,
            "Control" => 2,
            "Meta" => 4,
            _ => 8,
        };
        page.execute(down(k, code, *kc, seen, None))
            .await
            .map_err(|e| format!("press failed: {e:#}"))?;
    }
    if let Some((k, code, kc, text)) = key_def {
        // With Ctrl held, the key must NOT carry text (else it types "c"
        // instead of Copy); without Ctrl, text makes it printable.
        let with_text = if mask & 2 != 0 { None } else { text };
        page.execute(down(&k, &code, kc, mask, with_text))
            .await
            .map_err(|e| format!("press failed: {e:#}"))?;
        page.execute(up(&k, &code, kc, mask))
            .await
            .map_err(|e| format!("press failed: {e:#}"))?;
    }
    for (k, code, kc) in mods.iter().rev() {
        let rest = mask
            & !(match *k {
                "Alt" => 1,
                "Control" => 2,
                "Meta" => 4,
                _ => 8,
            });
        page.execute(up(k, code, *kc, rest))
            .await
            .map_err(|e| format!("press failed: {e:#}"))?;
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    Ok(format!("pressed {chord}"))
}

#[derive(Deserialize)]
struct EvalReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    js: String,
}
async fn api_eval(State(s): State<AppState>, Json(b): Json<EvalReq>) -> Json<serde_json::Value> {
    let (tab_id, page) = tab!(&s, b.tab);
    s.push_log("eval", &b.js);
    s.mark_action(tab_id, "eval").await;
    match tokio::time::timeout(CDP_TIMEOUT, page.evaluate(b.js.as_str())).await {
        Ok(Ok(r)) => match r.into_value::<serde_json::Value>() {
            Ok(v) => Json(serde_json::json!({ "ok": true, "tab": tab_id, "result": v })),
            Err(_) => Json(serde_json::json!({ "ok": true, "result": "(non-JSON value — side effects applied)" })),
        },
        Ok(Err(e)) => err(friendly_js_error(s.port, e)),
        Err(_) => err(format!(
            "eval timed out after {}s — the page may be blocked (check `lb log` for auto-dismissed dialogs)",
            CDP_TIMEOUT.as_secs()
        )),
    }
}

/// Turn a `page.evaluate` failure into something a human/agent can act on.
/// chromiumoxide surfaces JS exceptions as a Rust-Debug dump of
/// `ExceptionDetails` (unreadable); extract the JS `description`
/// (`SyntaxError: …`, `ReferenceError: …`) when present.
fn friendly_js_error(port: u16, e: impl std::fmt::Debug + std::fmt::Display) -> String {
    let disp = format!("{e:#}");
    tracing::warn!("CDP failure (eval): {}", disp.chars().take(300).collect::<String>());
    let display = disp.as_str();
    if is_tab_gone_msg(display) {
        return tab_gone_msg(port);
    }
    if is_browser_gone_msg(display) {
        return gone_err(port)
            .get("error")
            .and_then(|x| x.as_str())
            .unwrap_or("browser process died")
            .to_string();
    }
    let debug = format!("{e:?}");
    for key in ["description: Some(\"", "text: \""] {
        if let Some(start) = debug.find(key) {
            let rest = &debug[start + key.len()..];
            // Description is a Rust-escaped string; unescape the basics.
            let mut out = String::new();
            let mut chars = rest.chars();
            let mut closed = false;
            while let Some(c) = chars.next() {
                if c == '"' {
                    closed = true;
                    break;
                }
                if c == '\\' {
                    match chars.next() {
                        Some('n') => out.push('\n'),
                        Some('t') => out.push('\t'),
                        Some('r') => out.push('\r'),
                        Some('"') => out.push('"'),
                        Some('\\') => out.push('\\'),
                        Some(o) => {
                            out.push('\\');
                            out.push(o);
                        }
                        None => break,
                    }
                } else {
                    out.push(c);
                }
                if out.len() > 500 {
                    break;
                }
            }
            if closed && !out.is_empty() {
                return format!("eval failed: {out}");
            }
        }
    }
    let short: String = display.chars().take(400).collect();
    format!("eval failed: {short}")
}

#[derive(Deserialize)]
struct NavReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    action: String,
}
async fn api_nav(State(s): State<AppState>, Json(b): Json<NavReq>) -> Json<serde_json::Value> {
    let (tab_id, page) = tab!(&s, b.tab);
    s.push_log(&b.action, &format!("tab {tab_id}"));
    s.mark_action(tab_id, &b.action.clone()).await;
    // Reloading a chrome-error page just redisplays the error — recover by
    // re-opening the last healthy URL instead.
    if b.action == "reload" {
        let current = tokio::time::timeout(TAB_PROBE_TIMEOUT, page_url(&page))
            .await.unwrap_or_default();
        if current.starts_with("chrome-error:") {
            let last = s.tabs.lock().await.map.get(&tab_id).map(|ts| ts.last_url.clone()).unwrap_or_default();
            if last.is_empty() {
                return err("error page with no previous URL — use open instead".into());
            }
            s.push_log("reload/recover", &last);
            if let Ok(landed) = navigate_loaded(&page, &last, &current).await {
                if let Some(zoom) = record_navigation(&s, tab_id, &page, &landed).await {
                    let _ = tokio::time::timeout(TAB_PROBE_TIMEOUT, apply_zoom(&page, zoom)).await;
                }
                return ok(&format!("recovered to {landed}"));
            }
            return err("still failing — the network is flapping, try again in a bit".into());
        }
    }
    let js = match b.action.as_str() {
        "back" => "history.back()",
        "forward" => "history.forward()",
        "reload" => "location.reload()",
        other => return err(format!("unknown nav action: {other} (use back, forward or reload)")),
    };
    match tokio::time::timeout(CDP_TIMEOUT, page.evaluate(js)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return err(friendly_cdp_error(s.port, &format!("navigated {}", b.action), e)),
        Err(_) => {
            return err(format!(
                "nav {} timed out after {}s — the page is likely still navigating; re-check `lb status`",
                b.action,
                CDP_TIMEOUT.as_secs()
            ));
        }
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    let zoom = s.tabs.lock().await.map.get(&tab_id).map(|ts| ts.zoom).unwrap_or(1.0);
    apply_zoom(&page, zoom).await;
    ok(&format!("navigated {}", b.action))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoordSpace {
    Css,
    Image,
    Normalized,
}

impl CoordSpace {
    fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(Self::Css),
            Some(s) => match s.to_ascii_lowercase().as_str() {
                "css" => Ok(Self::Css),
                "image" => Ok(Self::Image),
                "normalized" => Ok(Self::Normalized),
                other => Err(format!(
                    "unknown coord_space: {other:?} (use css, image or normalized)"
                )),
            },
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Css => "css",
            Self::Image => "image",
            Self::Normalized => "normalized",
        }
    }
}

/// Map `(x, y)` in `space` to CSS viewport coordinates `(0..=vp.width, 0..=vp.height)`.
/// `last_screenshot_dims` (when present) provides the exact pixel dimensions of the
/// last captured screenshot; otherwise falls back to `(vp.width * vp.dpr, vp.height * vp.dpr)`.
fn resolve_click_coords(
    x: f64,
    y: f64,
    space: CoordSpace,
    vp: &ViewportState,
    last_screenshot_dims: Option<(u32, u32)>,
) -> Result<(f64, f64), String> {
    if !x.is_finite() || !y.is_finite() {
        return Err("invalid coordinates: x and y must be finite numbers".into());
    }
    let vp_w = vp.width as f64;
    let vp_h = vp.height as f64;
    match space {
        CoordSpace::Css => {
            if x < 0.0 || x > vp_w || y < 0.0 || y > vp_h {
                return Err(format!(
                    "coordinates ({x}, {y}) out of bounds for coord_space=\"css\" (valid range: x in 0..={}, y in 0..={})",
                    vp.width, vp.height
                ));
            }
            Ok((x, y))
        }
        CoordSpace::Image => {
            let (img_w, img_h) = last_screenshot_dims
                .filter(|&(w, h)| w > 0 && h > 0)
                .unwrap_or_else(|| {
                    (
                        (vp_w * vp.dpr).round().max(1.0) as u32,
                        (vp_h * vp.dpr).round().max(1.0) as u32,
                    )
                });
            let img_wf = img_w as f64;
            let img_hf = img_h as f64;
            if x < 0.0 || x > img_wf || y < 0.0 || y > img_hf {
                return Err(format!(
                    "coordinates ({x}, {y}) out of bounds for coord_space=\"image\" (valid range: x in 0..={img_w}, y in 0..={img_h})"
                ));
            }
            Ok((x * vp_w / img_wf, y * vp_h / img_hf))
        }
        CoordSpace::Normalized => {
            if !(0.0..=1.0).contains(&x) || !(0.0..=1.0).contains(&y) {
                return Err(format!(
                    "coordinates ({x}, {y}) out of bounds for coord_space=\"normalized\" (valid range: x in 0.0..=1.0, y in 0.0..=1.0)"
                ));
            }
            Ok((x * vp_w, y * vp_h))
        }
    }
}

/// Probe the element at viewport CSS coordinates `(x, y)`, piercing open shadow
/// roots and same-origin iframes. Returns a compact JSON summary or `None`.
async fn probe_element_at(page: &Page, x: f64, y: f64) -> Option<serde_json::Value> {
    const PROBE_JS: &str = r#"((x, y) => {
      let el = document.elementFromPoint ? document.elementFromPoint(x, y) : null;
      let depth = 0;
      while (el && el.shadowRoot && depth < 10) {
        const inner = el.shadowRoot.elementFromPoint ? el.shadowRoot.elementFromPoint(x, y) : null;
        if (!inner || inner === el) break;
        el = inner;
        depth++;
      }
      let curX = x, curY = y;
      let iframeDepth = 0;
      while (el && el.tagName === 'IFRAME' && iframeDepth < 5) {
        try {
          const doc = el.contentDocument;
          if (!doc || !doc.elementFromPoint) break;
          const r = el.getBoundingClientRect();
          curX -= r.left;
          curY -= r.top;
          let inner = doc.elementFromPoint(curX, curY);
          let sd = 0;
          while (inner && inner.shadowRoot && sd < 10) {
            const sInner = inner.shadowRoot.elementFromPoint ? inner.shadowRoot.elementFromPoint(curX, curY) : null;
            if (!sInner || sInner === inner) break;
            inner = sInner;
            sd++;
          }
          if (!inner) break;
          el = inner;
          iframeDepth++;
        } catch (_) {
          break;
        }
      }
      if (!el) return null;
      const tag = (el.tagName || '').toLowerCase();
      const id = el.id ? String(el.id) : '';
      const role = el.getAttribute ? (el.getAttribute('role') || '') : '';
      const ariaLabel = el.getAttribute ? (el.getAttribute('aria-label') || '') : '';
      const rawText = String(
        el.innerText || el.textContent || el.value ||
        (el.getAttribute ? (el.getAttribute('placeholder') || el.getAttribute('title') || '') : '')
      ).replace(/\s+/g, ' ').trim();
      const text = rawText.length > 80 ? rawText.slice(0, 80) + '…' : rawText;
      const out = { tag };
      if (id) out.id = id;
      if (role) out.role = role;
      if (ariaLabel) out.aria_label = ariaLabel;
      if (text) out.text = text;
      return out;
    })"#;
    let call = format!("({PROBE_JS})({x}, {y})");
    let res = tokio::time::timeout(TAB_PROBE_TIMEOUT, page.evaluate(call)).await;
    match res {
        Ok(Ok(eval)) => match eval.into_value::<serde_json::Value>() {
            Ok(v) if !v.is_null() => Some(v),
            _ => None,
        },
        _ => None,
    }
}

fn format_hit_summary(hit: &serde_json::Value) -> Option<String> {
    let tag = hit.get("tag").and_then(|v| v.as_str())?;
    let mut s = format!("<{tag}");
    if let Some(id) = hit.get("id").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
        s.push('#');
        s.push_str(id);
    }
    if let Some(role) = hit.get("role").and_then(|v| v.as_str()).filter(|v| !v.is_empty()) {
        s.push_str(&format!(" role={role:?}"));
    }
    if let Some(label) = hit
        .get("aria_label")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
    {
        s.push_str(&format!(" aria-label={label:?}"));
    } else if let Some(text) = hit
        .get("text")
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
    {
        s.push_str(&format!(" {text:?}"));
    }
    s.push('>');
    Some(s)
}

#[derive(Deserialize)]
struct ClickAtReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    x: f64,
    y: f64,
    /// Coordinate space: "css" (default), "image", or "normalized".
    #[serde(default)]
    coord_space: Option<String>,
    /// "human" when triggered from the web UI; anything else = agent.
    #[serde(default)]
    by: String,
    /// "single" (default), "double" or "right".
    #[serde(default = "default_click_kind")]
    kind: String,
}
/// Click at viewport or screenshot coordinates (supports `css`, `image`, and `normalized`).
async fn api_click_at(State(s): State<AppState>, Json(b): Json<ClickAtReq>) -> Json<serde_json::Value> {
    let space = match CoordSpace::parse(b.coord_space.as_deref()) {
        Ok(sp) => sp,
        Err(e) => return err(e),
    };
    let kind = b.kind.to_lowercase();
    if kind != "single" && kind != "double" && kind != "right" {
        return err(format!("unknown click kind: {:?} (use single, double or right)", b.kind));
    }
    let (tab_id, page) = tab!(&s, b.tab);
    let (vp, last_dims) = {
        let tabs = s.tabs.lock().await;
        tabs.map
            .get(&tab_id)
            .map(|ts| (ts.viewport.clone(), ts.last_screenshot_dims))
            .unwrap_or_else(|| (ViewportState::default(), None))
    };
    let (css_x, css_y) = match resolve_click_coords(b.x, b.y, space, &vp, last_dims) {
        Ok(pt) => pt,
        Err(e) => return err(e),
    };
    let hit = probe_element_at(&page, css_x, css_y).await;
    s.push_log(
        "click-at",
        &format!("{}, {} [{} {kind}]", css_x.round(), css_y.round(), space.as_str()),
    );
    s.mark_action(tab_id, "click").await;
    s.set_cursor(tab_id, css_x, css_y, "click", &b.by).await;
    let point = chromiumoxide::layout::Point::new(css_x, css_y);
    let run = async {
        if kind == "double" {
            page.click_with(point, chromiumoxide::types::ClickOptions::builder().click_count(2).build()).await.map(|_| ()).map_err(|e| format!("{e:#}"))
        } else if kind == "right" {
            right_click_point(&page, point).await
        } else {
            page.click(point).await.map(|_| ()).map_err(|e| format!("{e:#}"))
        }
    };
    match tokio::time::timeout(CDP_TIMEOUT, run).await {
        Ok(Ok(_)) => {
            tokio::time::sleep(Duration::from_millis(120)).await;
            let message = match hit.as_ref().and_then(format_hit_summary) {
                Some(summary) => format!("clicked ({css_x:.1}, {css_y:.1}) -> {summary}"),
                None => format!("clicked ({css_x:.1}, {css_y:.1})"),
            };
            Json(serde_json::json!({
                "ok": true,
                "x": css_x,
                "y": css_y,
                "coord_space": space.as_str(),
                "input": { "x": b.x, "y": b.y },
                "hit": hit,
                "message": message,
            }))
        }
        Ok(Err(e)) => err(friendly_cdp_error(s.port, "click failed", e)),
        Err(_) => err(format!("click timed out after {}s", CDP_TIMEOUT.as_secs())),
    }
}

#[derive(Deserialize)]
struct ScrollReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    #[serde(default)]
    dx: f64,
    #[serde(default)]
    dy: f64,
}
async fn api_scroll(State(s): State<AppState>, Json(b): Json<ScrollReq>) -> Json<serde_json::Value> {
    if !b.dx.is_finite() || !b.dy.is_finite() {
        return err("invalid scroll delta".into());
    }
    let (tab_id, page) = tab!(&s, b.tab);
    s.push_log("scroll", &format!("{}, {}", b.dx, b.dy));
    s.mark_action(tab_id, "scroll").await;
    let js = format!("window.scrollBy({}, {})", b.dx, b.dy);
    match tokio::time::timeout(CDP_TIMEOUT, page.evaluate(js.as_str())).await {
        Ok(Ok(_)) => {
            tokio::time::sleep(Duration::from_millis(60)).await;
            ok("scrolled")
        }
        Ok(Err(e)) => err(friendly_cdp_error(s.port, "scroll failed", e)),
        Err(_) => err(format!("scroll timed out after {}s", CDP_TIMEOUT.as_secs())),
    }
}

#[derive(Deserialize)]
struct KeyReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    /// "down" or "up"
    event: String,
    /// JS KeyboardEvent.key (e.g. "a", "Enter", "Backspace")
    #[serde(default)]
    key: String,
    /// JS KeyboardEvent.code (e.g. "KeyA", "Enter")
    #[serde(default)]
    code: String,
    /// JS keyCode (Windows virtual-key code for most keys)
    #[serde(default)]
    key_code: i64,
    /// Printable character to insert (single char)
    #[serde(default)]
    text: String,
    #[serde(default)]
    repeat: bool,
    /// Modifier bitmask: Alt=1, Ctrl=2, Meta=4, Shift=8
    #[serde(default)]
    modifiers: i64,
}
#[derive(Deserialize)]
struct SelectReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    target: String,
    /// Option value (or visible text — matched case-insensitively as fallback).
    value: String,
}
/// Set a <select> option by value (or visible text). Native dropdown popups
/// don't work through CDP clicks, so this drives the element directly and
/// fires the same input/change events a real choice would.
async fn api_select(State(s): State<AppState>, Json(b): Json<SelectReq>) -> Json<serde_json::Value> {
    let sel = target_to_selector(&b.target);
    let (tab_id, page) = tab!(&s, b.tab);
    s.push_log("select", &format!("{sel} <- {:?}", b.value));
    s.mark_action(tab_id, "select").await;
    if b.target.trim().parse::<u32>().is_ok() {
        if let Ok(mut snap) = snapshot_all(&s, &page).await {
            if let Some((idx, r)) = snap.oopif_owner(&b.target) {
                // Inside a cross-origin iframe: set it in the frame's own JS
                // context — the native popup never opens.
                let o = snap.oopifs.as_mut().unwrap();
                let call = format!(
                    "{SELECT_SET_JS}({}, {})",
                    serde_json::to_string(&format!("[data-lb-ref=\"{r}\"]")).unwrap(),
                    serde_json::to_string(&b.value).unwrap()
                );
                return match tokio::time::timeout(OOPIF_TIMEOUT, o.eval(idx, &call)).await {
                    Ok(Ok(v)) => match v.get("error").and_then(|x| x.as_str()) {
                        Some(e) => err(format!("select failed inside cross-origin iframe: {e}")),
                        None => {
                            tokio::time::sleep(Duration::from_millis(120)).await;
                            Json(serde_json::json!({ "ok": true,
                                "message": format!("selected {:?} (inside cross-origin iframe)", v.get("text").and_then(|x| x.as_str()).unwrap_or(&b.value)) }))
                        }
                    },
                    Ok(Err(e)) => err(format!("select failed inside cross-origin iframe: {e}")),
                    Err(_) => err("select timed out inside cross-origin iframe".into()),
                };
            }
        }
    }
    let call = format!(
        "{SELECT_SET_JS}({}, {})",
        serde_json::to_string(&sel).unwrap(),
        serde_json::to_string(&b.value).unwrap()
    );
    match tokio::time::timeout(CDP_TIMEOUT, page.evaluate(call.as_str())).await {
        Ok(Ok(r)) => match r.into_value::<serde_json::Value>() {
            Ok(v) => {
                if v.get("error").and_then(|x| x.as_str()).is_some() {
                    // Fall back to keyboard-driving the native control.
                    return select_via_keyboard(&page, &sel, &b.value).await;
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
                Json(serde_json::json!({ "ok": true,
                    "message": format!("selected {:?}", v.get("text").and_then(|x| x.as_str()).unwrap_or(&b.value)) }))
            }
            Err(e) => err(format!("decode select failed: {e:#}")),
        },
        Ok(Err(e)) => err(friendly_cdp_error(s.port, "select failed", e)),
        Err(_) => err(format!("select timed out after {}s", CDP_TIMEOUT.as_secs())),
    }
}

/// Fallback: focus the select and type the option text (native control
/// type-ahead), confirming with Enter.
async fn select_via_keyboard(page: &Page, sel: &str, want: &str) -> Json<serde_json::Value> {
    let el = match page.find_element(sel).await {
        Ok(el) => el,
        Err(e) => return err(format!("element not found for `{sel}`: {e:#}")),
    };
    if el.click().await.is_err() {
        return err("focus failed".into());
    }
    for c in want.chars().take(40) {
        let _ = el.press_key(c.to_string()).await;
    }
    let _ = el.press_key("Enter").await;
    tokio::time::sleep(Duration::from_millis(120)).await;
    ok(&format!("selected (via keyboard) {want:?}"))
}

/// Forward one raw keyboard event to the page (powers UI keyboard-capture mode).
async fn api_key(State(s): State<AppState>, Json(b): Json<KeyReq>) -> Json<serde_json::Value> {
    let (cmd, is_down) = match key_params(&b) {
        Ok(x) => x,
        Err(e) => return err(e),
    };
    let (tab_id, page) = tab!(&s, b.tab);
    // Keystrokes are intentionally not logged: at ~2 events per key they'd
    // drown the action log. Failures still surface via the API response.
    // Still touch the tab (down only — up would double-pulse every keystroke).
    if is_down {
        s.mark_action(tab_id, "key").await;
    }
    match page.execute(cmd).await {
        Ok(_) => Json(serde_json::json!({ "ok": true })),
        Err(e) => err(format!("key event failed: {e:#}")),
    }
}

/// Upper bound for one `/api/input-batch` request.
const MAX_INPUT_BATCH: usize = 64;

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum InputEvent {
    Key(Box<KeyReq>),
    Wheel(WheelReq),
}

#[derive(Deserialize)]
struct InputBatchReq {
    /// Tab id (default: active tab). Per-event `tab` fields are ignored.
    #[serde(default)]
    tab: Option<u32>,
    events: Vec<InputEvent>,
}

/// Ordered human input in one round trip (UI keyboard capture and wheel).
/// Every event is validated before any runs; events then run strictly in
/// order and stop at the first failure. `done` says how many ran, so the
/// caller never needs to resend (and never duplicates) an event.
async fn api_input_batch(State(s): State<AppState>, Json(b): Json<InputBatchReq>) -> Json<serde_json::Value> {
    use chromiumoxide::cdp::browser_protocol::input::DispatchKeyEventParams;
    enum Cmd<'a> {
        Key(Box<DispatchKeyEventParams>, bool),
        Wheel(&'a WheelReq),
    }
    if b.events.is_empty() || b.events.len() > MAX_INPUT_BATCH {
        return err(format!("events must hold 1..={MAX_INPUT_BATCH} items"));
    }
    let mut cmds = Vec::with_capacity(b.events.len());
    for (i, event) in b.events.iter().enumerate() {
        let cmd = match event {
            InputEvent::Key(k) => key_params(k).map(|(cmd, down)| Cmd::Key(Box::new(cmd), down)),
            InputEvent::Wheel(w) => validate_wheel(w).map(|_| Cmd::Wheel(w)),
        };
        match cmd {
            Ok(cmd) => cmds.push(cmd),
            Err(e) => return Json(serde_json::json!({ "ok": false, "done": 0, "error": format!("event {i}: {e}") })),
        }
    }
    let (tab_id, page) = tab!(&s, b.tab);
    if cmds.iter().any(|c| matches!(c, Cmd::Key(_, true))) {
        s.mark_action(tab_id, "key").await;
    }
    if cmds.iter().any(|c| matches!(c, Cmd::Wheel(_))) {
        s.mark_action(tab_id, "wheel").await;
    }
    let total = cmds.len();
    for (done, cmd) in cmds.into_iter().enumerate() {
        let result = match cmd {
            Cmd::Key(cmd, _) => match tokio::time::timeout(CDP_TIMEOUT, page.execute(*cmd)).await {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(e)) => Err(format!("key event failed: {e:#}")),
                Err(_) => Err("key event timed out".to_string()),
            },
            Cmd::Wheel(w) => match tokio::time::timeout(CDP_TIMEOUT, dispatch_wheel(&page, w)).await {
                Ok(r) => r,
                Err(_) => Err("wheel timed out".to_string()),
            },
        };
        if let Err(e) = result {
            return Json(serde_json::json!({ "ok": false, "done": done, "error": e }));
        }
    }
    Json(serde_json::json!({ "ok": true, "done": total }))
}

/// Build the CDP key event for one UI keystroke; also reports key-down.
fn key_params(
    b: &KeyReq,
) -> Result<(chromiumoxide::cdp::browser_protocol::input::DispatchKeyEventParams, bool), String> {
    use chromiumoxide::cdp::browser_protocol::input::{DispatchKeyEventParams, DispatchKeyEventType};
    let is_up = b.event.eq_ignore_ascii_case("up");
    let is_down = b.event.eq_ignore_ascii_case("down") || b.event.eq_ignore_ascii_case("press");
    if !is_up && !is_down {
        return Err("event must be \"down\" or \"up\"".into());
    }
    if b.key.is_empty() && b.text.is_empty() {
        return Err("key or text required".into());
    }
    if b.key.len() > 64 || b.code.len() > 64 || b.text.len() > 64 {
        return Err("key fields too long".into());
    }
    if !(0..=15).contains(&b.modifiers) {
        return Err("invalid modifiers".into());
    }
    // Mirror what a real browser sends: printable chars as keyDown+text (which
    // inserts the char), everything else as rawKeyDown; keyUp needs no text.
    // Enter inserts "\r" like a real keyboard: without text Chromium sends a
    // bare rawKeyDown and forms never submit. Ctrl/Meta chords never insert.
    let shortcut = b.modifiers & (2 | 4) != 0;
    let text = if shortcut {
        String::new()
    } else if b.key == "Enter" && is_down {
        "\r".to_string()
    } else {
        b.text.clone()
    };
    let ty = if is_up {
        DispatchKeyEventType::KeyUp
    } else if text.chars().count() == 1 {
        DispatchKeyEventType::KeyDown
    } else {
        DispatchKeyEventType::RawKeyDown
    };
    let mut cmd = DispatchKeyEventParams::builder()
        .r#type(ty)
        .modifiers(b.modifiers)
        .auto_repeat(b.repeat);
    // CDP key events don't run the platform's editing key bindings (macOS
    // never does), so name the common editing chords explicitly.
    if is_down && shortcut {
        if let Some(c) = editing_command(&b.key, b.modifiers & 8 != 0) {
            cmd = cmd.commands([c]);
        }
    }
    if !b.key.is_empty() {
        cmd = cmd.key(b.key.clone());
    }
    if !b.code.is_empty() {
        cmd = cmd.code(b.code.clone());
    }
    if b.key_code != 0 {
        cmd = cmd
            .windows_virtual_key_code(b.key_code)
            .native_virtual_key_code(b.key_code);
    }
    if is_down && text.chars().count() == 1 {
        cmd = cmd.text(text.clone()).unmodified_text(text);
    }
    cmd.build().map(|cmd| (cmd, is_down)).map_err(|e| format!("invalid key event: {e}"))
}

/// Blink editing command for a Ctrl/Cmd chord (`a` → selectAll, …).
fn editing_command(key: &str, shift: bool) -> Option<&'static str> {
    Some(match (key.to_ascii_lowercase().as_str(), shift) {
        ("a", false) => "selectAll",
        ("c", false) => "copy",
        ("x", false) => "cut",
        ("v", false) => "paste",
        ("z", false) => "undo",
        ("z", true) | ("y", false) => "redo",
        _ => return None,
    })
}

#[derive(Deserialize)]
struct ZoomReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    /// "in", "out" or "reset"
    #[serde(default = "default_zoom_action")]
    action: String,
}
fn default_zoom_action() -> String {
    "in".to_string()
}
async fn api_zoom(State(s): State<AppState>, Json(b): Json<ZoomReq>) -> Json<serde_json::Value> {
    let (tab_id, page) = tab!(&s, b.tab);
    let action = b.action.to_lowercase();
    if action != "in" && action != "out" && action != "reset" {
        return err(format!("unknown zoom action: {:?} (use in, out or reset)", b.action));
    }
    let zoom = {
        let mut t = s.tabs.lock().await;
        let ts = t.map.get_mut(&tab_id).unwrap();
        ts.zoom = step_zoom(ts.zoom, action.as_str());
        ts.zoom
    };
    s.push_log("zoom", &format!("tab {tab_id} -> {zoom}"));
    s.mark_action(tab_id, "zoom").await;
    apply_zoom(&page, zoom).await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    Json(serde_json::json!({ "ok": true, "zoom": zoom, "message": format!("zoom {zoom}") }))
}

#[derive(Deserialize, Default)]
struct ResizeReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    /// Viewport width in CSS pixels (200..=3840).
    #[serde(default)]
    width: Option<u32>,
    /// Viewport height in CSS pixels (200..=2160).
    #[serde(default)]
    height: Option<u32>,
    /// Device pixel ratio (0.5..=4.0, default 1.0 or preset default).
    #[serde(default)]
    dpr: Option<f64>,
    /// Emulate a mobile device (meta viewport + touch).
    #[serde(default)]
    mobile: Option<bool>,
    /// Named preset: desktop, desktop-lg, fhd, tablet, mobile/iphone, mobile-sm.
    #[serde(default)]
    preset: Option<String>,
    /// Reset to the default desktop viewport (1280x900, dpr 1, mobile false).
    #[serde(default)]
    reset: bool,
}

fn preset_viewport(name: &str) -> Option<ViewportState> {
    match name.trim().to_ascii_lowercase().as_str() {
        "desktop" | "default" => Some(ViewportState::default()),
        "desktop-lg" | "laptop" => Some(ViewportState { width: 1440, height: 900, dpr: 1.0, mobile: false }),
        "fhd" | "1080p" => Some(ViewportState { width: 1920, height: 1080, dpr: 1.0, mobile: false }),
        "tablet" | "ipad" => Some(ViewportState { width: 768, height: 1024, dpr: 2.0, mobile: true }),
        "mobile" | "iphone" => Some(ViewportState { width: 390, height: 844, dpr: 3.0, mobile: true }),
        "mobile-sm" | "iphone-se" => Some(ViewportState { width: 375, height: 667, dpr: 2.0, mobile: true }),
        _ => None,
    }
}

fn resolve_viewport_req(req: &ResizeReq) -> Result<ViewportState, String> {
    let mut vp = if req.reset {
        ViewportState::default()
    } else if let Some(preset) = req.preset.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        preset_viewport(preset).ok_or_else(|| {
            format!(
                "unknown preset {preset:?} (use desktop, desktop-lg, fhd, tablet, mobile/iphone, or mobile-sm)"
            )
        })?
    } else {
        let w = req.width.ok_or_else(|| "missing width (provide width & height, a preset, or reset=true)".to_string())?;
        let h = req.height.ok_or_else(|| "missing height (provide width & height, a preset, or reset=true)".to_string())?;
        ViewportState { width: w, height: h, dpr: 1.0, mobile: false }
    };
    if !req.reset {
        if let Some(w) = req.width {
            vp.width = w;
        }
        if let Some(h) = req.height {
            vp.height = h;
        }
        if let Some(dpr) = req.dpr {
            vp.dpr = dpr;
        }
        if let Some(mobile) = req.mobile {
            vp.mobile = mobile;
        }
    }
    if !(200..=3840).contains(&vp.width) {
        return Err(format!("width {} out of range (200..=3840)", vp.width));
    }
    if !(200..=2160).contains(&vp.height) {
        return Err(format!("height {} out of range (200..=2160)", vp.height));
    }
    if !vp.dpr.is_finite() || !(0.5..=4.0).contains(&vp.dpr) {
        return Err(format!("dpr {} out of range (0.5..=4.0)", vp.dpr));
    }
    Ok(vp)
}

async fn apply_viewport(page: &Page, vp: &ViewportState) -> Result<(), String> {
    use chromiumoxide::cdp::browser_protocol::emulation::{
        SetDeviceMetricsOverrideParams, SetTouchEmulationEnabledParams,
    };
    let metrics = SetDeviceMetricsOverrideParams::new(
        vp.width as i64,
        vp.height as i64,
        vp.dpr,
        vp.mobile,
    );
    match tokio::time::timeout(CDP_TIMEOUT, page.execute(metrics)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return Err(format!("{e:#}")),
        Err(_) => return Err(format!("timed out after {}s", CDP_TIMEOUT.as_secs())),
    }
    let touch = SetTouchEmulationEnabledParams::new(vp.mobile);
    let _ = tokio::time::timeout(CDP_TIMEOUT, page.execute(touch)).await;
    Ok(())
}

async fn api_resize(State(s): State<AppState>, Json(b): Json<ResizeReq>) -> Json<serde_json::Value> {
    let vp = match resolve_viewport_req(&b) {
        Ok(vp) => vp,
        Err(e) => return err(e),
    };
    let (tab_id, page) = tab!(&s, b.tab);
    if let Err(e) = apply_viewport(&page, &vp).await {
        return err(friendly_cdp_error(s.port, "resize failed", e));
    }
    with_tab(&s, tab_id, |ts| {
        ts.viewport = vp.clone();
        ts.last_screenshot_dims = None;
    })
    .await;
    let mode = if vp.mobile { ", mobile" } else { "" };
    let desc = format!("{}x{} (dpr {}{mode})", vp.width, vp.height, vp.dpr);
    s.push_log("resize", &format!("tab {tab_id} -> {desc}"));
    s.mark_action(tab_id, "resize").await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    Json(serde_json::json!({
        "ok": true,
        "tab": tab_id,
        "viewport": vp,
        "message": format!("viewport {desc}"),
    }))
}

#[derive(Deserialize)]
struct InsertReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    text: String,
}
/// Insert text at the cursor as if typed (single trusted `Input.insertText`).
/// Focus the target first (click it) — replaces any current selection, so it
/// doubles as fast paste into editors like Monaco/CodeMirror.
async fn api_insert(State(s): State<AppState>, Json(b): Json<InsertReq>) -> Json<serde_json::Value> {
    use chromiumoxide::cdp::browser_protocol::input::InsertTextParams;
    if b.text.is_empty() {
        return err("empty text".into());
    }
    let (tab_id, page) = tab!(&s, b.tab);
    s.push_log("insert", &format!("{} chars", b.text.chars().count()));
    s.mark_action(tab_id, "insert").await;
    match tokio::time::timeout(CDP_TIMEOUT, page.execute(InsertTextParams::new(b.text))).await {
        Ok(Ok(_)) => {
            tokio::time::sleep(Duration::from_millis(60)).await;
            ok("inserted")
        }
        Ok(Err(e)) => err(friendly_cdp_error(s.port, "insert failed", e)),
        Err(_) => err(format!("insert timed out after {}s", CDP_TIMEOUT.as_secs())),
    }
}

#[derive(Deserialize)]
struct TypeRawReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    text: String,
}
/// Type text as individual trusted keystrokes (one `Input.insertText` per char).
/// Slower than /api/insert but indistinguishable from real typing — use for
/// editors (Monaco/CodeMirror) that reformat or reject bulk pastes.
async fn api_type_raw(State(s): State<AppState>, Json(b): Json<TypeRawReq>) -> Json<serde_json::Value> {
    use chromiumoxide::cdp::browser_protocol::input::InsertTextParams;
    if b.text.is_empty() {
        return err("empty text".into());
    }
    let (tab_id, page) = tab!(&s, b.tab);
    s.push_log("type-raw", &format!("{} chars", b.text.chars().count()));
    s.mark_action(tab_id, "type").await;
    for c in b.text.chars() {
        let s_ = c.to_string();
        // CDP insertText needs at least one char; newlines are fine.
        if s_.is_empty() {
            continue;
        }
        if let Err(e) = page.execute(InsertTextParams::new(s_)).await {
            return err(format!("type-raw failed: {e:#}"));
        }
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    ok("typed")
}

#[derive(Deserialize)]
struct WaitReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    /// Snapshot ref ("12"), `css=` selector or plain CSS to wait for.
    target: String,
    /// Total wait budget in seconds.
    #[serde(default = "default_wait_timeout")]
    timeout: u64,
    /// When true, wait until the target *disappears* instead of appears.
    #[serde(default)]
    gone: bool,
}
fn default_wait_timeout() -> u64 {
    15
}
/// Block (server-side polling) until an element appears — or disappears with
/// `"gone": true`. Replaces agent sleep/retry loops and kills the
/// snapshot-right-after-navigation race.
async fn api_wait(State(s): State<AppState>, Json(b): Json<WaitReq>) -> Json<serde_json::Value> {
    let (tab_id, page) = tab!(&s, b.tab);
    let budget = b.timeout.clamp(1, 120);
    let probe_js = format!(
        "{WAIT_PROBE_PREFIX}({})",
        serde_json::to_string(&b.target).unwrap()
    );
    s.push_log(
        "wait",
        &format!("tab {tab_id} <- {:?}{}", b.target, if b.gone { " (gone)" } else { "" }),
    );
    s.mark_action(tab_id, "wait").await;
    let start = tokio::time::Instant::now();
    let wait = async {
        // Tag refs first so waiting on a snapshot ref works right after navigation.
        // Keep the OOPIF connection from that snapshot for probing; refresh
        // it periodically so frames that load later are found too.
        let mut oopifs = snapshot_all(&s, &page).await.ok().and_then(|sn| sn.oopifs);
        let mut last_attach = tokio::time::Instant::now();
        loop {
            let present = match tokio::time::timeout(CDP_TIMEOUT, page.evaluate(probe_js.as_str())).await {
                Ok(Ok(ev)) => match ev.into_value::<serde_json::Value>() {
                    Ok(v) if v.get("hit").and_then(|h| h.as_bool()) == Some(true) => Some(true),
                    Ok(v) => {
                        let xo = v.get("xo").and_then(|n| n.as_u64()).unwrap_or(0);
                        if xo == 0 {
                            oopifs = None;
                            Some(false)
                        } else {
                            if oopifs.is_none() || last_attach.elapsed() > Duration::from_secs(2) {
                                oopifs = attach_oopifs(&s, &page).await;
                                last_attach = tokio::time::Instant::now();
                            }
                            match oopifs.as_mut() {
                                Some(o) => Some(oopif_probe(o, &probe_js).await),
                                None => Some(false),
                            }
                        }
                    }
                    Err(_) => None,
                },
                Ok(Err(e)) => {
                    let msg = format!("{e:#}");
                    if is_tab_gone_msg(&msg) {
                        return err(tab_gone_msg(s.port));
                    }
                    if is_browser_gone_msg(&msg) {
                        return Json(gone_err(s.port));
                    }
                    None
                }
                Err(_) => None,
            };
            if present == Some(!b.gone) {
                let after = start.elapsed().as_secs_f64();
                return Json(serde_json::json!({ "ok": true, "tab": tab_id,
                    "message": format!("wait satisfied after {after:.1}s ({} {})",
                        b.target, if b.gone { "gone" } else { "present" }) }));
            }
            tokio::time::sleep(SELECTOR_POLL_INTERVAL).await;
        }
    };
    match tokio::time::timeout_at(start + Duration::from_secs(budget), wait).await {
        Ok(result) => result,
        Err(_) => err(format!(
            "wait timed out after {budget}s: {:?} never {} (page may still be loading — raise --timeout or re-check `lb snapshot`)",
            b.target,
            if b.gone { "disappeared" } else { "appeared" }
        )),
    }
}

/// True when the wait probe hits in any attached cross-origin frame.
async fn oopif_probe(o: &mut crate::oopif::Oopifs, probe_js: &str) -> bool {
    for i in 0..o.frames.len() {
        if let Ok(Ok(v)) = tokio::time::timeout(CDP_TIMEOUT, o.eval(i, probe_js)).await {
            if v.get("hit").and_then(|h| h.as_bool()) == Some(true) {
                return true;
            }
        }
    }
    false
}

#[derive(Deserialize)]
struct ContentReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    /// Snapshot ref, `css=` selector or plain CSS. Default: whole page body.
    #[serde(default)]
    target: Option<String>,
    /// Max characters returned (default 8000, cap 100000).
    #[serde(default = "default_content_max")]
    max: usize,
}
fn default_content_max() -> usize {
    8000
}

/// Shared implementation for /api/text and /api/html.
async fn read_content(
    s: &AppState,
    tab: Option<u32>,
    target: &Option<String>,
    max: usize,
    kind: &str,
) -> Json<serde_json::Value> {
    let (tab_id, page) = tab!(s, tab);
    let max = max.clamp(1, 100_000);
    let prop = if kind == "text" { "\"innerText\"" } else { "\"outerHTML\"" };
    let js = match target {
        Some(t) => {
            let sel = target_to_selector(t);
            format!(
                "(() => {{ const el = document.querySelector({sel}); if (el) return el[{prop}]; \
                 const frames = document.querySelectorAll('iframe'); \
                 for (const f of frames) {{ try {{ const d = f.contentDocument; if (d) {{ const hit = d.querySelector({sel}); if (hit) return hit[{prop}]; }} }} catch (e) {{}} }} \
                 return null; }})()",
                sel = serde_json::to_string(&sel).unwrap()
            )
        }
        None => format!("document.body ? document.body[{prop}] : document.documentElement[{prop}]"),
    };
    match tokio::time::timeout(CDP_TIMEOUT, page.evaluate(js.as_str())).await {
        Ok(Ok(ev)) => match ev.into_value::<Option<String>>() {
            Ok(Some(content)) => {
                let truncated = content.len() > max;
                let clipped: String = content.chars().take(max).collect();
                Json(serde_json::json!({ "ok": true, "tab": tab_id,
                    "content": clipped, "truncated": truncated, "chars": content.len() }))
            }
            _ => err(format!(
                "no such element (run `lb snapshot` first){}",
                target.as_ref().map(|t| format!(": {t}")).unwrap_or_default()
            )),
        },
        Ok(Err(e)) => err(friendly_cdp_error(s.port, &format!("{kind} failed"), e)),
        Err(_) => err(format!("{kind} timed out after {}s", CDP_TIMEOUT.as_secs())),
    }
}

async fn api_text(State(s): State<AppState>, Json(b): Json<ContentReq>) -> Json<serde_json::Value> {
    s.push_log(
        "text",
        &format!("tab {} <- {}", b.tab.unwrap_or(0), b.target.as_deref().unwrap_or("body")),
    );
    read_content(&s, b.tab, &b.target, b.max, "text").await
}

async fn api_html(State(s): State<AppState>, Json(b): Json<ContentReq>) -> Json<serde_json::Value> {
    s.push_log(
        "html",
        &format!("tab {} <- {}", b.tab.unwrap_or(0), b.target.as_deref().unwrap_or("body")),
    );
    read_content(&s, b.tab, &b.target, b.max, "html").await
}

#[derive(Deserialize)]
struct UploadReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    /// Snapshot ref or CSS selector of an `<input type=file>`.
    target: String,
    /// Local file path to attach (must exist on the machine running `lb web`).
    file: String,
}
/// Attach a local file to a file input via CDP `DOM.setFileInputFiles` —
/// the only automation-safe way (typing a path into the input does nothing).
async fn api_upload(State(s): State<AppState>, Json(b): Json<UploadReq>) -> Json<serde_json::Value> {
    use chromiumoxide::cdp::browser_protocol::dom::SetFileInputFilesParams;
    let sel = target_to_selector(&b.target);
    let (tab_id, page) = tab!(&s, b.tab);
    let abs = match std::fs::canonicalize(&b.file) {
        Ok(p) => p,
        Err(_) => return err(format!("file not found: {:?} (path is resolved on the `lb web` machine)", b.file)),
    };
    if !abs.is_file() {
        return err(format!("not a file: {}", abs.display()));
    }
    s.push_log("upload", &format!("{sel} <- {}", abs.display()));
    s.mark_action(tab_id, "upload").await;
    let run = async {
        if !b.target.trim().starts_with("css=") && b.target.trim().parse::<u32>().is_ok() {
            let _ = snapshot_all(&s, &page).await;
        }
        let el = page
            .find_element(&sel)
            .await
            .map_err(|_| format!("element not found for `{sel}` (run `lb snapshot` first)"))?;
        // Refuse non-file inputs with a clear message instead of a silent no-op.
        let kind_js = format!(
            "(() => {{ const el = document.querySelector({}); if (!el) return 'missing'; return (el.tagName + '/' + (el.getAttribute('type') || '')).toLowerCase(); }})()",
            serde_json::to_string(&sel).unwrap()
        );
        let kind: String = page
            .evaluate(kind_js.as_str())
            .await
            .map_err(|e| format!("upload probe failed: {e:#}"))?
            .into_value()
            .unwrap_or_default();
        if kind != "input/file" {
            return Err(format!("`{sel}` is {kind}, not a file input (need <input type=file>)"));
        }
        let params = SetFileInputFilesParams::builder()
            .files(vec![abs.to_string_lossy().to_string()])
            .backend_node_id(el.backend_node_id)
            .build()
            .map_err(|e| format!("upload failed to build request: {e:?}"))?;
        page.execute(params)
            .await
            .map(|_| ())
            .map_err(|e| format!("upload failed: {e:#}"))?;
        tokio::time::sleep(Duration::from_millis(150)).await;
        Ok(format!("attached {} to {sel}", abs.display()))
    };
    match tokio::time::timeout(CDP_TIMEOUT, run).await {
        Ok(Ok(msg)) => ok(&msg),
        Ok(Err(e)) => err(e),
        Err(_) => err(format!("upload timed out after {}s", CDP_TIMEOUT.as_secs())),
    }
}

/// Files downloaded through the browser (see download behavior set at
/// startup), newest first. Downloads previously fired and vanished with no
/// feedback; now they land here and are listable.
async fn api_downloads(State(s): State<AppState>) -> Json<serde_json::Value> {
    let dir = s.download_dir.clone();
    let mut files = vec![];
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.filter_map(|e| e.ok()) {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            // Skip in-progress Chromium downloads.
            if path.extension().and_then(|x| x.to_str()) == Some("crdownload") {
                continue;
            }
            let meta = entry.metadata().ok();
            let bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
            let modified = meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            files.push(serde_json::json!({
                "name": entry.file_name().to_string_lossy(),
                "bytes": bytes,
                "modified": modified,
                "path": path.to_string_lossy(),
            }));
        }
    }
    files.sort_by(|a, b| {
        b.get("modified").and_then(|x| x.as_u64()).cmp(&a.get("modified").and_then(|x| x.as_u64()))
    });
    Json(serde_json::json!({ "ok": true, "dir": dir, "files": files }))
}

#[derive(Deserialize)]
struct HoverReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    #[serde(default)]
    x: Option<f64>,
    #[serde(default)]
    y: Option<f64>,
    /// Snapshot ref or CSS selector to hover instead of coordinates
    /// (resolves main-frame and same-origin iframe elements).
    #[serde(default)]
    target: Option<String>,
}
/// Move the mouse without clicking (drives :hover states, tooltips, menus).
/// Deliberately unlogged — hover fires continuously.
async fn api_hover(State(s): State<AppState>, Json(b): Json<HoverReq>) -> Json<serde_json::Value> {
    let (_tab_id, page) = tab!(&s, b.tab);
    let (x, y) = match (&b.target, b.x, b.y) {
        (Some(t), _, _) => {
            let sel = target_to_selector(t);
            // Ensure refs exist (snapshot tags elements) — same as click.
            if t.trim().parse::<u32>().is_ok() {
                if let Ok(mut snap) = snapshot_all(&s, &page).await {
                    if let Some((idx, r)) = snap.oopif_owner(t) {
                        let o = snap.oopifs.as_mut().unwrap();
                        let (x, y) = match oopif_point(o, idx, r).await {
                            Ok(p) => p,
                            Err(e) => return err(e),
                        };
                        return match tokio::time::timeout(CDP_TIMEOUT, page.move_mouse(chromiumoxide::layout::Point::new(x, y))).await {
                            Ok(Ok(_)) => Json(serde_json::json!({ "ok": true, "x": x, "y": y })),
                            Ok(Err(e)) => err(friendly_cdp_error(s.port, "hover failed", e)),
                            Err(_) => err(format!("hover timed out after {}s", CDP_TIMEOUT.as_secs())),
                        };
                    }
                }
            }
            // Main-frame fast path: bounding rect via JS.
            let rect_js = format!(
                "(() => {{ const el = document.querySelector({}); if (!el) return null; const r = el.getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; }})()",
                serde_json::to_string(&sel).unwrap()
            );
            let direct: Option<(f64, f64)> =
                match tokio::time::timeout(CDP_TIMEOUT, page.evaluate(rect_js.as_str())).await {
                    Ok(Ok(ev)) => ev.into_value::<Vec<f64>>().ok().and_then(|pt| {
                        (pt.len() == 2 && pt[0].is_finite() && pt[1].is_finite()).then_some((pt[0], pt[1]))
                    }),
                    _ => None,
                };
            match direct.or(ref_coords(&page, t).await) {
                Some(pt) => pt,
                None => return err(format!("element not found for `{sel}` (run `lb snapshot` first)")),
            }
        }
        (None, Some(x), Some(y)) => (x, y),
        _ => return err("hover needs x+y coordinates or a target (see `lb hover --help`)".into()),
    };
    if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
        return err("invalid coordinates".into());
    }
    match tokio::time::timeout(
        CDP_TIMEOUT,
        page.move_mouse(chromiumoxide::layout::Point::new(x, y)),
    )
    .await
    {
        Ok(Ok(_)) => Json(serde_json::json!({ "ok": true })),
        Ok(Err(e)) => err(friendly_cdp_error(s.port, "hover failed", e)),
        Err(_) => err(format!("hover timed out after {}s", CDP_TIMEOUT.as_secs())),
    }
}

#[derive(Deserialize)]
struct WheelReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    x: f64,
    y: f64,
    #[serde(default)]
    dx: f64,
    #[serde(default)]
    dy: f64,
}
/// Trackpad-style wheel event at viewport coordinates: scrolls whatever is
/// under the cursor (inner containers included), unlike /api/scroll which
/// always scrolls the whole page.
/// Largest accepted wheel delta per axis (CSS px).
const MAX_WHEEL_DELTA: f64 = 10_000.0;

fn validate_wheel(b: &WheelReq) -> Result<(), String> {
    if ![b.x, b.y, b.dx, b.dy].iter().all(|v| v.is_finite()) || b.x < 0.0 || b.y < 0.0 {
        return Err("invalid wheel params".into());
    }
    // The UI caps merged ticks at 2000px per axis; reject anything absurd.
    if b.dx.abs() > MAX_WHEEL_DELTA || b.dy.abs() > MAX_WHEEL_DELTA {
        return Err(format!("wheel delta beyond {MAX_WHEEL_DELTA}px"));
    }
    Ok(())
}

async fn dispatch_wheel(page: &Page, b: &WheelReq) -> Result<(), String> {
    use chromiumoxide::cdp::browser_protocol::input::{DispatchMouseEventParams, DispatchMouseEventType};
    if let Err(e) = page.move_mouse(chromiumoxide::layout::Point::new(b.x, b.y)).await {
        return Err(format!("mouse move failed: {e:#}"));
    }
    let params = DispatchMouseEventParams::builder()
        .r#type(DispatchMouseEventType::MouseWheel)
        .x(b.x)
        .y(b.y)
        .delta_x(b.dx)
        .delta_y(b.dy)
        .build()
        .unwrap();
    page.execute(params).await.map(|_| ()).map_err(|e| format!("wheel failed: {e:#}"))
}

async fn api_wheel(State(s): State<AppState>, Json(b): Json<WheelReq>) -> Json<serde_json::Value> {
    if let Err(e) = validate_wheel(&b) {
        return err(e);
    }
    let (tab_id, page) = tab!(&s, b.tab);
    s.mark_action(tab_id, "wheel").await;
    match tokio::time::timeout(CDP_TIMEOUT, dispatch_wheel(&page, &b)).await {
        Ok(Ok(_)) => {
            tokio::time::sleep(Duration::from_millis(60)).await;
            ok("wheeled")
        }
        Ok(Err(e)) => err(e),
        Err(_) => err(format!("wheel timed out after {}s", CDP_TIMEOUT.as_secs())),
    }
}

#[derive(Deserialize)]
struct DragReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    #[serde(default = "default_drag_steps")]
    steps: u32,
    /// "human" when triggered from the web UI; anything else = agent.
    #[serde(default)]
    by: String,
}
fn default_drag_steps() -> u32 {
    10
}
/// Mouse drag from (x1,y1) to (x2,y2): text selection, sliders, resize
/// handles, drag-and-drop.
async fn api_drag(State(s): State<AppState>, Json(b): Json<DragReq>) -> Json<serde_json::Value> {
    use chromiumoxide::cdp::browser_protocol::input::{
        DispatchMouseEventParams, DispatchMouseEventType, MouseButton,
    };
    if ![b.x1, b.y1, b.x2, b.y2].iter().all(|v| v.is_finite()) {
        return err("invalid drag coords".into());
    }
    let steps = b.steps.clamp(2, 50) as usize;
    let (tab_id, page) = tab!(&s, b.tab);
    s.push_log("drag", &format!("({},{}) -> ({},{})", b.x1, b.y1, b.x2, b.y2));
    s.mark_action(tab_id, "drag").await;
    s.set_cursor(tab_id, b.x1, b.y1, "drag", &b.by).await;
    // Field recipe mirrors Puppeteer's Mouse exactly (verified against
    // puppeteer-core 25: moves carry button+buttons, press carries
    // buttons=1 AFTER engaging, release carries buttons=0 AFTER clearing).
    let run = async {
        page
            .execute(
                DispatchMouseEventParams::builder()
                    .r#type(DispatchMouseEventType::MouseMoved)
                    .x(b.x1)
                    .y(b.y1)
                    .modifiers(0)
                    .buttons(0)
                    .button(MouseButton::None)
                    .build()
                    .unwrap(),
            )
            .await?;
        // NB: no click_count on press — a real mousedown carries none, and
        // sending one suppresses drag initiation (clicks complete on release).
        page
            .execute(
                DispatchMouseEventParams::builder()
                    .r#type(DispatchMouseEventType::MousePressed)
                    .x(b.x1)
                    .y(b.y1)
                    .modifiers(0)
                    .button(MouseButton::Left)
                    .buttons(1)
                    .build()
                    .unwrap(),
            )
            .await?;
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            page
                .execute(
                    DispatchMouseEventParams::builder()
                        .r#type(DispatchMouseEventType::MouseMoved)
                        .x(b.x1 + (b.x2 - b.x1) * t)
                        .y(b.y1 + (b.y2 - b.y1) * t)
                        .modifiers(0)
                        .button(MouseButton::Left)
                        .buttons(1)
                        .build()
                        .unwrap(),
                )
                .await?;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        page
            .execute(
                DispatchMouseEventParams::builder()
                    .r#type(DispatchMouseEventType::MouseReleased)
                    .x(b.x2)
                    .y(b.y2)
                    .button(MouseButton::Left)
                    .click_count(1)
                    .build()
                    .unwrap(),
            )
            .await?;
        anyhow::Ok(())
    };
    match tokio::time::timeout(CDP_TIMEOUT + Duration::from_secs(10), run).await {
        Ok(Ok(())) => {
            s.set_cursor(tab_id, b.x2, b.y2, "drag", &b.by).await;
            tokio::time::sleep(Duration::from_millis(120)).await;
            ok("dragged")
        }
        Ok(Err(e)) => err(friendly_cdp_error(s.port, "drag failed", e)),
        Err(_) => err(format!("drag timed out after {}s", (CDP_TIMEOUT + Duration::from_secs(10)).as_secs())),
    }
}

/// Viewport metrics for mapping screenshot pixels → page coordinates.
async fn api_metrics(
    State(s): State<AppState>,
    Query(q): Query<TabQuery>,
) -> Json<serde_json::Value> {
    let (_tab_id, page) = tab!(&s, q.tab);
    const METRICS_JS: &str = "({w: window.innerWidth, h: window.innerHeight, dpr: window.devicePixelRatio || 1, sx: window.scrollX, sy: window.scrollY})";
    match tokio::time::timeout(CDP_TIMEOUT, page.evaluate(METRICS_JS)).await {
        Ok(Ok(r)) => match r.into_value::<serde_json::Value>() {
            Ok(m) => Json(serde_json::json!({ "ok": true, "metrics": m })),
            Err(e) => err(format!("decode metrics failed: {e:#}")),
        },
        Ok(Err(e)) => err(friendly_cdp_error(s.port, "metrics failed", e)),
        Err(_) => err(format!("metrics timed out after {}s", CDP_TIMEOUT.as_secs())),
    }
}

#[derive(Deserialize)]
struct HandoverReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    message: String,
}
async fn api_handover_request(
    State(s): State<AppState>,
    Json(b): Json<HandoverReq>,
) -> Json<serde_json::Value> {
    let (tab_id, _page) = tab!(&s, b.tab);
    {
        let mut t = s.tabs.lock().await;
        let ho = &mut t.map.get_mut(&tab_id).unwrap().handover;
        ho.active = true;
        ho.message = b.message.clone();
        ho.claimed = false;
        ho.requested_at = Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    }
    s.push_log("handover/request", &format!("tab {tab_id}: {}", b.message));
    s.mark_action(tab_id, "handover").await;
    Json(serde_json::json!({ "ok": true, "tab": tab_id, "message": "handover requested — human should take over the browser window, then click Done in the web UI" }))
}

#[derive(Deserialize)]
struct ClaimReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
    #[serde(default)]
    message: String,
}
/// Human proactively claims control from the web UI (no agent request needed).
async fn api_handover_claim(
    State(s): State<AppState>,
    Json(b): Json<ClaimReq>,
) -> Json<serde_json::Value> {
    let (tab_id, _page) = tab!(&s, b.tab);
    let msg = if b.message.trim().is_empty() {
        "Human claimed control from the web UI.".to_string()
    } else {
        b.message.clone()
    };
    {
        let mut t = s.tabs.lock().await;
        let ho = &mut t.map.get_mut(&tab_id).unwrap().handover;
        ho.active = true;
        ho.message = msg.clone();
        ho.claimed = true;
        ho.requested_at = Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    }
    s.push_log("handover/claim", &format!("tab {tab_id}: {msg}"));
    Json(serde_json::json!({ "ok": true, "message": "control claimed — the agent should hold off until you click Done in the web UI" }))
}

async fn api_handover_get(
    State(s): State<AppState>,
    Query(q): Query<TabQuery>,
) -> Json<serde_json::Value> {
    let (tab_id, _page) = tab!(&s, q.tab);
    let ho = s.tabs.lock().await.map.get(&tab_id).unwrap().handover.clone();
    Json(serde_json::json!({ "ok": true, "tab": tab_id, "active": ho.active, "claimed": ho.claimed, "message": ho.message, "requested_at": ho.requested_at }))
}

async fn api_handover_done(
    State(s): State<AppState>,
    Query(q): Query<TabQuery>,
) -> Json<serde_json::Value> {
    let (tab_id, _page) = tab!(&s, q.tab);
    with_tab(&s, tab_id, |ts| ts.handover.active = false).await;
    s.push_log("handover/done", &format!("tab {tab_id}: human returned control to agent"));
    ok("handover complete — agent may continue (re-run `lb snapshot`)")
}

async fn api_log(State(s): State<AppState>) -> Json<serde_json::Value> {
    let entries = s.log.lock().await.clone();
    Json(serde_json::json!({ "ok": true, "entries": entries }))
}

/// List all tabs with basic info for quick overview.
///
/// Each tab is probed with a short timeout and falls back to its last known
/// URL: one wedged renderer (JS dialog, crashed target) must never hang the
/// whole listing — that used to brick `lb list`, `lb close` and `lb web link`
/// daemon-wide (stale tabs are flagged so callers can see it).
async fn api_tabs(State(s): State<AppState>) -> Json<serde_json::Value> {
    // Adopt page-opened tabs first so the tab strip shows target=_blank links.
    reconcile_tabs(&s).await;
    // Snapshot ids first so we don't hold the lock across CDP calls.
    let me = current_session().id;
    let (ids, active) = {
        let t = s.tabs.lock().await;
        // Agents see their own current tab as "active".
        let active = me.as_ref().and_then(|o| t.owner_active.get(o).copied()).unwrap_or(t.active);
        (t.map.keys().copied().collect::<Vec<_>>(), active)
    };
    let mut tabs = vec![];
    for id in ids {
        let (page, last_url, handover_active, last_action, last_action_at, owner, idle) = {
            let t = s.tabs.lock().await;
            match t.map.get(&id) {
                Some(ts) => (ts.page.clone(), ts.last_url.clone(), ts.handover.active, ts.last_action.clone(), ts.last_action_at.clone(), ts.owner.clone(), ts.last_used.elapsed().as_secs()),
                None => continue,
            }
        };
        let probe = async {
            let url = tokio::time::timeout(TAB_PROBE_TIMEOUT, page.url()).await.ok()?.ok()??;
            let title = tokio::time::timeout(TAB_PROBE_TIMEOUT, page.get_title()).await.ok()?.ok()?;
            Some((url, title))
        };
        let (url, title, stale) = match tokio::time::timeout(TAB_PROBE_TIMEOUT * 2, probe).await {
            Ok(Some((u, t))) => (u, t.unwrap_or_default(), false),
            _ => (last_url, String::new(), true),
        };
        tabs.push(serde_json::json!({
            "id": id,
            "active": id == active,
            "title": title,
            "url": url,
            "handover": handover_active,
            "stale": stale,
            "last_action": last_action,
            "last_action_at": last_action_at,
            // Agent session owning the tab (null = shared/human).
            "owner": owner,
            "mine": me.is_some() && owner == me,
            "idle_secs": idle,
        }));
    }
    tabs.sort_by_key(|t| t["id"].as_u64().unwrap_or(0));
    Json(serde_json::json!({ "ok": true, "tabs": tabs, "session": me, "max_tabs": s.max_tabs }))
}

#[derive(Deserialize)]
struct CloseReq {
    /// Tab id (default: active tab).
    #[serde(default)]
    tab: Option<u32>,
}
async fn api_close(State(s): State<AppState>, Json(b): Json<CloseReq>) -> Json<serde_json::Value> {
    let (tab_id, _page) = tab!(&s, b.tab);
    match close_tab_id(&s, tab_id).await {
        Ok(m) => ok(&m),
        Err(e) => err(e),
    }
}

/// Close one tab by id (no ownership check — callers resolve that).
/// Drops it from the map first, then closes the target in the background
/// with a timeout: a wedged renderer must not hang the close (this used
/// to make a poisoned tab unkillable). Never leaves the daemon tabless.
async fn close_tab_id(s: &AppState, tab_id: u32) -> Result<String, String> {
    let removed = s.tabs.lock().await.map.remove(&tab_id);
    let Some(ts) = removed else {
        return Err(format!("no such tab: {tab_id}"));
    };
    let url = if ts.last_url.is_empty() { "(unknown url)".to_string() } else { ts.last_url.clone() };
    let owner = ts.owner.clone();
    tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_secs(10), ts.page.close()).await;
    });
    s.push_log("close", &format!("tab {tab_id} ({url})"));
    let mut t = s.tabs.lock().await;
    // The owner's current tab falls back to its most recently used other tab.
    if let Some(o) = owner {
        if t.owner_active.get(&o) == Some(&tab_id) {
            let next = t
                .map
                .iter()
                .filter(|(_, x)| x.owner.as_deref() == Some(o.as_str()))
                .max_by_key(|(_, x)| x.last_used)
                .map(|(id, _)| *id);
            match next {
                Some(n) => t.owner_active.insert(o, n),
                None => t.owner_active.remove(&o),
            };
        }
    }
    if t.map.is_empty() {
        drop(t);
        let fresh = {
            let browser = s.browser.lock().await;
            tokio::time::timeout(CDP_TIMEOUT, browser.new_page(DEFAULT_START_URL)).await
        };
        return match fresh {
            Ok(Ok(fresh_page)) => {
                let mut t = s.tabs.lock().await;
                let id = t.next_id;
                t.next_id += 1;
                spawn_dialog_guard(fresh_page.clone(), s.log.clone(), id);
                t.map.insert(id, TabState::new(fresh_page, DEFAULT_START_URL.into()));
                t.active = id;
                Ok(format!("closed tab {tab_id}; opened fresh tab {id}"))
            }
            Ok(Err(e)) => Err(friendly_cdp_error(s.port, &format!("closed tab {tab_id} but fresh tab failed"), e)),
            Err(_) => Err(format!("closed tab {tab_id} but the fresh tab timed out — browser may be dead; restart with `lb web --port {} restart`", s.port)),
        };
    }
    if t.active == tab_id {
        // Prefer a shared tab for the UI, else the newest.
        t.active = t
            .map
            .iter()
            .filter(|(_, x)| x.owner.is_none())
            .map(|(id, _)| *id)
            .max()
            .unwrap_or_else(|| *t.map.keys().max().unwrap());
    }
    Ok(format!("closed tab {tab_id} ({url})"))
}

#[derive(Deserialize)]
struct ActivateReq {
    tab: u32,
}
async fn api_activate(State(s): State<AppState>, Json(b): Json<ActivateReq>) -> Json<serde_json::Value> {
    let (tab_id, page) = tab!(&s, Some(b.tab));
    s.tabs.lock().await.active = tab_id;
    // Best-effort: bring to front so a headed window follows the switch.
    let _ = tokio::time::timeout(Duration::from_secs(5), page.bring_to_front()).await;
    s.push_log("activate", &format!("tab {tab_id}"));
    s.mark_action(tab_id, "activate").await;
    ok(&format!("tab {tab_id} active"))
}

// ---------------------------------------------------------------------------
// Browser health + recovery (sleep/wake resilience).
//
// macOS lid-close → sleep suspends Chrome's renderers and can sever the CDP
// websocket without killing the daemon. Afterwards every CDP call fails with
// transport errors (screenshot → 502) and the only fix used to be manually
// switching the browser engine back and forth (which relaunches Chrome).
// These two endpoints make that recovery one click:
// - GET  /api/health  — cheap liveness probe (flag + real CDP round-trip).
// - POST /api/recover — relaunch the *same* binary/profile in-process,
//   resetting to a single New-Tab page (same as a switch that didn't happen).
// ---------------------------------------------------------------------------

/// True when the browser answers a real CDP round-trip within the budget.
/// `browser.pages()` is a handler-local query (no renderer involved), so a
/// failure here means the connection itself is dead — not just one bad tab.
async fn probe_browser(s: &AppState) -> bool {
    let browser = s.browser.lock().await;
    matches!(
        tokio::time::timeout(TAB_PROBE_TIMEOUT, browser.pages()).await,
        Ok(Ok(_))
    )
}

async fn api_health(State(s): State<AppState>) -> Json<serde_json::Value> {
    let alive_flag = browser_alive();
    let probe_ok = probe_browser(&s).await;
    if !probe_ok && alive_flag {
        // The handler hasn't exited (so the flag is stale-true) but no CDP
        // round-trip answers — e.g. post-sleep half-dead connection. Flag it
        // so error mapping tells tabs apart from a dead browser correctly.
        mark_browser_dead();
    }
    let tabs = s.tabs.lock().await.map.len();
    let status = if probe_ok { "ok" } else { "dead" };
    Json(serde_json::json!({
        "ok": true,
        "browser_alive": alive_flag && probe_ok,
        "probe": status,
        "tabs": tabs,
        "hint": if probe_ok { "browser is healthy" }
                else { "browser is dead (common after macOS sleep) — POST /api/recover or run `lb recover` to relaunch it in place (open tabs reset)" },
    }))
}

/// Relaunch the currently configured browser in-process (same binary +
/// profile — no engine switch needed). Recovers from a sleep-wedged Chrome
/// without restarting the daemon process.
async fn api_recover(State(s): State<AppState>) -> Json<serde_json::Value> {
    if probe_browser(&s).await {
        return ok("browser is healthy — no recovery needed");
    }
    s.push_log("browser", "recover requested (probed dead) — relaunching same engine");
    // Exclusive section (same lock ordering as the engine switch:
    // browser → launch → tabs) so concurrent recovers/switches serialize.
    let mut browser = s.browser.lock().await;
    {
        let _ = tokio::time::timeout(Duration::from_secs(10), browser.close()).await;
        let _ = tokio::time::timeout(Duration::from_secs(10), browser.wait()).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }
    let launch = s.launch.lock().await.clone();
    std::fs::create_dir_all(&launch.profile).ok();
    // The wedge case (post-sleep): the old Chromium is gone from CDP's view
    // but a process still holds the profile SingletonLock, which aborts the
    // relaunch below. Reap leftovers first (SIGKILL — a wedged process won't
    // answer TERM) so the fresh engine can take the profile.
    let reaped = crate::webctl::reap_profile_browsers(launch.profile.as_str());
    if reaped > 0 {
        s.push_log(
            "browser",
            &format!("recover reaped {reaped} leftover browser process(es)"),
        );
    }
    // A second daemon configured with the same profile keeps (re)launching
    // its own browser on it: recover would reap it, and it would reap ours.
    // Name it — "recover again" can't fix that, stopping one of them does.
    let sharing = crate::webctl::daemons_sharing_profile(launch.profile.as_str(), s.port);
    let sharing_note = if sharing.is_empty() {
        String::new()
    } else {
        let list: Vec<String> = sharing
            .iter()
            .map(|(pid, port)| format!("port {port} (pid {pid})"))
            .collect();
        let note = format!(
            " — warning: another lb daemon uses this same profile: {} — two daemons on one profile kill each other's browser; stop one (`lb web --port <port> stop`)",
            list.join(", ")
        );
        s.push_log("browser", note.trim_start_matches(" — "));
        note
    };
    let mut result = launch_with_page(&launch).await;
    if let Err(stage) = &result {
        // Something re-took the profile between the reap and the launch
        // (a holder still exiting, or a sibling daemon relaunching): reap
        // again and retry once before giving up.
        if is_profile_locked_msg(stage) {
            let again = crate::webctl::reap_profile_browsers(launch.profile.as_str());
            s.push_log(
                "browser",
                &format!("recover: profile still locked — reaped {again} more, retrying"),
            );
            tokio::time::sleep(Duration::from_millis(1000)).await;
            result = launch_with_page(&launch).await;
        }
    }
    match result {
        Ok((nb, page)) => {
            let bin = launch.chrome.clone().unwrap_or_else(|| "auto-detect".into());
            install_fresh_browser(&s, &mut browser, launch.clone(), nb, page).await;
            // Only report success once the new browser answers the same
            // probe /api/health uses — a launch that "succeeds" but leaves
            // the probe dead used to come back ok and the caller had no idea.
            let alive = matches!(
                tokio::time::timeout(TAB_PROBE_TIMEOUT, browser.pages()).await,
                Ok(Ok(_))
            );
            if !alive {
                mark_browser_dead();
                s.push_log("browser", "recover: relaunched browser failed the health probe");
                return err(format!(
                    "recover relaunched the browser but it does not answer the health probe{sharing_note} — restart the daemon (`lb web --port {} restart`)",
                    s.port
                ));
            }
            s.push_log("browser", &format!("recovered on {bin} (tabs reset)"));
            Json(serde_json::json!({ "ok": true,
                "browser_alive": true,
                "message": format!("browser relaunched on {bin} (open tabs were reset — re-open your pages){sharing_note}") }))
        }
        Err(stage) => {
            mark_browser_dead();
            err(format!("recover failed ({stage}){sharing_note} — try `lb web --port {} restart`", s.port))
        }
    }
}

// ---------------------------------------------------------------------------
// Browser manager (Settings → Browser): list / download / switch the Chrome
// binary without restarting the daemon process. Switching relaunches the
// browser in-process — open tabs are lost (same as a restart). Profiles are
// per browser kind (`<profile>` vs `<profile>-cloak`), so each kind keeps its
// own logins/cookies across switches.
// ---------------------------------------------------------------------------

/// Effective chrome path for `launch` (explicit `--chrome`, else auto-detect).
fn launch_chrome_path(launch: &LaunchConfig) -> Option<String> {
    if let Some(c) = launch.chrome.as_ref().filter(|c| !c.trim().is_empty()) {
        return Some(c.clone());
    }
    detect_chrome()
}

async fn api_browsers(State(s): State<AppState>) -> Json<serde_json::Value> {
    let launch = s.launch.lock().await.clone();
    let current_path = launch_chrome_path(&launch);
    let current_version = match &current_path {
        Some(p) => crate::cloak::binary_version(p).await,
        None => None,
    };
    let current_kind = match &current_path {
        Some(p) if p.contains(".cloakbrowser") || p.contains("cloak") => "cloak",
        Some(_) => "system",
        None => "unknown",
    };
    let system_path = detect_chrome();
    let system_version = match &system_path {
        Some(p) => crate::cloak::binary_version(p).await,
        None => None,
    };
    let cloak = crate::cloak::installed();
    // Latest free version (cached failure → None; UI falls back to the pin).
    let latest = tokio::time::timeout(
        Duration::from_secs(12),
        crate::cloak::latest_free_version(),
    )
    .await
    .ok()
    .flatten();
    let dl = s.cloak_dl.lock().await.clone();
    Json(serde_json::json!({
        "ok": true,
        "current": {"kind": current_kind, "path": current_path, "version": current_version},
        "system": {"path": system_path, "version": system_version},
        "cloak": cloak,
        "latest_free": latest,
        "fallback_free": crate::cloak::fallback_free_version(),
        "download": dl,
    }))
}

#[derive(Deserialize)]
struct BrowsersDownloadReq {
    /// Free-build version (default: newest discovered, pinned fallback offline).
    #[serde(default)]
    version: Option<String>,
}

async fn api_browsers_download(State(s): State<AppState>, Json(b): Json<BrowsersDownloadReq>) -> Json<serde_json::Value> {
    {
        let d = s.cloak_dl.lock().await;
        if matches!(
            d.phase,
            crate::cloak::DlPhase::Downloading | crate::cloak::DlPhase::Verifying | crate::cloak::DlPhase::Extracting
        ) {
            return err(format!("a download is already running ({} {})", format!("{:?}", d.phase).to_lowercase(), d.version));
        }
    }
    let version = b.version.clone();
    let dl = s.cloak_dl.clone();
    let log = s.log.clone();
    tokio::spawn(async move {
        match crate::cloak::download_free(version, dl).await {
            Ok(path) => {
                let entry = LogEntry {
                    at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    action: "browser".into(),
                    detail: format!("CloakBrowser ready: {path}"),
                };
                let log = log.clone();
                tokio::spawn(async move {
                    let mut l = log.lock().await;
                    l.push(entry);
                });
            }
            Err(e) => tracing::warn!("cloak download failed: {e:#}"),
        }
    });
    s.push_log("browser", "CloakBrowser download started");
    ok("download started — poll the popup for progress")
}

async fn api_browsers_download_progress(State(s): State<AppState>) -> Json<serde_json::Value> {
    let d = s.cloak_dl.lock().await.clone();
    Json(serde_json::json!({ "ok": true, "download": d, "pct": d.pct() }))
}

#[derive(Deserialize)]
struct BrowsersUseReq {
    /// "system" or "cloak".
    kind: String,
    /// For cloak: installed version (default: newest installed).
    #[serde(default)]
    version: Option<String>,
}

/// Switch the running browser in-process: pre-validate the target (version +
/// headless smoke run) while the old browser is still up, then close the old
/// browser, launch the new one, and reset to a single New-Tab page. Bounded
/// throughout; ANY post-close failure rolls back to the previous binary, so
/// the daemon is never left browserless and the UI never claims a switch
/// that didn't happen.
///
/// Profiles are per browser kind (`<profile>` for system, `<profile>-cloak`
/// for CloakBrowser): the two builds are usually months apart (e.g. system
/// Chrome 155 vs free Cloak 145) and the older build trap-crashes on a profile
/// the newer one has touched, so sharing one dir makes system→cloak switches
/// fail. Each kind keeps its own logins across switches instead.
async fn api_browsers_use(State(s): State<AppState>, Json(b): Json<BrowsersUseReq>) -> Json<serde_json::Value> {
    let kind = b.kind.trim().to_lowercase();
    let target: String = match kind.as_str() {
        "system" => match detect_chrome() {
            Some(p) => p,
            None => return err("no system Chrome/Chromium found".into()),
        },
        "cloak" => {
            let all = crate::cloak::installed();
            if all.is_empty() {
                return err("no CloakBrowser binary installed — download it first".into());
            }
            match b.version.as_ref().map(|v| v.trim()).filter(|v| !v.is_empty()) {
                Some(v) => match all.iter().find(|c| c.version == v) {
                    Some(c) => c.path.clone(),
                    None => return err(format!("CloakBrowser {v} is not installed")),
                },
                None => all.into_iter().next().map(|c| c.path).unwrap(),
            }
        }
        _ => return err(format!("unknown browser kind {:?} (use system or cloak)", b.kind)),
    };
    // Validate before touching the running browser.
    if tokio::fs::metadata(&target).await.is_err() {
        return err(format!("browser binary not found: {target}"));
    }
    match crate::cloak::binary_version(&target).await {
        Some(v) => tracing::info!("switching browser to {target} ({v})"),
        None => return err(format!("{target} would not run (`--version` failed)")),
    }
    let no_sandbox = s.launch.lock().await.no_sandbox;
    if let Err(e) = crate::cloak::smoke_test_headless(&target, no_sandbox).await {
        return err(format!("{target} failed a headless smoke run, old browser untouched: {e:#}"));
    }
    s.push_log("browser", &format!("switching to {target}"));
    // Lock ordering (browser → launch → tabs → log) is exclusive to this
    // endpoint, so holding across the relaunch is deadlock-free.
    let mut browser = s.browser.lock().await;
    // Pre-flight the target profile BEFORE closing the running browser (and
    // inside the exclusive section, so concurrent switches can't both pass):
    // a live holder (orphaned browser from a crash, second daemon sharing
    // the profile) makes the new launch abort with a SingletonLock error —
    // and by then the old browser is already closed (open tabs lost). Refuse
    // up front instead, leaving the current browser untouched. A short grace
    // covers stragglers still releasing the lock; same-profile switches skip
    // the check (the holder is our own browser, closed next).
    let current_profile = s.launch.lock().await.profile.clone();
    let target_profile = kind_profile(&current_profile, &kind);
    if target_profile != current_profile {
        let holders = wait_profile_free(&target_profile, Duration::from_secs(8)).await;
        if !holders.is_empty() {
            let pids = holders.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ");
            return err(format!(
                "profile {target_profile} is locked by another live browser (pid {pids}) — switch refused, current browser untouched. \
                 Stop the other `lb web` daemon using it, or `kill {pids}` if it is an orphan, then retry"
            ));
        }
    }
    // Close the old browser first (releases the profile lock), then settle
    // briefly so slow platforms release it before the new launch.
    {
        let _ = tokio::time::timeout(Duration::from_secs(10), browser.close()).await;
        let _ = tokio::time::timeout(Duration::from_secs(10), browser.wait()).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }
    let mut launch = s.launch.lock().await.clone();
    let previous = launch.chrome.clone();
    let previous_profile = launch.profile.clone();
    launch.chrome = Some(target.clone());
    // Per-kind profile (see fn docs): deterministic so repeated switches are
    // stable (system <-> base, cloak <-> base-cloak). A first switch to Cloak
    // starts fresh there — log in again once, it persists afterwards.
    launch.profile = kind_profile(&launch.profile, &kind);
    let profile_fresh = !std::path::Path::new(&launch.profile).exists();
    std::fs::create_dir_all(&launch.profile).ok();
    match launch_with_page(&launch).await {
        Ok((nb, page)) => {
            install_fresh_browser(&s, &mut browser, launch.clone(), nb, page).await;
            s.push_log("browser", &format!("now using {target} (tabs reset)"));
            let tabs_note = "open tabs were reset";
            if profile_fresh {
                Json(serde_json::json!({ "ok": true, "message": format!("now using {target} ({tabs_note}; fresh {kind} profile — please log in again)") }))
            } else {
                Json(serde_json::json!({ "ok": true, "message": format!("now using {target} ({tabs_note})") }))
            }
        }
        Err(stage) => {
            // A lock race (holder appeared after the pre-flight, or a
            // same-profile switch) aborts the launch with Chrome's
            // SingletonLock stderr — name the holders and the recovery
            // instead of the raw dump.
            let target_profile = launch.profile.clone();
            let lock_holders = if is_profile_locked_msg(&stage) {
                let holders = profile_lock_holders(&target_profile);
                if holders.is_empty() {
                    None
                } else {
                    Some(holders.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", "))
                }
            } else {
                None
            };
            // Roll back so the daemon is never left browserless.
            launch.chrome = previous;
            launch.profile = previous_profile;
            match launch_with_page(&launch).await {
                Ok((rb, page)) => {
                    let prev = launch.chrome.clone().unwrap_or_default();
                    install_fresh_browser(&s, &mut browser, launch.clone(), rb, page).await;
                    s.push_log("browser", &format!("switch failed ({stage}) — rolled back to {prev}"));
                    if let Some(pids) = lock_holders {
                        err(format!(
                            "switch failed: target profile {target_profile} is locked by another live browser (pid {pids}) — rolled back to the previous browser (tabs were reset). \
                             Stop the other `lb web` daemon using it, or `kill {pids}` if it is an orphan, then retry"
                        ))
                    } else {
                        err(format!("switch failed ({stage}) — still on the previous browser (tabs were reset)"))
                    }
                }
                Err(e2) => {
                    mark_browser_dead();
                    err(format!("switch failed ({stage}) AND rollback failed ({e2}) — restart with `lb web restart`"))
                }
            }
        }
    }
}

/// Profile dir for a browser kind, derived from the daemon's base profile:
/// system uses the base dir itself, CloakBrowser a `-cloak` sibling. Stable
/// across repeated switches (system <-> base, cloak <-> base-cloak) and
/// respectful of an explicit `--profile *-cloak` dir. Shared with webctl
/// (stop reaps both dirs one daemon may own).
pub(crate) fn kind_profile(base: &str, kind: &str) -> String {
    if kind == "cloak" {
        if base.ends_with("-cloak") {
            base.to_string()
        } else {
            format!("{base}-cloak")
        }
    } else if base.ends_with("-cloak") {
        base.trim_end_matches("-cloak").to_string()
    } else {
        base.to_string()
    }
}

/// True when a launch failure is Chrome refusing a locked profile
/// (`SingletonLock` / `ProcessSingleton` abort — another live browser holds
/// the `--user-data-dir`) rather than a dead binary or bad flags.
fn is_profile_locked_msg(s: &str) -> bool {
    s.to_lowercase().contains("singleton")
}

/// Pids of live browsers holding `profile` right now (orphans from a crash,
/// a second daemon sharing the profile, …). Empty = free to launch on.
fn profile_lock_holders(profile: &str) -> Vec<u32> {
    crate::webctl::profile_browser_pids(profile)
}

/// Wait (up to `timeout`) for every browser holding `profile` to exit —
/// covers a just-closed browser releasing its lock slowly. Returns the pids
/// still holding it afterwards (empty = free to launch on).
async fn wait_profile_free(profile: &str, timeout: Duration) -> Vec<u32> {
    let start = std::time::Instant::now();
    loop {
        let holders = profile_lock_holders(profile);
        if holders.is_empty() || start.elapsed() >= timeout {
            return holders;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Reuse Chrome's initial tab instead of opening a second one.
///
/// Chrome always opens one tab on launch (the New Tab page — or the
/// `-third-party` variant on ungoogled-chromium). Calling `new_page` on top
/// of that used to leave *two* tabs on every `lb web` start (one blank, one
/// NTP — or a restored `chrome://settings/help` when the profile had session
/// state), and `reconcile_tabs` then adopted the stray as a second lb tab.
///
/// This waits briefly for the initial target(s) to attach, navigates the
/// first one to `start_url` (unless already there), closes any extras, and
/// returns the single page. When no initial target appears it falls back to
/// `new_page` (retried — first launches can be slow on macOS).
async fn startup_page(browser: &Browser, start_url: &str) -> Result<Page, String> {
    // Wait for the initial tab(s) Chrome opens by itself.
    let mut initial: Vec<Page> = vec![];
    for _ in 0..25 {
        match tokio::time::timeout(Duration::from_millis(1000), browser.pages()).await {
            Ok(Ok(pages)) if !pages.is_empty() => {
                initial = pages;
                break;
            }
            _ => tokio::time::sleep(Duration::from_millis(200)).await,
        }
    }
    if initial.is_empty() {
        // No initial target (rare) — create one, retried like before.
        let mut last = String::new();
        for attempt in 1..=3 {
            match tokio::time::timeout(Duration::from_secs(20), browser.new_page(start_url)).await {
                Ok(Ok(p)) => return Ok(p),
                Ok(Err(e)) => last = format!("{e:#}"),
                Err(_) => last = "first tab timed out after 20s".into(),
            }
            tracing::warn!("browser (re)launch: first tab attempt {attempt} failed ({last})");
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        return Err(format!("first tab failed after 3 tries ({last})"));
    }
    let primary = initial.remove(0);
    // Close any extra initial/restored tabs (session restore, etc.) so
    // startup always leaves exactly one tab.
    for extra in initial {
        let _ = tokio::time::timeout(Duration::from_secs(5), extra.close()).await;
    }
    if start_url == "about:blank" {
        let _ = tokio::time::timeout(Duration::from_secs(5), primary.bring_to_front()).await;
        return Ok(primary);
    }
    // Navigate the initial tab to the wanted URL unless already there.
    // (`chrome://new-tab-page/` via `goto` works on both system Chrome and
    // ungoogled-chromium — verified, no redirect to `chrome://settings/help`.)
    let current = tokio::time::timeout(TAB_PROBE_TIMEOUT, primary.url())
        .await
        .ok()
        .and_then(|r| r.ok())
        .flatten()
        .unwrap_or_default();
    if current != start_url {
        match tokio::time::timeout(Duration::from_secs(25), primary.goto(start_url)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!("startup tab goto {start_url} failed ({e:#}) — keeping {current}"),
            Err(_) => tracing::warn!("startup tab goto {start_url} timed out — keeping {current}"),
        }
        // Let WebUI NTP settle; don't hard-fail startup on the wait.
        let _ = tokio::time::timeout(Duration::from_secs(3), primary.wait_for_navigation()).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), primary.bring_to_front()).await;
    Ok(primary)
}

/// Launch `launch` and open a first tab: the shared relaunch path for
/// switches and rollbacks. Spawns the generation-guarded watcher per launch.
/// Reuses Chrome's initial tab (see [`startup_page`); a half-dead browser
/// is dropped (child reaped) on failure.
async fn launch_with_page(launch: &LaunchConfig) -> Result<(Browser, Page), String> {
    let cfg = build_browser_config(launch).await.map_err(|e| format!("bad browser config: {e}"))?;
    let (mut nb, handler) = tokio::time::timeout(Duration::from_secs(75), Browser::launch(cfg))
        .await
        .map_err(|_| "launch timed out after 75s (first launch can be slow — retry)".to_string())?
        .map_err(|e| format!("launch failed: {e:#}"))?;
    spawn_browser_watcher(handler);
    match startup_page(&nb, DEFAULT_START_URL).await {
        Ok(p) => Ok((nb, p)),
        Err(last) => {
            let _ = tokio::time::timeout(Duration::from_secs(10), nb.close()).await;
            let _ = tokio::time::timeout(Duration::from_secs(10), nb.wait()).await;
            Err(format!("first tab failed after 3 tries ({last})"))
        }
    }
}

/// Install a freshly launched browser as current: single New-Tab page (like a
/// restart), dialog guard armed, launch config stored.
async fn install_fresh_browser(
    s: &AppState,
    browser_guard: &mut tokio::sync::MutexGuard<'_, Browser>,
    launch: LaunchConfig,
    nb: Browser,
    page: Page,
) {
    **browser_guard = nb;
    BROWSER_ALIVE.store(true, std::sync::atomic::Ordering::SeqCst);
    {
        let mut launch_guard = s.launch.lock().await;
        launch_guard.chrome = launch.chrome.clone();
        launch_guard.profile = launch.profile;
    }
    // Remember the switch so the next `lb web` (no --chrome flag) keeps it.
    save_persisted_chrome(launch.chrome.as_deref());
    // Record the actual URL (normally the New Tab page).
    let last_url = tokio::time::timeout(TAB_PROBE_TIMEOUT, page.url())
        .await
        .ok()
        .and_then(|r| r.ok())
        .flatten()
        .unwrap_or_else(|| DEFAULT_START_URL.into());
    {
        let mut t = s.tabs.lock().await;
        t.map.clear();
        t.map.insert(
            1u32,
            TabState::new(page.clone(), last_url),
        );
        t.active = 1;
        t.next_id = 2;
        // Old pages (and contexts) died with the old browser.
        t.owner_active.clear();
        t.contexts.clear();
    }
    spawn_dialog_guard(page, s.log.clone(), 1);
}

// ---------------------------------------------------------------------------
// Static UI
// ---------------------------------------------------------------------------

/// Serve the built Svelte app from `web/dist` (sibling of crate root).
/// Falls back to a diagnostic placeholder page when the UI isn't found —
/// it names the directory that was searched so a broken install (stale
/// binary on PATH, moved install dir) is obvious instead of mysterious.
async fn ui_index() -> Html<String> {
    let dir = dist_dir();
    let index = dir.join("index.html");
    if let Ok(html) = tokio::fs::read_to_string(&index).await {
        return Html(html);
    }
    Html(format!(
        r#"<!doctype html><html><body style="font-family:sans-serif;max-width:640px;margin:4rem auto">
<h1>Live Browser</h1>
<p>Daemon is running, but the web UI was not found.</p>
<p>Looked in: <code>{}</code></p>
<p>If you installed with the installer, it may be a stale <code>lb</code> on your PATH
(check <code>which -a lb</code> / <code>lb --version</code>) — re-run the installer.
If you built from source, build the UI first:</p>
<pre>cd web &amp;&amp; npm install &amp;&amp; npm run build</pre>
<p>Meanwhile the JSON API works: <a href="/api/status">/api/status</a></p>
</body></html>"#,
        dir.display()
    ))
}

/// Locate the `web/dist` directory (built Svelte UI), supporting both
/// `cargo run` (cwd = crate root) and running the binary from target/.
fn dist_dir() -> std::path::PathBuf {
    // Fast path: cwd-relative (covers `cargo run` and the daemon started
    // from the crate root).
    let cwd = std::path::PathBuf::from("web").join("dist");
    if cwd.join("index.html").exists() {
        return cwd;
    }
    // Walk up from the executable location (covers target/debug/lb etc.).
    // The exe path is canonicalized first: on macOS `current_exe()` returns
    // the *symlink* path (`~/.local/bin/lb`), whose ancestors lead nowhere —
    // only the resolved location (`~/.local/share/live-browser/lb`) sits
    // next to `web/dist`. (On Linux /proc/self/exe is already resolved.)
    if let Ok(exe) = std::env::current_exe() {
        let resolved = std::fs::canonicalize(&exe).unwrap_or_else(|_| exe.clone());
        for start in [resolved, exe] {
            if let Some(found) = find_dist_from(&start) {
                return found;
            }
        }
    }
    cwd
}

/// Walk up from `exe` looking for `web/dist` (or a crate root, whose
/// `web/dist` is returned even when not built yet). Split out for testing.
fn find_dist_from(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut dir = exe.parent().map(|p| p.to_path_buf());
    while let Some(d) = dir {
        let cand = d.join("web").join("dist");
        if cand.join("index.html").exists() {
            return Some(cand);
        }
        if d.join("Cargo.toml").exists() {
            return Some(d.join("web").join("dist"));
        }
        dir = d.parent().map(|p| p.to_path_buf());
    }
    None
}

// ---------------------------------------------------------------------------
// Daemon entrypoint
// ---------------------------------------------------------------------------

/// Default persistent browser-profile dir, per OS convention:
/// - Windows: `%LOCALAPPDATA%\live-browser\profile`
/// - macOS:   `~/Library/Caches/live-browser/profile`
/// - Linux:   `$XDG_CACHE_HOME/live-browser/profile` (else `~/.cache/…`)
// Base dir for live-browser state (profile + pidfile): %LOCALAPPDATA% on
// Windows, ~/Library/Caches on macOS, $XDG_CACHE_HOME (else ~/.cache)
// on Linux.
pub(crate) fn cache_base() -> std::path::PathBuf {
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            if !local.is_empty() {
                return std::path::PathBuf::from(local);
            }
        }
        // Fallback: %USERPROFILE%\AppData\Local\…
        if let Ok(home) = std::env::var("USERPROFILE") {
            if !home.is_empty() {
                return std::path::PathBuf::from(home)
                    .join("AppData")
                    .join("Local");
            }
        }
        return std::env::temp_dir();
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        return std::path::PathBuf::from(home).join("Library").join("Caches");
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        std::env::var("XDG_CACHE_HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| {
                let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
                std::path::PathBuf::from(home).join(".cache")
            })
    }
}

// Home directory for per-user state. On Windows this is `%USERPROFILE%`
// (`HOME` is usually unset in PowerShell/cmd, where falling back to `/tmp`
// would scatter state by working directory). Elsewhere `$HOME`, temp dir as
// a last resort. Matches Node's `os.homedir()`, which is what the
// cloakbrowser wrapper uses.
pub(crate) fn home_dir() -> std::path::PathBuf {
    #[cfg(windows)]
    {
        if let Ok(home) = std::env::var("USERPROFILE") {
            if !home.trim().is_empty() {
                return std::path::PathBuf::from(home);
            }
        }
        if let (Ok(drive), Ok(path)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
            let full = format!("{drive}{path}");
            if !full.trim().is_empty() {
                return std::path::PathBuf::from(full);
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return std::path::PathBuf::from(home);
        }
    }
    std::env::temp_dir()
}

/// Pidfile for the daemon serving `port` (one daemon per port).
/// Written on startup, removed on clean shutdown; `lb web stop` uses it.
pub(crate) fn pid_file(port: u16) -> std::path::PathBuf {
    cache_base()
        .join("live-browser")
        .join(format!("daemon-{port}.pid"))
}

/// Log file for a background (`lb web`, detached) daemon serving `port`.
/// Foreground daemons log to the terminal instead; background ones append
/// here so crashes and startup errors survive the terminal closing.
pub(crate) fn daemon_log_file(port: u16) -> std::path::PathBuf {
    cache_base()
        .join("live-browser")
        .join(format!("daemon-{port}.log"))
}

pub(crate) fn default_profile_dir() -> String {
    let base = cache_base();
    #[cfg(windows)]
    {
        let dir = base.join("live-browser").join("profile");
        if dir.exists() {
            return dir.to_string_lossy().to_string();
        }
        // Fallback when LOCALAPPDATA/USERPROFILE are both missing (service
        // accounts): a profile dir next to the pidfile fallback.
        if base == std::env::temp_dir() {
            return base.join("live-browser-profile").to_string_lossy().to_string();
        }
        return dir.to_string_lossy().to_string();
    }
    #[cfg(target_os = "macos")]
    {
        let dir = base.join("live-browser").join("profile");
        // Migrate a profile created by an older version that used ~/.cache.
        let legacy = std::path::PathBuf::from(
            std::env::var("HOME").unwrap_or_else(|_| "/tmp".into()),
        )
        .join(".cache")
        .join("live-browser")
        .join("profile");
        if !dir.exists() && legacy.exists() {
            std::fs::create_dir_all(dir.parent().unwrap()).ok();
            if std::fs::rename(&legacy, &dir).is_ok() {
                tracing::info!("migrated browser profile from {}", legacy.display());
            }
        }
        return dir.to_string_lossy().to_string();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let dir = base.join("live-browser").join("profile");
        // One-time migration from the old `simple-browser` profile location.
        let legacy = base.join("simple-browser").join("profile");
        if !dir.exists() && legacy.exists() && std::fs::rename(&legacy, &dir).is_ok() {
            tracing::info!("migrated browser profile from {}", legacy.display());
        }
        dir.to_string_lossy().to_string()
    }
}

/// Best-effort Chrome/Chromium auto-detect for `--chrome` default.
/// `chromiumoxide` already searches PATH + standard locations, so this only
/// pins well-known absolute paths that are *not* on PATH.
pub(crate) fn detect_chrome() -> Option<String> {
    let candidates: &[&str] = if cfg!(windows) {
        &[
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
        ]
    } else {
        &[
            "/usr/bin/google-chrome-stable",
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
        ]
    };
    for c in candidates {
        if std::path::Path::new(c).exists() {
            return Some(c.to_string());
        }
    }
    // Windows per-user install (%LOCALAPPDATA%) — path depends on env.
    #[cfg(windows)]
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let p = std::path::PathBuf::from(local)
            .join("Google")
            .join("Chrome")
            .join("Application")
            .join("chrome.exe");
        if p.exists() {
            return Some(p.to_string_lossy().to_string());
        }
    }
    // macOS per-user ~/Applications install.
    #[cfg(target_os = "macos")]
    if let Ok(home) = std::env::var("HOME") {
        for app in [
            "Google Chrome.app/Contents/MacOS/Google Chrome",
            "Chromium.app/Contents/MacOS/Chromium",
        ] {
            let p = std::path::PathBuf::from(&home).join("Applications").join(app);
            if p.exists() {
                return Some(p.to_string_lossy().to_string());
            }
        }
    }
    None
}

/// True when `ip` is a Tailscale address: the 100.64.0.0/10 CGNAT range
/// (first octet 100, second 64–127). Used to spot the tailnet address among
/// local interface addresses.
fn is_tailscale_ip(ip: &str) -> bool {
    let ip = ip.trim().split('/').next().unwrap_or("").trim();
    let parts: Vec<&str> = ip.split('.').collect();
    if parts.len() != 4 {
        return false;
    }
    let mut nums = [0u8; 4];
    for (i, p) in parts.iter().enumerate() {
        match p.parse::<u8>() {
            // Reject leading-zero / empty weirdness only implicitly: parse ok.
            Ok(n) if !p.is_empty() => nums[i] = n,
            _ => return false,
        }
    }
    nums[0] == 100 && (64..=127).contains(&nums[1])
}

/// Pull every Tailscale-range IPv4 out of free-form command output
/// (`ip addr`, `ifconfig`, `ipconfig`, `hostname -I`, …). Tokens may carry
/// CIDR suffixes (`100.x.y.z/32`) or trailing punctuation — strip those.
fn scrape_tailscale_ips(text: &str) -> Vec<String> {
    let mut out = vec![];
    for raw in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '/')) {
        if raw.is_empty() {
            continue;
        }
        let cand = raw.split('/').next().unwrap_or("").trim_matches('.');
        if is_tailscale_ip(cand) && !out.contains(&cand.to_string()) {
            out.push(cand.to_string());
        }
    }
    out
}

/// This machine's Tailscale IPv4 (e.g. `100.90.12.34`), if Tailscale is up.
/// Best-effort and fast: `tailscale ip -4` first, then scrape local interface
/// listings for the 100.64.0.0/10 range. Returns None when Tailscale is
/// absent/down. Every step is a short-lived local command; failures are
/// silently ignored (no tailnet → no extra URL line, nothing else changes).
fn tailscale_ipv4() -> Option<String> {
    // 1. Exact: `tailscale ip -4` prints our address (one per line).
    if let Ok(out) = std::process::Command::new("tailscale").args(["ip", "-4"]).output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout);
            for line in s.lines() {
                let ip = line.trim();
                if is_tailscale_ip(ip) {
                    return Some(ip.to_string());
                }
            }
            // `tailscale ip` with no args also works on old CLIs — but the
            // scrape below covers us anyway.
        }
    }
    // 2. Fallback: scrape interface addresses (works even when the CLI is
    // missing but the tailnet interface is up, e.g. via the GUI client).
    #[cfg(windows)]
    {
        if let Ok(out) = std::process::Command::new("ipconfig").output() {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout);
                if let Some(ip) = scrape_tailscale_ips(&s).into_iter().next() {
                    return Some(ip);
                }
            }
        }
        return None;
    }
    #[cfg(not(windows))]
    {
        for argv in [
            ["ip", "-4", "-o", "addr", "show"].as_slice(),
            ["ifconfig"].as_slice(),
            ["hostname", "-I"].as_slice(),
        ] {
            let (prog, args) = argv.split_first().unwrap();
            if let Ok(out) = std::process::Command::new(prog).args(args).output() {
                if out.status.success() {
                    let s = String::from_utf8_lossy(&out.stdout);
                    if let Some(ip) = scrape_tailscale_ips(&s).into_iter().next() {
                        return Some(ip);
                    }
                }
            }
        }
        None
    }
}

/// Launch the startup browser and open the first page. On a first-page
/// failure the half-launched browser is closed (releasing the profile lock)
/// so a fallback launch starts clean.
///
/// NOTE: the handler must be driven *before* any page operation — page
/// operations send via the handler task, so awaiting them with an undriven
/// handler deadlocks forever (every `lb web` start hung at "launching
/// chrome …" with the browser listening but the daemon silent).
async fn startup_browser(launch: &LaunchConfig, start_url: &str) -> Result<(Browser, Page)> {
    let cfg = build_browser_config(launch)
        .await
        .map_err(|e| anyhow::anyhow!("invalid browser config: {e}"))?;
    tracing::info!(
        "launching chrome (profile: {}, {}) …",
        launch.profile,
        if launch.headed { "headed" } else { "headless" }
    );
    let (mut browser, handler) = Browser::launch(cfg)
        .await
        .context("failed to launch Chrome — try --chrome /path/to/chrome or --no-sandbox")?;
    // Drive the handler before any page operation (see NOTE above).
    BROWSER_ALIVE.store(true, std::sync::atomic::Ordering::SeqCst);
    spawn_browser_watcher(handler);
    // Reuse Chrome's initial tab (single-tab startup) instead of opening a
    // second one. Bound the whole step: first launches can be slow (macOS
    // verifies the bundle), but a wedged renderer must never hang startup.
    match tokio::time::timeout(Duration::from_secs(60), startup_page(&browser, start_url)).await
    {
        Ok(Ok(page)) => Ok((browser, page)),
        Ok(Err(e)) => {
            let _ = tokio::time::timeout(Duration::from_secs(10), browser.close()).await;
            let _ = tokio::time::timeout(Duration::from_secs(10), browser.wait()).await;
            Err(anyhow::anyhow!("failed to open browser page: {e}"))
        }
        Err(_) => {
            let _ = tokio::time::timeout(Duration::from_secs(10), browser.close()).await;
            let _ = tokio::time::timeout(Duration::from_secs(10), browser.wait()).await;
            Err(anyhow::anyhow!(
                "failed to open browser page: first tab timed out after 60s"
            ))
        }
    }
}

pub async fn run_daemon(args: DaemonArgs, passcode: Option<String>) -> Result<()> {
    // Normalize: empty string = no passcode. Fall back to LB_PASSWORD for
    // folks coming from OPENCODE_SERVER_PASSWORD-style setups.
    let passcode = passcode
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("LB_PASSWORD")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    if passcode.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true) {
        // Mirror `opencode web`: loud opt-in warning, not a hard failure.
        eprintln!("\x1b[1;33m!\tLB_PASSCODE is not set; server is unsecured.\x1b[0m");
        eprintln!("\x1b[33m\tSet a passcode with --passcode <code> or LB_PASSCODE=<code> lb web.\x1b[0m");
        tracing::warn!("LB_PASSCODE is not set; server is unsecured");
    } else {
        tracing::info!("passcode protection enabled");
    }
    let mut launch = LaunchConfig::from_args(&args);
    std::fs::create_dir_all(&launch.profile).ok();
    // Say which binary is in play: without this a restart that silently falls
    // back to system Chrome (stale persisted path, missing --chrome) is
    // mysterious — the Settings → Browser choice should be visible here.
    match launch_chrome_path(&launch) {
        Some(p) => tracing::info!("browser binary: {p}"),
        None => tracing::info!("browser binary: auto-detect (no --chrome, no saved choice)"),
    }

    let start_url = args.url.clone().unwrap_or_else(|| DEFAULT_START_URL.into());
    // An explicit --chrome failure is the user's typo to fix (fail fast); a
    // *persisted* choice failing must never wedge startup — fall back to
    // system Chrome so the daemon (and the UI switch) still comes up.
    let explicit_chrome = args.chrome.as_ref().is_some_and(|c| !c.trim().is_empty());
    let (browser, page) = match startup_browser(&launch, &start_url).await {
        Ok(x) => x,
        Err(e) if !explicit_chrome && launch.chrome.is_some() => {
            let bad = launch.chrome.clone().unwrap_or_default();
            tracing::warn!("saved browser {bad} failed to start ({e:#}) — falling back to system Chrome and clearing the saved choice");
            eprintln!("\x1b[1;33m!\tsaved browser failed to start ({e:#}).\x1b[0m");
            eprintln!("\x1b[33m\tFalling back to system Chrome and clearing the saved choice — switch back in the UI (gear icon → Browser) once it is up.\x1b[0m");
            save_persisted_chrome(None);
            launch.chrome = None;
            launch.profile = launch_profile_for(
                &args.profile.clone().unwrap_or_else(default_profile_dir),
                None,
            );
            std::fs::create_dir_all(&launch.profile).ok();
            startup_browser(&launch, &start_url).await.map_err(|e2| {
                anyhow::anyhow!("browser failed to start with the saved choice ({e:#}) and with auto-detected system Chrome ({e2:#}) — try `lb web --chrome /path/to/chrome`")
            })?
        }
        Err(e) => {
            return Err(e.context(format!(
                "browser failed to start (binary: {})",
                launch_chrome_path(&launch).unwrap_or_else(|| "auto-detect".into())
            )));
        }
    };
    // The binary proved it launches: only now remember an explicit --chrome.
    // A bad flag value must never be persisted (it would wedge later starts).
    if explicit_chrome {
        save_persisted_chrome(launch.chrome.as_deref());
    }

    // The startup browser's handler is already driven (spawned inside
    // `startup_browser` before the first tab — page ops need it). Just
    // ensure the alive flag is set for the CDP error mapping below.
    BROWSER_ALIVE.store(true, std::sync::atomic::Ordering::SeqCst);

    let mut tabs_map = std::collections::HashMap::new();
    tabs_map.insert(
        1u32,
        TabState::new(page.clone(), start_url.clone()),
    );
    let log: Arc<Mutex<Vec<LogEntry>>> = Arc::new(Mutex::new(vec![LogEntry {
        at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        action: "daemon".into(),
        detail: "browser launched".into(),
    }]));
    // Auto-dismiss JS dialogs on the first tab (alert/confirm/prompt stall
    // the renderer and used to wedge the whole daemon — see spawn_dialog_guard).
    spawn_dialog_guard(page, log.clone(), 1);
    // Route browser downloads into a visible dir instead of the void.
    let download_dir = std::path::PathBuf::from(&launch.profile).join("downloads").to_string_lossy().to_string();
    std::fs::create_dir_all(&download_dir).ok();
    {
        use chromiumoxide::cdp::browser_protocol::browser::SetDownloadBehaviorParams;
        use chromiumoxide::cdp::browser_protocol::browser::SetDownloadBehaviorBehavior;
        let params = SetDownloadBehaviorParams::builder()
            .behavior(SetDownloadBehaviorBehavior::Allow)
            .download_path(download_dir.clone())
            .events_enabled(true)
            .build()
            .unwrap();
        // Best-effort: downloads still work with default behavior if this fails.
        let _ = browser.execute(params).await;
    }
    let (stream_shutdown, stream_shutdown_rx) = tokio::sync::watch::channel(false);
    let state = AppState {
        stream_shutdown: stream_shutdown_rx,
        tabs: Arc::new(Mutex::new(Tabs::new(tabs_map))),
        browser: Arc::new(Mutex::new(browser)),
        log,
        passcode: passcode.clone(),
        port: args.port,
        download_dir,
        launch: Arc::new(Mutex::new(launch)),
        cloak_dl: Arc::new(Mutex::new(crate::cloak::DownloadState::default())),
        max_tabs: args.max_tabs.max(1),
        tab_idle: Duration::from_secs(args.tab_idle_secs),
        close_on_disconnect: args.close_on_disconnect,
        user_lock: UserLock::default(),
        recordings: Default::default(),
        recorded: Default::default(),
    };
    // Kept for shutdown: closing the browser releases the profile lock so
    // the next `lb web` starts clean (no orphaned Chrome).
    let browser_handle = state.browser.clone();
    spawn_idle_reaper(state.clone());

    // `/api/*` goes behind the passcode gate (when configured); the static
    // UI itself stays public so it can render its own login form.
    let app = Router::new()
        .route("/", get(ui_index))
        .route("/api/status", get(api_status))
        .route("/api/open", post(api_open))
        .route("/api/snapshot", get(api_snapshot))
        .route("/api/screenshot", get(api_screenshot))
        .route("/api/viewport-stream", get(api_viewport_stream))
        .route("/api/viewport-frame", get(api_viewport_frame))
        .route("/api/click", post(api_click))
        .route("/api/click-at", post(api_click_at))
        .route("/api/scroll", post(api_scroll))
        .route("/api/select", post(api_select))
        .route("/api/metrics", get(api_metrics))
        .route("/api/key", post(api_key))
        .route("/api/hover", post(api_hover))
        .route("/api/insert", post(api_insert))
        .route("/api/type-raw", post(api_type_raw))
        .route("/api/wheel", post(api_wheel))
        .route("/api/input-batch", post(api_input_batch))
        .route("/api/drag", post(api_drag))
        .route("/api/zoom", post(api_zoom))
        .route("/api/resize", post(api_resize))
        .route("/api/record", post(api_record))
        .route("/api/recording", get(api_recording))
        .route("/api/type", post(api_type))
        .route("/api/press", post(api_press))
        .route("/api/eval", post(api_eval))
        .route("/api/nav", post(api_nav))
        .route("/api/wait", post(api_wait))
        .route("/api/text", post(api_text))
        .route("/api/html", post(api_html))
        .route("/api/upload", post(api_upload))
        .route("/api/downloads", get(api_downloads))
        .route("/api/handover", get(api_handover_get))
        .route("/api/handover/request", post(api_handover_request))
        .route("/api/handover/claim", post(api_handover_claim))
        .route("/api/handover/done", post(api_handover_done))
        .route("/api/log", get(api_log))
        .route("/api/tabs", get(api_tabs))
        .route("/api/close", post(api_close))
        .route("/api/session/close", post(api_session_close))
        .route("/api/activate", post(api_activate))
        .route("/api/health", get(api_health))
        .route("/api/recover", post(api_recover))
        .route("/api/browsers", get(api_browsers))
        .route("/api/browsers/download", post(api_browsers_download).get(api_browsers_download_progress))
        .route("/api/browsers/use", post(api_browsers_use))
        .route("/api/lock", get(api_lock).post(api_lock))
        // The one lock gate for every /api route (see `user_lock_gate`).
        .layer(axum::middleware::from_fn_with_state(state.user_lock.clone(), user_lock_gate))
        .layer(axum::middleware::from_fn(session_scope))
        .layer(axum::middleware::from_fn_with_state(state.clone(), require_passcode))
        // Live tool: nothing is cacheable (stale tabs/snapshots caused real
        // confusion — the UI once needed a manual refresh to show new tabs).
        .layer(tower_http::set_header::SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        ))
        .fallback_service(tower_http::services::ServeDir::new(dist_dir()))
        .with_state(state);

    // Tailscale: when this machine is on a tailnet, listen on all interfaces
    // so the UI is reachable via the tailnet address (127.0.0.1 alone would
    // refuse tailnet connections), and print that URL next to localhost.
    // Without Tailscale the bind stays loopback-only (no LAN exposure).
    let ts_ip = tailscale_ipv4();
    let bind_host = if ts_ip.is_some() { "0.0.0.0" } else { "127.0.0.1" };
    let addr = format!("{bind_host}:{}", args.port);
    let local_addr = format!("127.0.0.1:{}", args.port);
    let listener = tokio::net::TcpListener::bind(&addr).await.map_err(|e| {
        anyhow::anyhow!(
            "cannot bind {addr}: {e:#} — is another `lb web` already running? (`lb web stop` stops it)"
        )
    })?;
    if ts_ip.is_some() {
        tracing::info!("tailscale detected — listening on all interfaces ({bind_host})");
        if passcode.is_none() {
            eprintln!("\x1b[1;33m!\tListening on your tailnet without a passcode — any device on your tailnet can drive the browser. Set LB_PASSCODE.\x1b[0m");
        }
    }
    // Record our pid so `lb web stop` / `lb web restart` can find us.
    // A stale file from a crashed daemon is tolerated: stop verifies
    // liveness before trusting it.
    let pid = pid_file(args.port);
    if let Some(parent) = pid.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    if let Err(e) = std::fs::write(&pid, std::process::id().to_string()) {
        tracing::warn!("could not write pid file {}: {e:#}", pid.display());
    }
    // Say exactly which binary and UI dir are in play: a stale `lb` earlier
    // on PATH (or a moved install dir) otherwise shows up only as a
    // mysterious missing UI in the browser.
    match std::env::current_exe() {
        Ok(exe) => tracing::info!("binary: {}", exe.display()),
        Err(e) => tracing::warn!("could not determine binary path: {e:#}"),
    }
    let ui_dir = dist_dir();
    if ui_dir.join("index.html").exists() {
        tracing::info!("serving web UI from {}", ui_dir.display());
    } else {
        tracing::warn!(
            "web UI not found in {} — the root page will show a diagnostic. \
             Installed via script? Re-run it (check `which -a lb` for a stale binary). \
             Built from source? Run `cd web && npm install && npm run build` first.",
            ui_dir.display()
        );
    }
    println!("live-browser daemon ready");
    println!("  UI:  http://{local_addr}/");
    if let Some(ip) = &ts_ip {
        println!("  UI (tailscale):  http://{ip}:{}/", args.port);
    }
    println!("  API: http://{local_addr}/api/status");
    if passcode.is_some() {
        println!("  auth: passcode protection enabled");
    }
    println!("CLI example:");
    if passcode.is_some() {
        println!("  lb --server http://{local_addr} --passcode <code> open https://example.com");
    } else {
        println!("  lb --server http://{local_addr} open https://example.com");
    }
    println!("  lb --server http://{local_addr} snapshot");
    println!("  lb --server http://{local_addr} handover \"please log in, then click Done in the UI\"");
    println!("  (stop this server with: lb web --port {} stop)", args.port);
    // Auto-open the UI only for an interactive human (stdout is a terminal).
    // The detached background child always has a file/pipe here and never
    // pops (the background *parent* in webctl does that job after the server
    // is up). Pipes and redirects (systemd, logs) skip it too: a popping
    // browser window from a daemon is never what a service wants — and on
    // Windows, where Chrome is usually the default browser, the popped UI
    // window looks exactly like the automation browser leaking out of
    // headless mode. The URL is always printed, so nothing is lost.
    if !args.no_open && std::io::stdout().is_terminal() {
        crate::webctl::open_in_default_browser(&format!("http://{local_addr}/"));
    }
    // Ctrl-C / SIGTERM: shut down the HTTP server, then close the browser
    // (releasing the profile lock) and remove the pidfile, so `lb web stop`
    // / `restart` and the next start find a clean slate. SIGKILL can't be
    // caught — `stop` reaps those leftovers by profile dir.
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            stream_shutdown.send_replace(true);
        })
        .await?;
    {
        let mut b = browser_handle.lock().await;
        tracing::info!("closing browser …");
        let _ = tokio::time::timeout(Duration::from_secs(10), b.close()).await;
        let _ = tokio::time::timeout(Duration::from_secs(10), b.wait()).await;
        tracing::info!("browser closed");
    }
    std::fs::remove_file(pid_file(args.port)).ok();
    Ok(())
}

/// Fires on Ctrl-C everywhere, and on SIGTERM on Unix (that's what
/// `lb web stop` and most supervisors send).
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            .expect("SIGINT handler");
        tokio::select! {
            _ = term.recv() => {},
            _ = int.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragment_navigation_compares_canonical_document_urls() {
        let root = fragment_destination("https://example.com/", "https://EXAMPLE.com#one").unwrap();
        assert_eq!(root.as_str(), "https://example.com/#one");
        assert!(fragment_destination(root.as_str(), root.as_str()).is_some());
        assert!(fragment_destination("data:text/plain,hello", "data:text/plain,hello#one").is_some());
        assert!(fragment_destination("https://example.com/a/", "https://example.com/a#one").is_none());
        assert!(fragment_destination("https://example.com/?q=1", "https://example.com/?q=2#one").is_none());
        assert!(fragment_destination("chrome-error://chromewebdata/", "chrome-error://chromewebdata/#one").is_none());
        assert!(fragment_destination(root.as_str(), "https://example.com/").is_none());
    }

    /// Regression test for the macOS install: the daemon runs via a symlink
    /// (`~/.local/bin/lb` → `~/.local/share/live-browser/lb`) and
    /// `current_exe()` there returns the *unresolved* symlink path, whose
    /// ancestors contain no `web/dist`. Only the canonicalized path does.
    /// (Unix-only: Windows `current_exe()` already resolves symlinks.)
    #[test]
    #[cfg(unix)]
    fn dist_dir_resolves_symlinked_install() {
        let root = std::env::temp_dir().join(format!("lb-dist-test-{}", std::process::id()));
        let home = root.join("share").join("live-browser");
        let bin = root.join("bin");
        std::fs::create_dir_all(home.join("web").join("dist")).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(home.join("web").join("dist").join("index.html"), "<html>").unwrap();
        std::fs::write(home.join("lb"), "fake").unwrap();
        std::os::unix::fs::symlink(home.join("lb"), bin.join("lb")).unwrap();

        // Unresolved symlink path (what macOS `current_exe()` returns):
        // ancestors (bin/, root/, tmp…) hold no UI.
        assert_eq!(find_dist_from(&bin.join("lb")), None);
        // Canonicalized (real) path: UI found next to the binary.
        let resolved = std::fs::canonicalize(bin.join("lb")).unwrap();
        assert_eq!(
            find_dist_from(&resolved),
            Some(home.join("web").join("dist"))
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Per-kind profiles are deterministic: repeated system<->cloak switches
    /// land on the same two dirs, so each kind keeps its own logins.
    #[test]
    fn kind_profile_is_stable_across_switches() {
        let base = "/tmp/lb-profile";
        assert_eq!(kind_profile(base, "system"), base);
        assert_eq!(kind_profile(base, "cloak"), "/tmp/lb-profile-cloak");
        // Back and forth stays on the same pair (no `-cloak-cloak` spiral).
        assert_eq!(kind_profile("/tmp/lb-profile-cloak", "cloak"), "/tmp/lb-profile-cloak");
        assert_eq!(kind_profile("/tmp/lb-profile-cloak", "system"), base);
    }

    fn scratch_prefs(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lb-browser-prefs-test-{}-{name}",
            std::process::id()
        ));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("browser.json")
    }

    #[test]
    fn browser_prefs_roundtrip() {
        let path = scratch_prefs("roundtrip");
        // Missing file -> None (auto-detect).
        assert_eq!(load_persisted_chrome_from(&path), None);
        // Save + load an existing binary path.
        let bin = std::env::temp_dir().join("lb-prefs-fake-chrome");
        std::fs::write(&bin, "fake").unwrap();
        let bin_str = bin.to_string_lossy().to_string();
        save_persisted_chrome_to(&path, Some(&bin_str));
        assert_eq!(load_persisted_chrome_from(&path), Some(bin_str));
        // Clear -> None again and file removed.
        save_persisted_chrome_to(&path, None);
        assert_eq!(load_persisted_chrome_from(&path), None);
        assert!(!path.exists());
        std::fs::remove_file(&bin).ok();
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn browser_prefs_ignores_stale_binary() {
        let path = scratch_prefs("stale");
        let missing = path.parent().unwrap().join("no-such-chrome");
        save_persisted_chrome_to(&path, Some(&missing.to_string_lossy()));
        // File exists but binary doesn't -> fall back to auto-detect.
        assert_eq!(load_persisted_chrome_from(&path), None);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn browser_prefs_ignores_corrupt_file() {
        let path = scratch_prefs("corrupt");
        std::fs::write(&path, "not json{{{").unwrap();
        assert_eq!(load_persisted_chrome_from(&path), None);
        std::fs::write(&path, "{\"chrome\":\"\"}").unwrap();
        assert_eq!(load_persisted_chrome_from(&path), None);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn resolve_chrome_path_plain_and_home() {
        assert_eq!(resolve_chrome_path("  /usr/bin/chrome  "), "/usr/bin/chrome");
        let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
        assert_eq!(resolve_chrome_path("~/bin/chrome"), format!("{home}/bin/chrome"));
        assert_eq!(resolve_chrome_path(""), "");
    }

    #[test]
    fn resolve_chrome_path_glob_picks_newest() {
        let root = std::env::temp_dir().join(format!("lb-glob-test-{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("chromium-1")).unwrap();
        std::fs::create_dir_all(root.join("chromium-2")).unwrap();
        std::fs::write(root.join("chromium-1").join("chrome"), "a").unwrap();
        std::fs::write(root.join("chromium-2").join("chrome"), "b").unwrap();
        let pattern = format!("{}/chromium-*/chrome", root.display());
        assert_eq!(resolve_chrome_path(&pattern), format!("{}/chromium-2/chrome", root.display()));
        let nomatch = format!("{}/nomatch-*/chrome", root.display());
        assert_eq!(resolve_chrome_path(&nomatch), nomatch);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn chrome_kind_detects_cloak_paths() {
        assert_eq!(chrome_kind(None), "system");
        assert_eq!(chrome_kind(Some("/usr/bin/google-chrome")), "system");
        assert_eq!(chrome_kind(Some("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")), "system");
        assert_eq!(
            chrome_kind(Some(
                "/Users/u/.cloakbrowser/chromium-145.0.7632.109.2/Chromium.app/Contents/MacOS/Chromium"
            )),
            "cloak"
        );
        assert_eq!(chrome_kind(Some("/opt/cloak/chrome")), "cloak");
    }

    /// Startup must land on the same per-kind profile the Settings → Browser
    /// switch uses — otherwise a cloak restart reuses the system profile dir
    /// and the older build trap-crashes on it (wedged daemon, no UI to
    /// switch back). Regression test for exactly that.
    #[test]
    fn launch_profile_follows_browser_kind() {
        let base = "/tmp/lb-profile";
        assert_eq!(launch_profile_for(base, None), base);
        assert_eq!(launch_profile_for(base, Some("/usr/bin/chrome")), base);
        assert_eq!(
            launch_profile_for(base, Some("/Users/u/.cloakbrowser/c/Chromium")),
            "/tmp/lb-profile-cloak"
        );
        // Stable: an already-suffixed base is not doubled.
        assert_eq!(
            launch_profile_for("/tmp/lb-profile-cloak", Some("/x/cloak")),
            "/tmp/lb-profile-cloak"
        );
    }

    #[test]
    fn split_pattern_handles_both_separators() {
        assert_eq!(split_pattern("C:\\Users\\u\\chromium-*\\chrome.exe"), vec!["C:", "Users", "u", "chromium-*", "chrome.exe"]);
        assert_eq!(split_pattern("/a/b/chromium-*/chrome"), vec!["", "a", "b", "chromium-*", "chrome"]);
        assert_eq!(split_pattern("relative/*/x"), vec!["relative", "*", "x"]);
    }

    #[test]
    fn drive_prefix_detects_windows_drives() {
        assert_eq!(drive_prefix("C:"), Some("C:"));
        assert_eq!(drive_prefix("d:"), Some("d:"));
        assert_eq!(drive_prefix(""), None);
        assert_eq!(drive_prefix("C"), None);
        assert_eq!(drive_prefix("C:x"), None);
        assert_eq!(drive_prefix("1:"), None);
        assert_eq!(drive_prefix("Users"), None);
    }

    #[test]
    fn segment_match_basics() {
        assert!(segment_matches("chromium-*", "chromium-146.0"));
        assert!(!segment_matches("chromium-*", "chrome-146.0"));
        assert!(segment_matches("?", "a"));
        assert!(!segment_matches("?", ""));
        assert!(segment_matches("a*b", "aXYZb"));
    }

    #[test]
    fn profile_lock_detected_in_launch_stderr() {
        // The exact abort seen when a second browser holds the profile.
        let stderr = "launch failed: Input/Output error while resolving websocket URL from browser process, \
            stderr: BrowserStderr(\"[35985:29650035:ERROR:chrome/browser/process_singleton_posix.cc] \
            Failed to create /Users/u/Library/Caches/live-browser/profile-cloak/SingletonLock: File exists (17) \
            Failed to create a ProcessSingleton for your profile directory. Aborting now to avoid profile corruption.\"): \
            unexpected end of stream";
        assert!(is_profile_locked_msg(stderr));
        assert!(is_profile_locked_msg("SINGLETONLOCK: file exists"));
        assert!(!is_profile_locked_msg("launch failed: connection refused"));
        assert!(!is_profile_locked_msg("first tab failed after 3 tries (timeout)"));
        assert!(!is_profile_locked_msg(""));
    }

    #[test]
    fn chrome_major_version_parses() {
        assert_eq!(chrome_major_version("Google Chrome 145.0.7632.109"), Some(145));
        assert_eq!(chrome_major_version("Chromium 146.0.7680.177"), Some(146));
        assert_eq!(chrome_major_version("Chromium 90.0.4430.0"), Some(90));
        assert_eq!(chrome_major_version("  Chromium   111.0.5563.64  \n"), Some(111));
        assert_eq!(chrome_major_version(""), None);
        assert_eq!(chrome_major_version("not-a-version"), None);
    }

    #[test]
    fn tailscale_ip_range() {
        // Inside 100.64.0.0/10.
        assert!(is_tailscale_ip("100.64.0.1"));
        assert!(is_tailscale_ip("100.127.255.254"));
        assert!(is_tailscale_ip("100.90.12.34"));
        assert!(is_tailscale_ip("  100.100.100.100\n"));
        assert!(is_tailscale_ip("100.72.0.5/32")); // CIDR suffix tolerated
        // Outside.
        assert!(!is_tailscale_ip("100.63.255.255"));
        assert!(!is_tailscale_ip("100.128.0.1"));
        assert!(!is_tailscale_ip("127.0.0.1"));
        assert!(!is_tailscale_ip("192.168.1.1"));
        assert!(!is_tailscale_ip("10.0.0.1"));
        assert!(!is_tailscale_ip("not-an-ip"));
        assert!(!is_tailscale_ip(""));
        assert!(!is_tailscale_ip("100.90.12"));
    }

    #[test]
    fn tailscale_scrape_finds_first() {
        let ip_out = "2: tailscale0    inet 100.90.12.34/32 scope global tailscale0\n3: eth0 inet 192.168.1.5/24 brd";
        assert_eq!(scrape_tailscale_ips(ip_out), vec!["100.90.12.34".to_string()]);
        let ipcfg = "   IPv4 Address. . . . . . . . . . . : 100.120.7.9(Preferred)";
        assert_eq!(scrape_tailscale_ips(ipcfg), vec!["100.120.7.9".to_string()]);
        assert!(scrape_tailscale_ips("inet 192.168.1.5/24").is_empty());
    }
}

#[cfg(test)]
mod user_lock_tests {
    use super::*;
    use axum::http::{Method, Request};

    /// The real gate + real `/api/lock` handler, with stub handlers standing
    /// in for browser-driving routes (those need a live Chrome).
    fn app(lock: UserLock) -> Router {
        let stub = || async { Json(serde_json::json!({ "ok": true })) };
        Router::new()
            .route("/api/click", post(stub))
            .route("/api/open", post(stub))
            .route("/api/brand-new-tool", post(stub))
            .route("/api/snapshot", get(stub))
            .route("/api/screenshot", get(stub))
            .route("/api/text", post(stub))
            .route("/api/lock", get(api_lock).post(api_lock))
            .layer(axum::middleware::from_fn_with_state(lock.clone(), user_lock_gate))
            .with_state(lock)
    }

    async fn call(app: &Router, method: Method, path: &str, who: &str, body: &str) -> serde_json::Value {
        use tower::ServiceExt;
        let mut b = Request::builder().method(method).uri(path);
        if !body.is_empty() {
            b = b.header("content-type", "application/json");
        }
        match who {
            "ui" => b = b.header("x-lb-client", "ui"),
            "mcp" => b = b.header("x-lb-session", "agent-1"),
            "forged" => b = b.header("x-lb-client", "ui").header("x-lb-session", "agent-1"),
            _ => {} // CLI / raw HTTP
        }
        let res = app.clone().oneshot(b.body(axum::body::Body::from(body.to_string())).unwrap()).await.unwrap();
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn is_locked_err(v: &serde_json::Value) -> bool {
        v["ok"] == false && v["error"].as_str().unwrap_or("").starts_with("Browser is locked by the user")
    }

    #[tokio::test]
    async fn locked_browser_rejects_agent_control() {
        let lock = UserLock::default();
        let app = app(lock.clone());
        assert_eq!(call(&app, Method::POST, "/api/lock", "ui", r#"{"locked":true}"#).await["locked"], true);
        for who in ["mcp", "cli", "forged"] {
            for path in ["/api/click", "/api/open", "/api/brand-new-tool"] {
                let v = call(&app, Method::POST, path, who, "{}").await;
                assert!(is_locked_err(&v), "{who} {path}: {v}");
                assert_eq!(v["locked"], true);
            }
        }
    }

    #[tokio::test]
    async fn reads_allowed_while_locked() {
        let lock = UserLock::default();
        lock.set(true);
        let app = app(lock);
        for (m, p) in [(Method::GET, "/api/snapshot"), (Method::GET, "/api/screenshot"), (Method::POST, "/api/text")] {
            assert_eq!(call(&app, m, p, "mcp", "{}").await["ok"], true, "{p}");
        }
        assert_eq!(call(&app, Method::GET, "/api/lock", "mcp", "").await["locked"], true);
    }

    #[tokio::test]
    async fn ui_keeps_control_while_locked() {
        let lock = UserLock::default();
        lock.set(true);
        let app = app(lock);
        assert_eq!(call(&app, Method::POST, "/api/click", "ui", "{}").await["ok"], true);
    }

    #[tokio::test]
    async fn unlock_restores_agent_control() {
        let lock = UserLock::default();
        lock.set(true);
        let app = app(lock.clone());
        assert!(is_locked_err(&call(&app, Method::POST, "/api/click", "mcp", "{}").await));
        assert_eq!(call(&app, Method::POST, "/api/lock", "ui", r#"{"locked":false}"#).await["locked"], false);
        assert_eq!(call(&app, Method::POST, "/api/click", "mcp", "{}").await["ok"], true);
        assert_eq!(call(&app, Method::POST, "/api/click", "cli", "{}").await["ok"], true);
    }

    #[tokio::test]
    async fn agents_cannot_unlock_or_lock() {
        let lock = UserLock::default();
        lock.set(true);
        let app = app(lock.clone());
        for who in ["mcp", "cli", "forged"] {
            let v = call(&app, Method::POST, "/api/lock", who, r#"{"locked":false}"#).await;
            assert_eq!(v["ok"], false, "{who}");
            assert!(lock.is_locked());
        }
        lock.set(false);
        let v = call(&app, Method::POST, "/api/lock", "mcp", r#"{"locked":true}"#).await;
        assert_eq!(v["ok"], false);
        assert!(!lock.is_locked());
    }

    #[test]
    fn default_unlocked_and_gate_is_default_deny() {
        assert!(!UserLock::default().is_locked());
        assert!(lock_blocks(&Method::POST, "/api/anything-new", false, true));
        assert!(lock_blocks(&Method::POST, "/api/resize", false, true));
        assert!(!lock_blocks(&Method::POST, "/api/record", false, true));
        assert!(lock_blocks(&Method::DELETE, "/api/tabs", false, true));
        assert!(!lock_blocks(&Method::POST, "/api/anything-new", false, false));
        assert!(!lock_blocks(&Method::GET, "/api/status", false, true));
    }

    #[test]
    fn resolve_viewport_req_presets_overrides_and_bounds() {
        // Reset always restores default desktop viewport.
        let r = ResizeReq { reset: true, width: Some(390), ..Default::default() };
        assert_eq!(resolve_viewport_req(&r).unwrap(), ViewportState::default());

        // Mobile preset sets mobile=true and dpr=3.
        let r = ResizeReq { preset: Some("mobile".into()), ..Default::default() };
        assert_eq!(
            resolve_viewport_req(&r).unwrap(),
            ViewportState { width: 390, height: 844, dpr: 3.0, mobile: true }
        );

        // Preset + explicit override.
        let r = ResizeReq {
            preset: Some("tablet".into()),
            dpr: Some(1.0),
            ..Default::default()
        };
        assert_eq!(
            resolve_viewport_req(&r).unwrap(),
            ViewportState { width: 768, height: 1024, dpr: 1.0, mobile: true }
        );

        // Explicit width & height.
        let r = ResizeReq {
            width: Some(1440),
            height: Some(900),
            dpr: Some(2.0),
            mobile: Some(false),
            ..Default::default()
        };
        assert_eq!(
            resolve_viewport_req(&r).unwrap(),
            ViewportState { width: 1440, height: 900, dpr: 2.0, mobile: false }
        );

        // Missing dimensions / unknown preset / out-of-bounds all error.
        assert!(resolve_viewport_req(&ResizeReq::default()).is_err());
        assert!(resolve_viewport_req(&ResizeReq { preset: Some("nope".into()), ..Default::default() }).is_err());
        assert!(resolve_viewport_req(&ResizeReq { width: Some(100), height: Some(800), ..Default::default() }).is_err());
        assert!(resolve_viewport_req(&ResizeReq { width: Some(800), height: Some(5000), ..Default::default() }).is_err());
        assert!(resolve_viewport_req(&ResizeReq { width: Some(800), height: Some(600), dpr: Some(f64::NAN), ..Default::default() }).is_err());
        assert!(resolve_viewport_req(&ResizeReq { width: Some(800), height: Some(600), dpr: Some(5.0), ..Default::default() }).is_err());
    }

    #[test]
    fn coord_space_parsing_and_conversion() {
        assert_eq!(CoordSpace::parse(None).unwrap(), CoordSpace::Css);
        assert_eq!(CoordSpace::parse(Some("")).unwrap(), CoordSpace::Css);
        assert_eq!(CoordSpace::parse(Some("css")).unwrap(), CoordSpace::Css);
        assert_eq!(CoordSpace::parse(Some("IMAGE")).unwrap(), CoordSpace::Image);
        assert_eq!(CoordSpace::parse(Some(" normalized ")).unwrap(), CoordSpace::Normalized);
        assert!(CoordSpace::parse(Some("screen")).is_err());

        let desktop = ViewportState::default(); // 1280x900, dpr=1
        assert_eq!(
            resolve_click_coords(640.0, 450.0, CoordSpace::Css, &desktop, None).unwrap(),
            (640.0, 450.0)
        );
        assert_eq!(
            resolve_click_coords(640.0, 450.0, CoordSpace::Image, &desktop, None).unwrap(),
            (640.0, 450.0)
        );
        assert_eq!(
            resolve_click_coords(0.5, 0.25, CoordSpace::Normalized, &desktop, None).unwrap(),
            (640.0, 225.0)
        );

        // Tablet DPR=2 (768x1024 CSS -> 1536x2048 image)
        let tablet = ViewportState { width: 768, height: 1024, dpr: 2.0, mobile: true };
        let (x, y) = resolve_click_coords(768.0, 1024.0, CoordSpace::Image, &tablet, None).unwrap();
        assert!((x - 384.0).abs() < 1e-9 && (y - 512.0).abs() < 1e-9);

        // Mobile DPR=3 (390x844 CSS -> 1170x2532 image)
        let mobile = ViewportState { width: 390, height: 844, dpr: 3.0, mobile: true };
        let (x, y) = resolve_click_coords(585.0, 1266.0, CoordSpace::Image, &mobile, Some((1170, 2532))).unwrap();
        assert!((x - 195.0).abs() < 1e-9 && (y - 422.0).abs() < 1e-9);

        // Actual captured screenshot dims override nominal vp * dpr when present.
        let (x, y) = resolve_click_coords(1000.0, 500.0, CoordSpace::Image, &desktop, Some((2000, 1000))).unwrap();
        assert!((x - 640.0).abs() < 1e-9 && (y - 450.0).abs() < 1e-9);

        // Bounds and non-finite checks.
        assert!(resolve_click_coords(-1.0, 10.0, CoordSpace::Css, &desktop, None).is_err());
        assert!(resolve_click_coords(1281.0, 10.0, CoordSpace::Css, &desktop, None).is_err());
        assert!(resolve_click_coords(10.0, 901.0, CoordSpace::Css, &desktop, None).is_err());
        assert!(resolve_click_coords(1171.0, 100.0, CoordSpace::Image, &mobile, Some((1170, 2532))).is_err());
        assert!(resolve_click_coords(1.01, 0.5, CoordSpace::Normalized, &desktop, None).is_err());
        assert!(resolve_click_coords(0.5, -0.01, CoordSpace::Normalized, &desktop, None).is_err());
        assert!(resolve_click_coords(f64::NAN, 10.0, CoordSpace::Css, &desktop, None).is_err());
        assert!(resolve_click_coords(f64::INFINITY, 10.0, CoordSpace::Image, &desktop, None).is_err());
    }
}

#[cfg(test)]
mod input_batch_tests {
    use super::*;

    fn batch(json: serde_json::Value) -> Result<InputBatchReq, serde_json::Error> {
        serde_json::from_value(json)
    }

    #[test]
    fn parses_ordered_key_and_wheel_events() {
        let b = batch(serde_json::json!({ "tab": 3, "events": [
            { "type": "key", "event": "down", "key": "A", "code": "KeyA", "key_code": 65, "text": "A", "repeat": true, "modifiers": 8 },
            { "type": "wheel", "x": 1.0, "y": 2.0, "dy": 120.0 },
            { "type": "key", "event": "up", "key": "A", "code": "KeyA", "modifiers": 8 },
        ]}))
        .unwrap();
        assert_eq!(b.tab, Some(3));
        assert!(matches!(&b.events[0], InputEvent::Key(k) if k.repeat && k.modifiers == 8 && k.event == "down"));
        assert!(matches!(&b.events[1], InputEvent::Wheel(w) if w.dy == 120.0 && w.dx == 0.0));
        assert!(matches!(&b.events[2], InputEvent::Key(k) if k.event == "up"));
        let (_, down) = key_params(match &b.events[0] { InputEvent::Key(k) => k, _ => unreachable!() }).unwrap();
        assert!(down);
    }

    #[test]
    fn rejects_unknown_types_and_bad_fields() {
        assert!(batch(serde_json::json!({ "events": [{ "type": "click", "x": 1, "y": 1 }] })).is_err());
        assert!(batch(serde_json::json!({ "events": [{ "type": "wheel", "x": "a", "y": 1 }] })).is_err());
        assert!(batch(serde_json::json!({ "events": "nope" })).is_err());
        let key = |v: serde_json::Value| -> KeyReq { serde_json::from_value(v).unwrap() };
        assert!(key_params(&key(serde_json::json!({ "event": "press-ish", "key": "a" }))).is_err());
        assert!(key_params(&key(serde_json::json!({ "event": "down" }))).is_err());
        assert!(key_params(&key(serde_json::json!({ "event": "down", "key": "a", "modifiers": 99 }))).is_err());
        assert!(key_params(&key(serde_json::json!({ "event": "down", "key": "a".repeat(65) }))).is_err());
        let wheel = |v: serde_json::Value| -> WheelReq { serde_json::from_value(v).unwrap() };
        assert!(validate_wheel(&wheel(serde_json::json!({ "x": -1.0, "y": 0.0 }))).is_err());
        assert!(validate_wheel(&wheel(serde_json::json!({ "x": 1.0, "y": 1.0, "dy": 5.0 }))).is_ok());
        assert!(validate_wheel(&wheel(serde_json::json!({ "x": 1.0, "y": 1.0, "dy": 10_001.0 }))).is_err());
    }

    #[test]
    fn enter_inserts_return_and_chords_name_editing_commands() {
        use chromiumoxide::cdp::browser_protocol::input::DispatchKeyEventType;
        let key = |v: serde_json::Value| -> KeyReq { serde_json::from_value(v).unwrap() };
        let (enter, _) = key_params(&key(serde_json::json!({ "event": "down", "key": "Enter", "code": "Enter", "key_code": 13 }))).unwrap();
        assert_eq!(enter.text.as_deref(), Some("\r"));
        assert_eq!(enter.r#type, DispatchKeyEventType::KeyDown);
        let (up, _) = key_params(&key(serde_json::json!({ "event": "up", "key": "Enter" }))).unwrap();
        assert!(up.text.is_none());
        let (sel, _) = key_params(&key(serde_json::json!({ "event": "down", "key": "a", "text": "a", "modifiers": 4 }))).unwrap();
        assert!(sel.text.is_none());
        assert_eq!(sel.r#type, DispatchKeyEventType::RawKeyDown);
        assert_eq!(sel.commands, Some(vec!["selectAll".to_string()]));
        let (redo, _) = key_params(&key(serde_json::json!({ "event": "down", "key": "Z", "modifiers": 2 | 8 }))).unwrap();
        assert_eq!(redo.commands, Some(vec!["redo".to_string()]));
        let (other, _) = key_params(&key(serde_json::json!({ "event": "down", "key": "k", "modifiers": 2 }))).unwrap();
        assert!(other.commands.is_none());
        assert_eq!(other.modifiers, Some(2));
    }

    #[test]
    fn input_batch_is_lock_gated_for_agents_only() {
        use axum::http::Method;
        assert!(lock_blocks(&Method::POST, "/api/input-batch", false, true));
        assert!(!lock_blocks(&Method::POST, "/api/input-batch", true, true));
        assert!(!lock_blocks(&Method::GET, "/api/viewport-frame", false, true));
    }
}
