//! `darklua gui`: a local, token-protected control panel (served on 127.0.0.1 and shown in an
//! app-style browser window) that walks through install -> Steam hook -> bridge -> Steam ->
//! add game -> download with live progress.
//!
//! Security model: binds to loopback only, rejects unexpected `Host` headers (DNS rebinding),
//! and requires a per-launch random token (passed to the page in the URL fragment, never sent
//! to a server) on every `/api` call. The bridge token is attached server-side when proxying,
//! so it never reaches the page.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::Bytes,
    extract::{Path, Request, State},
    http::{header, HeaderMap, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use subtle::ConstantTimeEq;

use crate::engine::{agent, catalog_list, charts, install, steamhook};
use crate::server::auth::get_or_create_token;
use crate::server::cdp;
use crate::util::paths::DarkLuaPaths;

const PAGE: &str = include_str!("gui.html");
const CLOSING_PAGE: &str = include_str!("closing.html");
const BRIDGE_PORT: u16 = 6767;

/// Bridge endpoints the GUI may call (everything else is refused).
const PROXY_ALLOW: &[&str] = &[
    "health", "search", "add", "install", "queue", "cancel", "remove", "library", "status",
];

struct GuiState {
    paths: DarkLuaPaths,
    gui_token: String,
    port: u16,
    http: reqwest::Client,
    /// Unix seconds of the last authenticated page call (0 = page never connected).
    last_seen: AtomicI64,
    /// Set once the close sequence has started (so the idle watchdog does not race it).
    closing: std::sync::atomic::AtomicBool,
    /// Games the Sushi repo can provide (cached on disk, refreshed in the background).
    catalog: parking_lot::RwLock<catalog_list::CatalogList>,
    catalog_loading: std::sync::atomic::AtomicBool,
    catalog_error: parking_lot::Mutex<Option<String>>,
    /// Public Steam charts used for sorting (cached on disk, refreshed in the background).
    charts: parking_lot::RwLock<charts::Charts>,
    charts_loading: std::sync::atomic::AtomicBool,
    charts_error: parking_lot::Mutex<Option<String>>,
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Deserialize)]
struct HookReq {
    enabled: bool,
}
#[derive(Deserialize)]
struct BridgeReq {
    running: bool,
}
#[derive(Deserialize)]
struct SteamReq {
    action: String,
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.as_bytes().ct_eq(b.as_bytes()).into()
}

fn err(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "ok": false, "error": msg }))).into_response()
}

/// Rejects foreign `Host` headers and requires the GUI token on `/api/*`.
async fn guard(State(st): State<Arc<GuiState>>, req: Request, next: Next) -> Response {
    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(|h| h == format!("127.0.0.1:{}", st.port) || h == format!("localhost:{}", st.port));
    if !host_ok {
        return err(StatusCode::FORBIDDEN, "bad host");
    }
    if req.uri().path().starts_with("/api/") {
        let tok_ok = req
            .headers()
            .get("x-gui-token")
            .and_then(|h| h.to_str().ok())
            .is_some_and(|t| ct_eq(t, &st.gui_token));
        if !tok_ok {
            return err(StatusCode::UNAUTHORIZED, "missing or invalid GUI token");
        }
        st.last_seen.store(now_secs(), Ordering::Relaxed);
    }
    next.run(req).await
}

async fn closing_page() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        CLOSING_PAGE,
    )
}

/// Called by the page when it is unloading. If no page comes back within a few seconds (i.e. it
/// was closed, not reloaded), shows a small "shutting down" window that turns everything off.
async fn api_closing(State(st): State<Arc<GuiState>>) -> impl IntoResponse {
    if !st.closing.swap(true, Ordering::Relaxed) {
        tokio::spawn(async move {
            let t0 = now_secs();
            tokio::time::sleep(Duration::from_secs(4)).await;
            if st.last_seen.load(Ordering::Relaxed) > t0 {
                st.closing.store(false, Ordering::Relaxed); // page reloaded and is back
                return;
            }
            let url = format!("http://127.0.0.1:{}/closing#{}", st.port, st.gui_token);
            open_window(&url, "460,230");
        });
    }
    Json(json!({ "ok": true }))
}

async fn api_quit() -> impl IntoResponse {
    tokio::spawn(async {
        tokio::time::sleep(Duration::from_millis(800)).await;
        std::process::exit(0);
    });
    Json(json!({ "ok": true }))
}

async fn page() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        PAGE,
    )
}

async fn bridge_up(http: &reqwest::Client) -> bool {
    http.get(format!("http://127.0.0.1:{BRIDGE_PORT}/health"))
        .timeout(Duration::from_millis(800))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

fn hook_enabled(paths: &DarkLuaPaths) -> bool {
    paths.cef_marker_candidates().iter().any(|m| m.exists())
        && agent::is_bridge_agent_installed(paths)
}

async fn api_state(State(st): State<Arc<GuiState>>) -> impl IntoResponse {
    let paths = st.paths.clone();
    let steam_exe = paths.steam_root().join("steam.exe");
    let steam_found = steam_exe.is_file() || cfg!(not(windows));
    let (steam_running, installed) = {
        let p = paths.clone();
        tokio::task::spawn_blocking(move || (steamhook::is_steam_running(), p.installed_binary().is_file()))
            .await
            .unwrap_or((false, false))
    };
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "installed": installed,
        "install_path": paths.installed_binary().to_string_lossy(),
        "steam_found": steam_found,
        "steam_root": paths.steam_root().to_string_lossy(),
        "hook_enabled": hook_enabled(&paths),
        "bridge_running": bridge_up(&st.http).await,
        "steam_running": steam_running,
        "cdp_active": cdp::is_cdp_available(Duration::from_millis(600)).await,
    }))
}

#[derive(Deserialize)]
struct AccountReq {
    id: String,
}
#[derive(Deserialize)]
struct BlockReq {
    id: String,
    blocked: bool,
}

async fn api_accounts(State(st): State<Arc<GuiState>>) -> impl IntoResponse {
    let paths = st.paths.clone();
    let out = tokio::task::spawn_blocking(move || {
        let accounts = install::list_accounts(&paths.loginusers_path());
        let blocked = install::blocked_accounts(&paths);
        let active = install::owner_account(&paths);
        json!({
            "ok": true,
            "active": active,
            "accounts": accounts.iter().map(|a| json!({
                "id": a.id, "account": a.account_name, "persona": a.persona_name,
                "blocked": blocked.contains(&a.id),
            })).collect::<Vec<_>>(),
        })
    })
    .await
    .unwrap_or_else(|e| json!({ "ok": false, "error": e.to_string() }));
    Json(out)
}

async fn api_account(State(st): State<Arc<GuiState>>, Json(req): Json<AccountReq>) -> impl IntoResponse {
    if install::blocked_accounts(&st.paths).contains(&req.id) {
        return err(StatusCode::BAD_REQUEST, "that account is blocked");
    }
    if !install::list_accounts(&st.paths.loginusers_path()).iter().any(|a| a.id == req.id) {
        return err(StatusCode::BAD_REQUEST, "unknown account");
    }
    let _ = std::fs::create_dir_all(st.paths.support_dir());
    match std::fs::write(st.paths.support_dir().join("owner_account.txt"), &req.id) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

async fn api_account_block(State(st): State<Arc<GuiState>>, Json(req): Json<BlockReq>) -> impl IntoResponse {
    match install::set_account_blocked(&st.paths, &req.id, req.blocked) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// Starts a background refresh of the Sushi game list (no-op if one is already running).
fn start_catalog_refresh(st: Arc<GuiState>) {
    if st.catalog_loading.swap(true, Ordering::Relaxed) {
        return;
    }
    tokio::spawn(async move {
        let client = reqwest::Client::new();
        match catalog_list::refresh(&client, &st.paths).await {
            Ok(list) => {
                *st.catalog.write() = list;
                *st.catalog_error.lock() = None;
            }
            Err(e) => *st.catalog_error.lock() = Some(e),
        }
        st.catalog_loading.store(false, Ordering::Relaxed);
    });
}

fn start_charts_refresh(st: Arc<GuiState>) {
    if st.charts_loading.swap(true, Ordering::Relaxed) {
        return;
    }
    tokio::spawn(async move {
        let client = reqwest::Client::new();
        match charts::refresh(&client, &st.paths).await {
            Ok(c) => {
                *st.charts.write() = c;
                *st.charts_error.lock() = None;
            }
            Err(e) => *st.charts_error.lock() = Some(e),
        }
        st.charts_loading.store(false, Ordering::Relaxed);
    });
}

async fn api_charts(State(st): State<Arc<GuiState>>) -> impl IntoResponse {
    let c = st.charts.read();
    Json(json!({
        "ok": true,
        "loading": st.charts_loading.load(Ordering::Relaxed),
        "error": st.charts_error.lock().clone(),
        "updated": c.updated,
        "lists": c.lists,
    }))
}

async fn api_charts_refresh(State(st): State<Arc<GuiState>>) -> impl IntoResponse {
    start_charts_refresh(st);
    Json(json!({ "ok": true }))
}

async fn api_catalog(State(st): State<Arc<GuiState>>) -> impl IntoResponse {
    let list = st.catalog.read();
    Json(json!({
        "ok": true,
        "loading": st.catalog_loading.load(Ordering::Relaxed),
        "error": st.catalog_error.lock().clone(),
        "updated": list.updated,
        "games": list.games,
    }))
}

async fn api_catalog_refresh(State(st): State<Arc<GuiState>>) -> impl IntoResponse {
    start_catalog_refresh(st);
    Json(json!({ "ok": true }))
}

async fn api_hook(State(st): State<Arc<GuiState>>, Json(req): Json<HookReq>) -> impl IntoResponse {
    let paths = st.paths.clone();
    let out = tokio::task::spawn_blocking(move || {
        if req.enabled {
            steamhook::enable_hook(&paths)
        } else {
            steamhook::disable_hook(&paths)
        }
    })
    .await
    .unwrap_or_else(|e| json!({ "ok": false, "error": e.to_string() }));
    Json(out)
}

async fn api_bridge(State(st): State<Arc<GuiState>>, Json(req): Json<BridgeReq>) -> impl IntoResponse {
    if req.running {
        if bridge_up(&st.http).await {
            return Json(json!({ "ok": true, "already": true })).into_response();
        }
        match spawn_bridge(&st.paths) {
            Ok(()) => {
                for _ in 0..30 {
                    if bridge_up(&st.http).await {
                        return Json(json!({ "ok": true })).into_response();
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                err(StatusCode::GATEWAY_TIMEOUT, "bridge did not start within 6s")
            }
            Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &e),
        }
    } else {
        stop_bridge();
        tokio::time::sleep(Duration::from_millis(500)).await;
        Json(json!({ "ok": true, "running": bridge_up(&st.http).await })).into_response()
    }
}

fn spawn_bridge(paths: &DarkLuaPaths) -> Result<(), String> {
    let bin = agent::preferred_binary_path(paths);
    let logs = paths.logs_dir();
    std::fs::create_dir_all(&logs).map_err(|e| e.to_string())?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs.join("bridge.log"))
        .map_err(|e| e.to_string())?;
    let log_err = log.try_clone().map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new(bin);
    cmd.args(["bridge", "serve"])
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(log_err);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW | DETACHED_PROCESS: outlives the GUI, no console window.
        cmd.creation_flags(0x0800_0000 | 0x0000_0008);
    }
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

fn stop_bridge() {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let script = "Get-CimInstance Win32_Process -Filter \"Name='darklua.exe'\" | \
            Where-Object { $_.CommandLine -match 'bridge\\s+serve' } | \
            ForEach-Object { Stop-Process -Id $_.ProcessId -Force }";
        let _ = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", script])
            .creation_flags(0x0800_0000)
            .status();
    }
}

async fn api_steam(State(st): State<Arc<GuiState>>, Json(req): Json<SteamReq>) -> impl IntoResponse {
    if req.action != "launch" && req.action != "restart" {
        return err(StatusCode::BAD_REQUEST, "action must be launch or restart");
    }
    if cfg!(windows) && !st.paths.steam_root().join("steam.exe").is_file() {
        return err(StatusCode::NOT_FOUND, "steam.exe not found");
    }
    // restart_steam is also a clean "launch" when Steam is not running. Runs in the background;
    // the page polls /api/state for the result.
    let paths = st.paths.clone();
    tokio::spawn(async move {
        let _ = steamhook::restart_steam(&paths, true).await;
    });
    Json(json!({ "ok": true })).into_response()
}

#[derive(Deserialize)]
struct LaunchReq {
    appid: u32,
}

/// Starts an installed game's exe directly (skipping Steam's pre-launch update check).
/// Steam must be running so Steamworks and the license still work.
async fn api_launch_game(State(st): State<Arc<GuiState>>, Json(req): Json<LaunchReq>) -> impl IntoResponse {
    let paths = st.paths.clone();
    let appid = req.appid;
    let res = tokio::task::spawn_blocking(move || -> Result<String, String> {
        if !steamhook::is_steam_running() {
            return Err("Steam isn't running. Start Steam first (Setup tab), then launch the game.".into());
        }
        let steamapps = paths.steamapps_dir_for(appid);
        let installdir = install::manifest_installdir(&steamapps, appid)
            .ok_or("Game isn't installed (no appmanifest).")?;
        let game_dir = crate::util::paths::safe_join_relative(&steamapps.join("common"), &installdir)
            .map_err(|e| e.to_string())?;
        if !game_dir.is_dir() {
            return Err("Install folder not found. Download the game first.".into());
        }
        let exe_rel = crate::engine::appinfo::open_cached(paths.appinfo_path())
            .ok()
            .and_then(|r| r.get_launch_executable(appid))
            .ok_or("Couldn't find this game's launch executable in Steam's app info.")?;
        let mut exe = crate::util::paths::safe_join_relative(&game_dir, &exe_rel.replace('\\', "/"))
            .map_err(|e| e.to_string())?;
        if !exe.is_file() {
            return Err(format!("Executable not found: {exe_rel}"));
        }
        // Offline bypass on: run the game exe itself instead of the anti-cheat launcher.
        if let Some(alt) = bypass_exe(appid) {
            let dir = exe.parent().unwrap_or(&game_dir);
            if dir.join("steam_appid.txt").is_file() && dir.join(alt).is_file() {
                exe = dir.join(alt);
            }
        }
        let work = exe.parent().unwrap_or(&game_dir).to_path_buf();
        std::process::Command::new(&exe)
            .current_dir(work)
            .env("SteamAppId", appid.to_string())
            .env("SteamGameId", appid.to_string())
            .spawn()
            .map_err(|e| format!("Couldn't start the game: {e}"))?;
        Ok(exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or(exe_rel))
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(exe) => Json(json!({ "ok": true, "exe": exe })).into_response(),
        Err(m) => err(StatusCode::BAD_REQUEST, &m),
    }
}

/// Games with an offline "no anti-cheat" mode: the plain game exe that runs without the
/// anti-cheat launcher once `steam_appid.txt` sits beside it. Offline play only.
fn bypass_exe(appid: u32) -> Option<&'static str> {
    match appid {
        1245620 => Some("eldenring.exe"), // Elden Ring (EAC)
        _ => None,
    }
}

/// Folder holding the bypass exe for an installed game (the launch exe's folder).
fn bypass_dir(paths: &DarkLuaPaths, appid: u32) -> Option<PathBuf> {
    let alt = bypass_exe(appid)?;
    let steamapps = paths.steamapps_dir_for(appid);
    let installdir = install::manifest_installdir(&steamapps, appid)?;
    let game_dir = crate::util::paths::safe_join_relative(&steamapps.join("common"), &installdir).ok()?;
    let rel = crate::engine::appinfo::open_cached(paths.appinfo_path())
        .ok()
        .and_then(|r| r.get_launch_executable(appid))?;
    let exe = crate::util::paths::safe_join_relative(&game_dir, &rel.replace('\\', "/")).ok()?;
    let dir = exe.parent()?.to_path_buf();
    dir.join(alt).is_file().then_some(dir)
}

/// Which supported installed games currently have the bypass on.
async fn api_bypass_state(State(st): State<Arc<GuiState>>) -> impl IntoResponse {
    let paths = st.paths.clone();
    let apps = tokio::task::spawn_blocking(move || {
        let mut m = serde_json::Map::new();
        for appid in [1245620u32] {
            if let Some(dir) = bypass_dir(&paths, appid) {
                m.insert(appid.to_string(), json!(dir.join("steam_appid.txt").is_file()));
            }
        }
        m
    })
    .await
    .unwrap_or_default();
    Json(json!({ "ok": true, "apps": apps }))
}

#[derive(Deserialize)]
struct BypassReq {
    appid: u32,
    enabled: bool,
}

async fn api_bypass(State(st): State<Arc<GuiState>>, Json(req): Json<BypassReq>) -> impl IntoResponse {
    let paths = st.paths.clone();
    let res = tokio::task::spawn_blocking(move || -> Result<(), String> {
        let dir = bypass_dir(&paths, req.appid).ok_or("This game has no bypass option, or isn't installed.")?;
        let f = dir.join("steam_appid.txt");
        if req.enabled {
            std::fs::write(&f, format!("{}\r\n", req.appid)).map_err(|e| e.to_string())
        } else if f.is_file() {
            std::fs::remove_file(&f).map_err(|e| e.to_string())
        } else {
            Ok(())
        }
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    match res {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(m) => err(StatusCode::BAD_REQUEST, &m),
    }
}

/// Opens an installed game's folder in Explorer.
async fn api_open_game_dir(State(st): State<Arc<GuiState>>, Json(req): Json<LaunchReq>) -> impl IntoResponse {
    let steamapps = st.paths.steamapps_dir_for(req.appid);
    let Some(installdir) = install::manifest_installdir(&steamapps, req.appid) else {
        return err(StatusCode::BAD_REQUEST, "Game isn't installed (no appmanifest).");
    };
    let dir = match crate::util::paths::safe_join_relative(&steamapps.join("common"), &installdir) {
        Ok(d) => d,
        Err(e) => return err(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    if !dir.is_dir() {
        return err(StatusCode::BAD_REQUEST, "Install folder not found. Download the game first.");
    }
    match std::process::Command::new("explorer.exe").arg(&dir).spawn() {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, &format!("Couldn't open folder: {e}")),
    }
}

/// Steam library folders new downloads can go to, and the one currently chosen.
async fn api_libraries(State(st): State<Arc<GuiState>>) -> impl IntoResponse {
    let roots = st.paths.library_roots();
    let current = st.paths.default_library().unwrap_or_else(|| st.paths.steam_root());
    Json(json!({
        "ok": true,
        "libraries": roots.iter().map(|p| p.to_string_lossy()).collect::<Vec<_>>(),
        "current": current.to_string_lossy(),
    }))
}

#[derive(Deserialize)]
struct LibraryReq {
    path: String,
}

async fn api_set_library(State(st): State<Arc<GuiState>>, Json(req): Json<LibraryReq>) -> impl IntoResponse {
    match st.paths.set_default_library(std::path::Path::new(&req.path)) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(m) => err(StatusCode::BAD_REQUEST, &m),
    }
}

const FAVICON: &[u8] = include_bytes!("../../assets/darklua_icon.png");

async fn favicon() -> Response {
    ([(header::CONTENT_TYPE, "image/png")], FAVICON).into_response()
}

/// Forwards an allow-listed call to the bridge, attaching the bridge token server-side.
async fn api_proxy(
    State(st): State<Arc<GuiState>>,
    Path(rest): Path<String>,
    method: Method,
    headers: HeaderMap,
    req: Request,
) -> Response {
    let first = rest.split('/').next().unwrap_or("");
    if !PROXY_ALLOW.contains(&first) || rest.contains("..") {
        return err(StatusCode::FORBIDDEN, "endpoint not allowed");
    }
    let query = req.uri().query().map(|q| format!("?{q}")).unwrap_or_default();
    let body: Bytes = match axum::body::to_bytes(req.into_body(), 1 << 20).await {
        Ok(b) => b,
        Err(_) => return err(StatusCode::BAD_REQUEST, "bad body"),
    };
    let token = match get_or_create_token(&st.paths) {
        Ok(t) => t,
        Err(e) => return err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    let url = format!("http://127.0.0.1:{BRIDGE_PORT}/{rest}{query}");
    let mut rb = st
        .http
        .request(method, url)
        .header("x-darklua-token", token)
        .timeout(Duration::from_secs(180));
    if !body.is_empty() {
        let ct = headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/json")
            .to_string();
        rb = rb.header(header::CONTENT_TYPE, ct).body(body);
    }
    match rb.send().await {
        Ok(resp) => {
            let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let bytes = resp.bytes().await.unwrap_or_default();
            (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response()
        }
        Err(e) => err(
            StatusCode::BAD_GATEWAY,
            &format!("bridge not reachable ({e}). Start the bridge first."),
        ),
    }
}

fn open_window(url: &str, size: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let candidates = [
            std::env::var_os("ProgramFiles(x86)"),
            std::env::var_os("ProgramFiles"),
        ];
        for base in candidates.into_iter().flatten() {
            let edge = PathBuf::from(base).join("Microsoft/Edge/Application/msedge.exe");
            if edge.is_file()
                && std::process::Command::new(&edge)
                    .arg(format!("--app={url}"))
                    .arg(format!("--window-size={size}"))
                    .spawn()
                    .is_ok()
            {
                return;
            }
        }
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(url)
            .creation_flags(0x0800_0000)
            .spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = url;
    }
}

pub async fn run_gui(
    paths: DarkLuaPaths,
    port: u16,
    open: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut raw = [0u8; 24];
    getrandom::getrandom(&mut raw).map_err(|e| format!("CSPRNG failure: {e}"))?;
    let gui_token = hex::encode(raw);

    let state = Arc::new(GuiState {
        paths,
        gui_token: gui_token.clone(),
        port,
        http: reqwest::Client::builder().timeout(Duration::from_secs(30)).build()?,
        last_seen: AtomicI64::new(0),
        closing: std::sync::atomic::AtomicBool::new(false),
        catalog: parking_lot::RwLock::new(catalog_list::CatalogList::default()),
        catalog_loading: std::sync::atomic::AtomicBool::new(false),
        catalog_error: parking_lot::Mutex::new(None),
        charts: parking_lot::RwLock::new(charts::Charts::default()),
        charts_loading: std::sync::atomic::AtomicBool::new(false),
        charts_error: parking_lot::Mutex::new(None),
    });
    {
        let cached = charts::load_cached(&state.paths);
        let fresh = charts::is_fresh(&cached);
        *state.charts.write() = cached;
        if !fresh {
            start_charts_refresh(Arc::clone(&state));
        }
    }
    {
        let cached = catalog_list::load_cached(&state.paths);
        let fresh = catalog_list::is_fresh(&cached);
        *state.catalog.write() = cached;
        if !fresh {
            start_catalog_refresh(Arc::clone(&state));
        }
    }

    let app = Router::new()
        .route("/", get(page))
        .route("/favicon.png", get(favicon))
        .route("/closing", get(closing_page))
        .route("/api/closing", post(api_closing))
        .route("/api/quit", post(api_quit))
        .route("/api/state", get(api_state))
        .route("/api/catalog", get(api_catalog))
        .route("/api/catalog-refresh", post(api_catalog_refresh))
        .route("/api/charts", get(api_charts))
        .route("/api/charts-refresh", post(api_charts_refresh))
        .route("/api/accounts", get(api_accounts))
        .route("/api/account", post(api_account))
        .route("/api/account-block", post(api_account_block))
        .route("/api/hook", post(api_hook))
        .route("/api/bridge", post(api_bridge))
        .route("/api/steam", post(api_steam))
        .route("/api/bypass-state", get(api_bypass_state))
        .route("/api/bypass", post(api_bypass))
        .route("/api/libraries", get(api_libraries))
        .route("/api/library", post(api_set_library))
        .route("/api/launch-game", post(api_launch_game))
        .route("/api/open-game-dir", post(api_open_game_dir))
        .route("/api/proxy/*rest", any(api_proxy))
        .layer(middleware::from_fn_with_state(Arc::clone(&state), guard))
        .with_state(Arc::clone(&state));

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("cannot listen on {addr} (is the GUI already open?): {e}"))?;
    let url = format!("http://127.0.0.1:{port}/#{gui_token}");
    println!("darkLua GUI running at http://127.0.0.1:{port}/ (close this window or press Ctrl+C to quit)");
    if open {
        // Off by default: start every session with the bridge stopped and the hook removed.
        let p = st_paths_for_reset(&state);
        let _ = tokio::task::spawn_blocking(move || {
            stop_bridge();
            steamhook::disable_hook(&p);
        })
        .await;
        // Steam must start after darkLua so it picks up the hook and new games: close it now
        // (unless a managed game is running, which would be killed with it).
        let p2 = state.paths.clone();
        if tokio::task::spawn_blocking(move || steamhook::running_managed_appids(&p2).is_empty())
            .await
            .unwrap_or(true)
        {
            steamhook::close_steam(&state.paths).await;
        }
        open_window(&url, "1000,860");
        // Quit when the window is closed: the page polls every ~1.5s (a minimized window may be
        // throttled to once a minute), so 90s of silence after it first connected means it is
        // gone. On quit, stop the bridge and remove the Steam hook.
        let watch = Arc::clone(&state);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                let seen = watch.last_seen.load(Ordering::Relaxed);
                if seen != 0 && now_secs() - seen > 90 && !watch.closing.load(Ordering::Relaxed) {
                    // A hidden window behind a full-screen game is throttled, not closed: while a
                    // managed game runs, keep going and give the page a fresh 90s once it exits.
                    let paths = watch.paths.clone();
                    let gaming = tokio::task::spawn_blocking({
                        let p = paths.clone();
                        move || !steamhook::running_managed_appids(&p).is_empty()
                    })
                    .await
                    .unwrap_or(false);
                    if gaming {
                        watch.last_seen.store(now_secs(), Ordering::Relaxed);
                        continue;
                    }
                    let _ = tokio::task::spawn_blocking(move || {
                        stop_bridge();
                        steamhook::disable_hook(&paths);
                    })
                    .await;
                    std::process::exit(0);
                }
            }
        });
        #[cfg(windows)]
        {
            #[link(name = "kernel32")]
            extern "system" {
                fn FreeConsole() -> i32;
            }
            // SAFETY: FreeConsole takes no arguments and only detaches this process's console.
            unsafe {
                FreeConsole();
            }
        }
    } else {
        println!("Open: {url}");
    }
    axum::serve(listener, app).await?;
    Ok(())
}

fn st_paths_for_reset(st: &Arc<GuiState>) -> DarkLuaPaths {
    st.paths.clone()
}
