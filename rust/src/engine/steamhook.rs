//! Native in-client Steam CEF integration (100% Rust).
//!
//! Synchronizes managed games + the "Lua" collection safely in `SharedJSContext`,
//! and provides anti-loop stale-license remediation with running-game guards.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::engine::{
    agent, catalog, ensure, install, license,
};
use crate::server::cdp::{self, CdpSession};
use crate::storage::db::Database;
use crate::util::atomic::atomic_write;
use crate::util::paths::{safe_join_relative, DarkLuaPaths};

const STALE_RESTART_COOLDOWN_SECS: u64 = 600;
const MAX_STALE_RESTARTS: u32 = 2;
const NOTIFY_COOLDOWN_SECS: u64 = 1800;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedGameSummary {
    pub appid: u32,
    pub name: String,
    pub installed: bool,
    pub cover: String,
}

#[derive(Debug, Default)]
pub struct StaleLicenseState {
    pub last_restart: Option<Instant>,
    pub consecutive_restarts: u32,
    pub last_notify: Option<Instant>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HookManifest {
    enabled: bool,
    #[serde(default)]
    created_markers: Vec<String>,
    #[serde(default)]
    existed_markers: Vec<String>,
    bridge_agent: Option<String>,
}

/// Enables Steam CEF debugging markers, installs the bridge autostart launcher,
/// and records `hook_manifest.json` for 100% clean reversibility.
pub fn enable_hook(paths: &DarkLuaPaths) -> Value {
    let _ = std::fs::create_dir_all(paths.support_dir());
    let mut created_markers = Vec::new();
    let mut existed_markers = Vec::new();
    // Markers a previous `enable` created must stay recorded as ours, so `disable` removes them
    // even if `enable` runs again later (re-running must not reclassify them as pre-existing).
    let previously_created: Vec<String> = fs::read_to_string(paths.hook_manifest_path())
        .ok()
        .and_then(|s| serde_json::from_str::<HookManifest>(&s).ok())
        .map(|m| m.created_markers)
        .unwrap_or_default();

    for marker in paths.cef_marker_candidates() {
        let Some(parent) = marker.parent() else {
            continue;
        };
        if !parent.is_dir() {
            continue;
        }
        if marker.exists() {
            let key = marker.to_string_lossy().into_owned();
            if previously_created.contains(&key) {
                created_markers.push(key);
            } else {
                existed_markers.push(key);
            }
        } else if fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)
            .is_ok()
        {
            created_markers.push(marker.to_string_lossy().into_owned());
        }
    }

    let agent_res = agent::install_bridge_agent(paths);
    let bridge_agent = agent_res
        .as_ref()
        .ok()
        .map(|p| p.to_string_lossy().into_owned());

    let manifest = HookManifest {
        enabled: true,
        created_markers: created_markers.clone(),
        existed_markers: existed_markers.clone(),
        bridge_agent: bridge_agent.clone(),
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(&manifest) {
        let _ = atomic_write(paths.hook_manifest_path(), &bytes);
    }

    json!({
        "ok": true,
        "created": created_markers,
        "existed": existed_markers,
        "agent": {
            "ok": agent_res.is_ok(),
            "path": bridge_agent,
        }
    })
}

/// Removes Steam CEF markers created by darkLua and deletes the bridge autostart launcher.
pub fn disable_hook(paths: &DarkLuaPaths) -> Value {
    let mut manifest: HookManifest = fs::read_to_string(paths.hook_manifest_path())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();

    let mut removed = Vec::new();
    for m in &manifest.created_markers {
        let p = PathBuf::from(m);
        if p.exists() && fs::remove_file(&p).is_ok() {
            removed.push(m.clone());
        }
    }

    let agent_removed = agent::remove_bridge_agent(paths);
    manifest.enabled = false;
    manifest.bridge_agent = None;
    if let Ok(bytes) = serde_json::to_vec_pretty(&manifest) {
        let _ = atomic_write(paths.hook_manifest_path(), &bytes);
    }

    json!({
        "ok": true,
        "removed": removed,
        "agent_removed": agent_removed,
    })
}

/// Checks CEF marker presence, CDP availability, open tabs, and LaunchAgent status.
pub async fn get_status(client: &reqwest::Client, paths: &DarkLuaPaths) -> Value {
    let marker = paths.steam_root().join(".cef-enable-remote-debugging");
    let marker_present = marker.exists();
    let mut cdp_available = false;
    let mut tabs_out = Vec::new();

    if cdp::is_cdp_available(Duration::from_millis(200)).await {
        if let Ok(tabs) = cdp::fetch_tabs(client).await {
            cdp_available = true;
            for t in tabs {
                if t.ws_url.is_some() {
                    tabs_out.push(json!({
                        "title": t.title,
                        "url": t.url,
                        "id": t.id,
                    }));
                }
            }
        }
    }

    json!({
        "marker_present": marker_present,
        "cdp_available": cdp_available,
        "tabs_count": tabs_out.len(),
        "tabs": tabs_out,
        "agent_installed": agent::is_bridge_agent_installed(paths),
    })
}

/// Shows a Windows balloon notification.
pub fn notify(title: &str, message: &str) -> bool {

        {
        // Balloon tip via PowerShell; values pass through env vars (never interpolated).
        use std::os::windows::process::CommandExt;
        let script = "Add-Type -AssemblyName System.Windows.Forms; Add-Type -AssemblyName System.Drawing; \
            $n = New-Object System.Windows.Forms.NotifyIcon; \
            $n.Icon = [System.Drawing.SystemIcons]::Information; $n.Visible = $true; \
            $n.ShowBalloonTip(5000, $env:DARKLUA_NOTIFY_TITLE, $env:DARKLUA_NOTIFY_MSG, 'Info'); \
            Start-Sleep -Seconds 6; $n.Dispose()";
        std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", script])
            .env("DARKLUA_NOTIFY_TITLE", title)
            .env("DARKLUA_NOTIFY_MSG", message)
            .creation_flags(0x0800_0000)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .is_ok()
    }

}

/// Runs a Windows command with no console window, returning its success.
fn win_cmd(program: &str, args: &[&str]) -> bool {
    use std::os::windows::process::CommandExt;
    std::process::Command::new(program)
        .args(args)
        .creation_flags(0x0800_0000)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn is_steam_running() -> bool {

        {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq steam.exe", "/NH"])
            .creation_flags(0x0800_0000)
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .to_ascii_lowercase()
                    .contains("steam.exe")
            })
            .unwrap_or(false)
    }

}

/// Cleanly quits Steam (graceful `-shutdown`, then force-kill if it lingers). No-op if not running.
pub async fn close_steam(paths: &DarkLuaPaths) {
    if !is_steam_running() {
        return;
    }
    let steam_exe = paths.steam_root().join("steam.exe");
    if steam_exe.is_file() {
        let _ = tokio::process::Command::new(&steam_exe)
            .arg("-shutdown")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
    }
    let mut stopped = false;
    for _ in 0..50 {
        if !is_steam_running() {
            stopped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    if !stopped {
        let _ = tokio::task::spawn_blocking(|| {
            win_cmd("taskkill", &["/F", "/IM", "steam.exe"]);
            win_cmd("taskkill", &["/F", "/IM", "steamwebhelper.exe"]);
        })
        .await;
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
}

/// Cleanly quits Steam, reconciles licenses while Steam is stopped (preventing Steam exit overwrite),
/// and relaunches Steam with `-cef-enable-debugging`.
pub async fn restart_steam(paths: &DarkLuaPaths, auto_update_apps: bool) -> Value {
    let _ = enable_hook(paths);



        {
        let steam_exe = paths.steam_root().join("steam.exe");
        close_steam(paths).await;

        // Reconcile licenses while Steam is fully closed
        let paths_clone = paths.clone();
        let _ = tokio::task::spawn_blocking(move || ensure::ensure(&paths_clone, auto_update_apps))
            .await;

        tokio::time::sleep(Duration::from_millis(500)).await;
        if steam_exe.is_file() {
            let _ = std::process::Command::new(&steam_exe)
                .arg("-cef-enable-debugging")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
        }
    }



    json!({ "ok": true, "success": true, "restarted": true })
}

/// Detects managed games that currently have a running process
/// (prevents restarting Steam or overwriting files while gaming).
pub fn running_managed_appids(paths: &DarkLuaPaths) -> HashSet<u32> {
    let mut running = HashSet::new();

        {
        use std::os::windows::process::CommandExt;
        let stplug = paths.stplug_in_dir();
        // Executable paths of every running process (lowercased, `\` separators).
        let exe_paths: Vec<String> = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                "Get-Process | Where-Object { $_.Path } | ForEach-Object { $_.Path }",
            ])
            .creation_flags(0x0800_0000)
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .map(|l| l.trim().to_ascii_lowercase())
                    .filter(|l| !l.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        for lib_root in paths.library_roots() {
        let steamapps_dir = lib_root.join("steamapps");
        let Ok(entries) = fs::read_dir(&steamapps_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(aid) = name
                .to_str()
                .and_then(|n| n.strip_prefix("appmanifest_"))
                .and_then(|n| n.strip_suffix(".acf"))
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if !stplug.join(format!("{aid}.lua")).is_file() {
                continue;
            }
            let Ok(txt) = fs::read_to_string(entry.path()) else {
                continue;
            };
            let Ok(kv) = crate::engine::keyvalues::KeyValues::parse(&txt) else {
                continue;
            };
            let Some(inst) = kv
                .root
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("AppState"))
                .and_then(|(_, root)| root.get_str("installdir"))
            else {
                continue;
            };
            let Ok(dir) = safe_join_relative(&steamapps_dir.join("common"), inst) else {
                continue;
            };
            let mut prefix = dir.to_string_lossy().to_ascii_lowercase().replace('/', "\\");
            if !prefix.ends_with('\\') {
                prefix.push('\\');
            }
            if exe_paths.iter().any(|p| p.starts_with(&prefix)) {
                running.insert(aid);
            }
        }
        }
    }

    running
}

/// Returns managed base games immediately using local `appinfo.vdf` + SQLite cache (zero network I/O).
pub fn get_managed_games(db: &Mutex<Database>, paths: &DarkLuaPaths) -> Vec<ManagedGameSummary> {
    let roots = ensure::root_games(paths);
    roots
        .into_iter()
        .map(|aid| {
            let name = catalog::resolve_name_local(aid, Some(paths), Some(db))
                .unwrap_or_else(|| format!("Game {aid}"));
            let installed = install::is_game_installed(paths.steamapps_dir_for(aid), aid);
            ManagedGameSummary {
                appid: aid,
                name,
                installed,
                cover: catalog::cover_url(aid),
            }
        })
        .collect()
}

/// Queries running Steam client (`SharedJSContext`) for app ownership.
pub async fn client_app_licensed(client: &reqwest::Client, appid: u32) -> Option<bool> {
    let tabs = cdp::fetch_tabs(client).await.ok()?;
    let ws_url = tabs
        .into_iter()
        .find(|t| t.title == "SharedJSContext")
        .and_then(|t| t.ws_url)?;
    let mut sess = CdpSession::connect(&ws_url, Duration::from_secs(2))
        .await
        .ok()?;
    let expr = format!(
        "(async () => {{ if (!window.appStore || window.appStore.m_bIsInitialized !== true) return 'none'; return String(await SteamClient.Apps.GetIsSubscribedApp({appid})); }})()"
    );
    let res = sess.evaluate(&expr).await.ok().flatten();
    sess.close().await;
    match res.as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    }
}

/// Synchronizes managed games and the `"Lua"` Steam collection in `SharedJSContext` safely
/// using Steam's public MobX observables and collection methods.
pub async fn sync_library_in_steam(
    client: &reqwest::Client,
    db: &Mutex<Database>,
    paths: &DarkLuaPaths,
) -> Value {
    let auto_up = db
        .lock()
        .get_setting_bool("auto_update_apps", true)
        .unwrap_or(true);
    let paths_clone = paths.clone();
    let _ = tokio::task::spawn_blocking(move || {
        install::reconcile_installed_appmanifests(&paths_clone, auto_up);
    })
    .await;

    let managed = get_managed_games(db, paths);
    if managed.is_empty() {
        return json!({"ok": true, "count": 0});
    }

    let all_managed: Vec<u32> = managed.iter().map(|g| g.appid).collect();
    let installed_aids: Vec<u32> = managed
        .iter()
        .filter(|g| g.installed)
        .map(|g| g.appid)
        .collect();
    let uninstalled_aids: Vec<u32> = managed
        .iter()
        .filter(|g| !g.installed)
        .map(|g| g.appid)
        .collect();

    let Ok(tabs) = cdp::fetch_tabs(client).await else {
        return json!({"ok": false, "error": "CDP unavailable"});
    };
    let Some(ws_url) = tabs
        .into_iter()
        .find(|t| t.title == "SharedJSContext")
        .and_then(|t| t.ws_url)
    else {
        return json!({"ok": false, "error": "SharedJSContext not available"});
    };

    let Ok(mut sess) = CdpSession::connect(&ws_url, Duration::from_secs(3)).await else {
        return json!({"ok": false, "error": "CDP connect failed"});
    };

    let aids_json = serde_json::to_string(&all_managed).unwrap_or_else(|_| "[]".into());
    let installed_json = serde_json::to_string(&installed_aids).unwrap_or_else(|_| "[]".into());
    let uninstalled_json = serde_json::to_string(&uninstalled_aids).unwrap_or_else(|_| "[]".into());

    let script = format!(
        r#"(() => {{
            const appStore = window.appStore;
            if (!appStore) return JSON.stringify({{ ok: false, error: "Stores not ready" }});
            if (appStore.m_bIsInitialized !== true || !appStore.m_mapApps) {{
                return JSON.stringify({{ ok: false, error: "appStore not yet initialized" }});
            }}
            const csRaw = window.collectionStore ? window.collectionStore.m_mapCollectionsFromStorage : null;
            const collectionsReady = !!(csRaw && typeof csRaw.values === 'function' && csRaw.size > 0);
            const allManaged = {aids_json};
            const installedSet = new Set({installed_json});
            const uninstalled = new Set({uninstalled_json});
            window.__darkluaManagedSet = new Set(allManaged);

            try {{
                const sampleApp = appStore.m_mapApps.values().next().value;
                const appProto = sampleApp ? Object.getPrototypeOf(sampleApp) : null;
                if (appProto && typeof appProto.InitFromProto === 'function' && !appProto.InitFromProto.__darkluaWrapped) {{
                    const origInitFromProto = appProto.InitFromProto;
                    const wrappedInit = function(proto) {{
                        const res = origInitFromProto.apply(this, arguments);
                        try {{
                            if (window.__darkluaManagedSet && window.__darkluaManagedSet.has(this.appid)) {{
                                this.visible_in_game_list = true;
                                this.subscribed_to = true;
                                this.is_subscribed = true;
                            }}
                        }} catch (e) {{}}
                        return res;
                    }};
                    wrappedInit.__darkluaWrapped = true;
                    appProto.InitFromProto = wrappedInit;
                }}
            }} catch (e) {{}}

            let modifiedCount = 0;
            for (const aid of allManaged) {{
                const app = appStore.m_mapApps?.get(aid);
                if (app) {{
                    if (!app.visible_in_game_list) {{ app.visible_in_game_list = true; modifiedCount++; }}
                    if (!app.subscribed_to) {{ app.subscribed_to = true; modifiedCount++; }}
                    if (app.is_subscribed !== true) {{ app.is_subscribed = true; }}
                    if (installedSet.has(aid)) {{
                        try {{
                            if (window.SteamClient?.Downloads?.RemoveFromDownloadList) {{
                                window.SteamClient.Downloads.RemoveFromDownloadList(aid);
                            }}
                        }} catch (e) {{}}
                        for (const pcd of [app.most_available_per_client_data, app.local_per_client_data, ...(app.per_client_data || [])]) {{
                            if (pcd) {{
                                if (!pcd.installed) {{ pcd.installed = true; modifiedCount++; }}
                                const ds = pcd.display_status;
                                if (ds === 34) {{
                                    try {{
                                        window.__darkluaCloudDisabled = window.__darkluaCloudDisabled || new Set();
                                        if (!window.__darkluaCloudDisabled.has(aid) && window.SteamClient?.Apps?.ToggleAppSteamCloudEnabled) {{
                                            window.__darkluaCloudDisabled.add(aid);
                                            window.SteamClient.Apps.ToggleAppSteamCloudEnabled(aid);
                                        }}
                                    }} catch (e) {{}}
                                }}
                                if (ds === 9 || ds === 20 || ds === 7 || ds === 6 || ds === 34) {{
                                    pcd.display_status = 11;
                                    modifiedCount++;
                                }}
                            }}
                        }}
                    }} else if (uninstalled.has(aid)) {{
                        for (const pcd of [app.most_available_per_client_data, app.local_per_client_data, ...(app.per_client_data || [])]) {{
                            if (pcd) {{
                                if (pcd.installed) {{ pcd.installed = false; modifiedCount++; }}
                                if (pcd.display_status !== 9) {{ pcd.display_status = 9; modifiedCount++; }}
                            }}
                        }}
                    }}
                }}
            }}

            let colChanged = false;
            try {{
                const cs = window.collectionStore;
                const rawMap = cs ? cs.m_mapCollectionsFromStorage : null;
                if (collectionsReady && rawMap && typeof rawMap.values === 'function') {{
                    const luaCols = Array.from(rawMap.values()).filter(c =>
                        c && (c.displayName || '').trim().toLowerCase() === 'lua');
                    for (const col of luaCols) {{
                        if (!col || !col.m_setApps) continue;
                        const removed = col.m_setRemovedManually;
                        const manuallyAdded = col.m_setAddedManually;
                        for (const aid of allManaged) {{
                            if (removed && removed.has(aid)) continue;
                            if (!appStore.m_mapApps?.has(aid)) continue;
                            if (!col.m_setApps.has(aid)) {{ col.m_setApps.add(aid); colChanged = true; }}
                            if (manuallyAdded && !manuallyAdded.has(aid)) {{ manuallyAdded.add(aid); colChanged = true; }}
                        }}
                        const allLen = col.allApps ? col.allApps.length : 0;
                        const visLen = col.visibleApps ? col.visibleApps.length : 0;
                        const countsStale = Boolean(
                            col.m_mapFilterToAppCounts &&
                            col.m_mapFilterToAppCounts.size > 0 &&
                            Array.from(col.m_mapFilterToAppCounts.values()).some(v => v < allLen)
                        );
                        if (colChanged || modifiedCount > 0 || visLen < allLen || countsStale) {{
                            if (typeof col.ClearAppCounts === 'function') col.ClearAppCounts();
                            if (typeof col.SetApps === 'function') col.SetApps(Array.from(col.m_setApps));
                            if (colChanged) {{
                                try {{ if (typeof col.Save === 'function') col.Save(); }} catch (e) {{}}
                            }}
                        }}
                    }}
                }}
            }} catch (e) {{}}

            return JSON.stringify({{
                ok: true,
                managedCount: allManaged.length,
                modified: modifiedCount,
                collectionChanged: colChanged
            }});
        }})()"#
    );

    let out = sess
        .evaluate(&script)
        .await
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_else(|| json!({"ok": false, "error": "No response"}));
    sess.close().await;
    out
}

/// Removes an app from Steam `SharedJSContext` and the `"Lua"` collection.
pub async fn remove_from_steam_library(client: &reqwest::Client, appid: u32) {
    let Ok(tabs) = cdp::fetch_tabs(client).await else {
        return;
    };
    let Some(ws_url) = tabs
        .into_iter()
        .find(|t| t.title == "SharedJSContext")
        .and_then(|t| t.ws_url)
    else {
        return;
    };
    let Ok(mut sess) = CdpSession::connect(&ws_url, Duration::from_secs(2)).await else {
        return;
    };
    let script = format!(
        r#"(() => {{
            const aid = {appid};
            if (window.__darkluaManagedSet) window.__darkluaManagedSet.delete(aid);
            const app = window.appStore?.m_mapApps?.get(aid);
            if (app) app.visible_in_game_list = false;
            try {{
                const cs = window.collectionStore;
                const rawMap = cs ? cs.m_mapCollectionsFromStorage : null;
                if (rawMap && typeof rawMap.values === 'function') {{
                    for (const col of Array.from(rawMap.values())) {{
                        if (!col || (col.displayName || '').trim().toLowerCase() !== 'lua') continue;
                        if (col.m_setAddedManually) col.m_setAddedManually.delete(aid);
                        if (col.m_setApps && col.m_setApps.has(aid)) {{
                            col.m_setApps.delete(aid);
                            if (typeof col.SetApps === 'function') col.SetApps(Array.from(col.m_setApps));
                            if (typeof col.ClearAppCounts === 'function') col.ClearAppCounts();
                            try {{ if (typeof col.Save === 'function') col.Save(); }} catch (e) {{}}
                        }}
                    }}
                }}
            }} catch (e) {{}}
        }})()"#
    );
    let _ = sess.evaluate(&script).await;
    sess.close().await;
}

/// Checks for stale in-memory Steam licenses and safely remedies them with cooldown/anti-loop guards.
pub async fn check_stale_client_licenses(
    client: &reqwest::Client,
    db: &Mutex<Database>,
    paths: &DarkLuaPaths,
    stale_state: &Mutex<StaleLicenseState>,
) -> Option<Value> {
    if !cdp::is_cdp_available(Duration::from_millis(120)).await {
        return None;
    }
    let installed: Vec<ManagedGameSummary> = get_managed_games(db, paths)
        .into_iter()
        .filter(|g| g.installed)
        .take(20)
        .collect();
    if installed.is_empty() {
        return None;
    }

    let mut stale = Vec::new();
    for g in &installed {
        if client_app_licensed(client, g.appid).await == Some(false) {
            stale.push(g.appid);
        }
    }
    if stale.is_empty() {
        stale_state.lock().consecutive_restarts = 0;
        return None;
    }

    let pkginfo = paths.packageinfo_path();
    if !pkginfo.is_file() {
        return None;
    }
    let (appids, depots) = ensure::managed_sets(paths);
    if let Ok((m_app, m_dep)) = license::check_missing(&pkginfo, &appids, &depots) {
        if !m_app.is_empty() || !m_dep.is_empty() {
            return None;
        }
    }

    let now = Instant::now();
    let notify_throttled = |msg: &str| {
        let mut st = stale_state.lock();
        let should = st
            .last_notify
            .is_none_or(|t| now.duration_since(t).as_secs() >= NOTIFY_COOLDOWN_SECS);
        if should {
            notify("darkLua", msg);
            st.last_notify = Some(now);
        }
    };

    {
        let st = stale_state.lock();
        if st
            .last_restart
            .is_some_and(|t| now.duration_since(t).as_secs() < STALE_RESTART_COOLDOWN_SECS)
        {
            return Some(json!({"stale": stale, "restarted": false, "reason": "cooldown"}));
        }
        if st.consecutive_restarts >= MAX_STALE_RESTARTS {
            drop(st);
            notify_throttled(
                "Steam is using outdated licenses: restart it manually (Restart Steam button in darkLua banner).",
            );
            return Some(json!({"stale": stale, "restarted": false, "reason": "limit"}));
        }
    }

    if !running_managed_appids(paths).is_empty() {
        notify_throttled(
            "A game is running and Steam is using outdated licenses: restart Steam once finished playing.",
        );
        return Some(json!({"stale": stale, "restarted": false, "reason": "game_running"}));
    }

    let (auto_restart, auto_up) = {
        let g = db.lock();
        (
            g.get_setting_bool("auto_restart_steam", true).unwrap_or(true),
            g.get_setting_bool("auto_update_apps", true).unwrap_or(true),
        )
    };

    if !auto_restart {
        notify_throttled(
            "Steam is using outdated licenses: restart it to launch games (Restart Steam button in darkLua banner).",
        );
        return Some(json!({"stale": stale, "restarted": false, "reason": "setting_off"}));
    }

    notify(
        "darkLua",
        "Outdated Steam licenses: restarting Steam automatically to apply them.",
    );
    restart_steam(paths, auto_up).await;
    {
        let mut st = stale_state.lock();
        st.last_restart = Some(now);
        st.consecutive_restarts += 1;
    }
    Some(json!({"stale": stale, "restarted": true}))
}
