//! Game installation, `.lua` import, depot selection, appmanifest (`.acf`) management,
//! and streaming integrity verification.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use tokio::sync::Semaphore;

use crate::engine::adler::steam_adler32;
use crate::engine::appinfo::{self, AppDepotInfo};
use crate::engine::depotkeys;
use crate::engine::fetch::{self, ProgressCallback, DEFAULT_CDN_BASES};
use crate::engine::keyvalues::{escape_kv_str, KeyValues};
use crate::engine::lua::{merge_lua, parse_lua};
use crate::engine::manifest::{
    parse_manifest_file, valid_manifest_name, DepotManifest, FLAG_DIRECTORY,
};
use crate::engine::sources::comment_out_manifest_pins;
use crate::util::atomic::atomic_write;
use crate::util::paths::{normalize_relative_path, safe_join_relative, DarkLuaPaths};


#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error("Lua file is for another app, not {0}")]
    LuaAppMismatch(u32),
    #[error("missing {0}.lua in stplug-in: import the lua first")]
    MissingLua(u32),
    #[error("no Windows depot with key for app {0}")]
    NoDepots(u32),
    #[error("no staged manifest found for depot {0}")]
    MissingManifest(u32),
    #[error("appmanifest_{0}.acf missing (and no appinfo available): click Install in Steam")]
    MissingAppManifest(u32),
    #[error("appmanifest missing installdir or unrecognized layout: {0}")]
    InvalidAppManifest(String),
    #[error("path error: {0}")]
    Path(#[from] crate::util::paths::PathError),
    #[error("manifest error: {0}")]
    Manifest(#[from] crate::engine::manifest::ManifestError),
    #[error("depot key error: {0}")]
    DepotKey(#[from] crate::engine::depotkeys::DepotKeyError),
    #[error("fetch error: {0}")]
    Fetch(#[from] crate::engine::fetch::FetchError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct InstalledState {
    pub appid: u32,
    pub buildid: u32,
    pub depots: HashMap<String, String>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UpdateCheckInfo {
    pub installed: BTreeMap<u32, String>,
    pub live: BTreeMap<u32, String>,
    pub available: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ImportReport {
    pub appid: u32,
    pub lua: String,
    pub manifests: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct FetchAppReport {
    pub app: u32,
    pub depots: Vec<u32>,
    pub out: String,
    pub bytes: u64,
    pub files: usize,
    pub manifest: String,
}

fn re_acf_depot() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#""(\d+)"\s*\{\s*"manifest"\s+"(\d+)"(?:\s*"size"\s+"(\d+)")?"#)
            .unwrap_or_else(|_| unreachable!("static regex"))
    })
}

fn re_loginuser() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#""(\d{17})"\s*\{\s*[^}]*?"[Tt]imestamp"\s+"(\d+)""#)
            .unwrap_or_else(|_| unreachable!("static regex"))
    })
}

fn re_acf_field(key: &str) -> Regex {
    Regex::new(&format!(r#"(?m)^(\s*"{}"\s+)"[^"]*""#, regex::escape(key)))
        .unwrap_or_else(|_| unreachable!("escaped key regex"))
}

fn unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

/// Validates and writes `<appid>.lua` (merging with any existing `<appid>.lua` so no
/// depot/DLC keys are lost when switching sources) and stages valid `<depot>_<gid>.manifest`
/// files into `SLSsteam/manifests`.
pub fn import_lua(
    appid: u32,
    lua_text: &str,
    manifests: &HashMap<String, Vec<u8>>,
    paths: &DarkLuaPaths,
) -> Result<ImportReport, InstallError> {
    let parsed = parse_lua(lua_text);
    if !parsed.bare.contains(&appid) && !parsed.keys.contains_key(&appid) {
        return Err(InstallError::LuaAppMismatch(appid));
    }

    let stplug = paths.stplug_in_dir();
    fs::create_dir_all(&stplug)?;
    let dst = stplug.join(format!("{appid}.lua"));

    let mut final_lua = lua_text.to_string();
    if let Ok(existing) = fs::read_to_string(&dst) {
        let ex_parsed = parse_lua(&existing);
        if ex_parsed.bare.contains(&appid) || ex_parsed.keys.contains_key(&appid) {
            final_lua = merge_lua(&final_lua, &existing);
        }
    }
    atomic_write(&dst, final_lua.as_bytes())?;

    let store = paths.manifest_store_dir();
    fs::create_dir_all(&store)?;
    let mut staged = Vec::new();
    for (name, blob) in manifests {
        let normalized = name.replace('\\', "/");
        let base = normalized.rsplit('/').next().unwrap_or(&normalized);
        if !valid_manifest_name(base) {
            continue;
        }
        atomic_write(store.join(base), blob)?;
        staged.push(base.to_string());
    }
    staged.sort();

    Ok(ImportReport {
        appid,
        lua: dst.to_string_lossy().into_owned(),
        manifests: staged,
    })
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct KeyStatus {
    pub depots: Vec<u32>,
    pub present_keys: Vec<u32>,
    pub missing_keys: Vec<u32>,
    pub ready: bool,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct AppAnalysis {
    pub depots: Vec<u32>,
    pub present_keys: Vec<u32>,
    pub missing_keys: Vec<u32>,
}

fn oslist_has_windows(raw: &str) -> bool {
    raw.split(',')
        .map(str::trim)
        .any(|p| matches!(p, "windows" | "win32" | "win64" | "win"))
}

fn is_windows_oslist(oslist: Option<&str>) -> bool {
    let raw = oslist.unwrap_or("").trim().to_ascii_lowercase();
    if raw.is_empty() {
        return true;
    }
    oslist_has_windows(&raw)
}

/// Resolves a depot's effective OS string: uses the depot's own `config/oslist`
/// when present, otherwise inherits the app-level `common/oslist` from `appinfo.vdf`.
/// This accurately classifies Windows-only games (e.g. `common/oslist = "windows"`)
/// whose single main depot omits `config/oslist`.
fn effective_depot_oslist<'a>(
    depot_os: Option<&'a str>,
    app_oslist: Option<&'a str>,
) -> Option<&'a str> {
    depot_os
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| app_oslist.map(str::trim).filter(|s| !s.is_empty()))
}

/// Returns whether a depot is published on Steam's `public` branch.
/// Depots with `gid == None` (empty, private-branch, or legacy unused depots) are
/// never downloaded by Steam on the public branch. If an entire app record has no
/// `gid` entries anywhere (e.g. minimal/synthetic appinfo), treat all as published.
fn depot_is_public(depot: &AppDepotInfo, app_has_any_public_gid: bool) -> bool {
    if !app_has_any_public_gid {
        return true;
    }
    depot.gid.as_deref().is_some_and(|g| !g.trim().is_empty())
}

/// Filters non-shared, public-branch content depots belonging to the base game
/// (skipping optional non-English voice/language packs when base or English depots exist,
/// and skipping unowned DLC depots) to prevent false "missing key" warnings.
fn filter_required_depots(
    appid: u32,
    depots: &[AppDepotInfo],
    app_oslist: Option<&str>,
) -> Vec<u32> {
    let app_has_any_gid = depots
        .iter()
        .any(|d| d.id != appid && !d.shared && d.gid.as_deref().is_some_and(|g| !g.trim().is_empty()));

    let mut matching: Vec<&AppDepotInfo> = depots
        .iter()
        .filter(|d| {
            if d.id == appid || d.shared || !depot_is_public(d, app_has_any_gid) {
                return false;
            }
            if d.dlcappid.is_some_and(|dlc| dlc != appid) {
                return false;
            }
            is_windows_oslist(effective_depot_oslist(d.oslist.as_deref(), app_oslist))
        })
        .collect();

    if matching.is_empty() {
        return Vec::new();
    }

    // If the platform has language-neutral or English depots alongside optional extra language
    // depots (e.g. Japanese/Korean/Chinese/French VO depots), only require language-neutral
    // and English depots so missing an unused language pack doesn't trigger a false warning.
    let has_base_or_english = matching.iter().any(|d| {
        let lang = d
            .language
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        lang.is_empty() || lang == "english"
    });
    if has_base_or_english {
        matching.retain(|d| {
            let lang = d
                .language
                .as_deref()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            lang.is_empty() || lang == "english"
        });
    }

    let mut out: Vec<u32> = matching.into_iter().map(|d| d.id).collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Returns non-shared, public-branch Windows content depot IDs for `appid` from `appinfo.vdf`.
pub fn required_depots(paths: &DarkLuaPaths, appid: u32) -> Vec<u32> {
    let Ok(reader) = appinfo::open_cached(paths.appinfo_path()) else {
        return Vec::new();
    };
    let app_oslist = reader.get_config(appid).and_then(|c| c.oslist);
    let Ok(depots) = reader.get_depots(appid) else {
        return Vec::new();
    };
    filter_required_depots(appid, &depots, app_oslist.as_deref())
}

/// Analyzes an app's required depots and whether each has a decryption key available in
/// `extra_keys`, `stplug-in/<appid>.lua`, the key cache, or Steam's `config.vdf`.
pub fn analyze_app(
    paths: &DarkLuaPaths,
    appid: u32,
    extra_keys: Option<&HashMap<u32, String>>,
) -> AppAnalysis {
    let mut app_oslist: Option<String> = None;
    let mut all_depots: Vec<AppDepotInfo> = Vec::new();

    if let Ok(reader) = appinfo::open_cached(paths.appinfo_path()) {
        app_oslist = reader.get_config(appid).and_then(|c| c.oslist);
        if let Ok(depots) = reader.get_depots(appid) {
            all_depots = depots;
        }
    }

    let depots = filter_required_depots(appid, &all_depots, app_oslist.as_deref());

    let mut available: HashSet<u32> = HashSet::new();
    if let Some(extra) = extra_keys {
        available.extend(extra.keys().copied());
    }
    let lua_path = paths.stplug_in_dir().join(format!("{appid}.lua"));
    if let Ok(txt) = fs::read_to_string(&lua_path) {
        let parsed = parse_lua(&txt);
        available.extend(parsed.keys.keys().copied());
    }
    available.extend(depotkeys::read_config_vdf_keys(paths.config_vdf_path()).keys().copied());
    let cache_dir = paths.key_cache_dir();
    for &dep in &depots {
        if depotkeys::load_key(&cache_dir, dep).is_ok() {
            available.insert(dep);
        }
    }

    let (present_keys, missing_keys): (Vec<u32>, Vec<u32>) =
        depots.iter().copied().partition(|d| available.contains(d));

    AppAnalysis {
        depots,
        present_keys,
        missing_keys,
    }
}

/// Checks whether all required depots for `appid` have a decryption key.
/// Prevents silent "Content Still Encrypted" (`Missing decryption key`) failures in Steam.
pub fn check_keys(
    paths: &DarkLuaPaths,
    appid: u32,
    extra_keys: Option<&HashMap<u32, String>>,
) -> KeyStatus {
    let a = analyze_app(paths, appid, extra_keys);
    KeyStatus {
        ready: a.missing_keys.is_empty(),
        depots: a.depots,
        present_keys: a.present_keys,
        missing_keys: a.missing_keys,
    }
}

/// Formats a clear diagnostic warning when decryption keys are missing.
pub fn format_missing_keys_warning(appid: u32, missing: &[u32]) -> Option<String> {
    if missing.is_empty() {
        return None;
    }
    let ids = missing
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "Missing decryption key(s) for app {appid} (depot {ids}): the source did not provide keys for these depots. Steam will show 'content still encrypted' until the keys are added - try another source or add a Hubcap/Morrenus API key in Settings."
    ))
}

/// Selects Windows content depots that have decryption keys.
/// Returns `(wanted_depots, skipped_reasons)`.
pub fn select_depots(
    appid: u32,
    keyed: &HashSet<u32>,
    appinfo_depots: &[AppDepotInfo],
) -> (Vec<u32>, BTreeMap<u32, String>) {
    let by_id: HashMap<u32, &AppDepotInfo> = appinfo_depots.iter().map(|d| (d.id, d)).collect();
    let mut sorted_keys: Vec<u32> = keyed.iter().copied().collect();
    sorted_keys.sort_unstable();

    let mut wanted = Vec::new();
    let mut skipped = BTreeMap::new();

    for dep in sorted_keys {
        if dep == appid {
            skipped.insert(dep, "app ticket key, not content depot".into());
            continue;
        }
        let Some(meta) = by_id.get(&dep) else {
            skipped.insert(dep, "not found in appinfo".into());
            continue;
        };
        if meta.shared {
            skipped.insert(dep, "shared redistributable (handled by Steam)".into());
            continue;
        }
        let os_opt = meta.oslist.as_deref();
        if !is_windows_oslist(os_opt) {
            skipped.insert(
                dep,
                format!("oslist={}, not Windows", os_opt.unwrap_or("unknown")),
            );
            continue;
        }
        wanted.push(dep);
    }

    (wanted, skipped)
}

/// Resolves the best staged manifest file for `depot`:
/// 1. `preferred_gid` if staged
/// 2. `.preferred_<depot>` pin file if present and staged
/// 3. Highest `(creation_time, mtime)` across `store_dir` and `depotcache_dir`.
pub fn resolve_manifest(
    store_dir: &Path,
    depotcache_dir: &Path,
    depot: u32,
    preferred_gid: Option<&str>,
) -> Result<PathBuf, InstallError> {
    if let Some(gid) = preferred_gid.map(str::trim) {
        if !gid.is_empty() && gid.bytes().all(|b| b.is_ascii_digit()) {
            let fname = format!("{depot}_{gid}.manifest");
            for dir in [store_dir, depotcache_dir] {
                let cand = dir.join(&fname);
                if cand.is_file() {
                    return Ok(cand);
                }
            }
        }
    }

    let pref_file = store_dir.join(format!(".preferred_{depot}"));
    if let Ok(raw) = fs::read_to_string(&pref_file) {
        let gid = raw.trim();
        if !gid.is_empty() && gid.bytes().all(|b| b.is_ascii_digit()) {
            let fname = format!("{depot}_{gid}.manifest");
            for dir in [store_dir, depotcache_dir] {
                let cand = dir.join(&fname);
                if cand.is_file() {
                    return Ok(cand);
                }
            }
        }
    }

    let prefix = format!("{depot}_");
    let mut best: Option<(u32, SystemTime, PathBuf)> = None;

    for dir in [store_dir, depotcache_dir] {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with(&prefix) || !valid_manifest_name(name_str) {
                continue;
            }
            let p = entry.path();
            let Ok(mtime) = fs::metadata(&p).and_then(|m| m.modified()) else {
                continue;
            };
            let ct = parse_manifest_file(&p)
                .ok()
                .and_then(|m| m.creation_time)
                .unwrap_or(0);
            let better = match &best {
                None => true,
                Some((best_ct, best_mt, _)) => (ct, mtime) > (*best_ct, *best_mt),
            };
            if better {
                best = Some((ct, mtime, p));
            }
        }
    }

    best.map(|(_, _, p)| p)
        .ok_or(InstallError::MissingManifest(depot))
}

pub fn installed_gids(acf_text: &str) -> BTreeMap<u32, String> {
    let mut out = BTreeMap::new();
    for cap in re_acf_depot().captures_iter(acf_text) {
        if let (Some(d), Some(g)) = (cap.get(1), cap.get(2)) {
            if let Ok(dep) = d.as_str().parse::<u32>() {
                out.insert(dep, g.as_str().to_string());
            }
        }
    }
    out
}

pub fn read_installed_state(store_dir: &Path, appid: u32) -> Option<InstalledState> {
    let p = store_dir.join(format!(".installed_{appid}.json"));
    let raw = fs::read_to_string(p).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn write_installed_state(
    store_dir: &Path,
    appid: u32,
    buildid: u32,
    depot_gids: &BTreeMap<u32, String>,
) -> Result<PathBuf, std::io::Error> {
    fs::create_dir_all(store_dir)?;
    let p = store_dir.join(format!(".installed_{appid}.json"));
    let payload = InstalledState {
        appid,
        buildid,
        depots: depot_gids
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
        updated_at: unix_secs(),
    };
    let bytes = serde_json::to_vec_pretty(&payload).map_err(std::io::Error::other)?;
    atomic_write(&p, &bytes)?;
    Ok(p)
}

/// Compares installed manifests (from `.installed_<appid>.json` + `.acf`) against live `appinfo` GIDs.
pub fn update_check(
    acf_text: &str,
    appinfo_depots: &[AppDepotInfo],
    store_dir: Option<&Path>,
    appid: Option<u32>,
) -> UpdateCheckInfo {
    let mut installed = installed_gids(acf_text);
    if let (Some(sd), Some(aid)) = (store_dir, appid) {
        if let Some(st) = read_installed_state(sd, aid) {
            for (k, v) in st.depots {
                if let Ok(dep) = k.parse::<u32>() {
                    installed.insert(dep, v);
                }
            }
        }
    }

    let mut live = BTreeMap::new();
    for d in appinfo_depots {
        if let Some(ref gid) = d.gid {
            if !gid.is_empty() {
                live.insert(d.id, gid.clone());
            }
        }
    }

    let available = installed
        .iter()
        .any(|(dep, gid)| live.get(dep).is_some_and(|lg| lg != gid));

    UpdateCheckInfo {
        installed,
        live,
        available,
    }
}

/// A Steam account known to this PC (from `loginusers.vdf`).
#[derive(Debug, Clone)]
pub struct SteamAccount {
    pub id: String,
    pub account_name: String,
    pub persona_name: String,
    pub timestamp: i64,
}

/// Lists every account in `loginusers.vdf`, most recently signed-in first.
pub fn list_accounts(loginusers_path: &Path) -> Vec<SteamAccount> {
    let Ok(txt) = fs::read_to_string(loginusers_path) else {
        return Vec::new();
    };
    let Ok(kv) = KeyValues::parse(&txt) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (root_key, root) in &kv.root {
        if !root_key.eq_ignore_ascii_case("users") {
            continue;
        }
        for (id, user) in root.as_section().unwrap_or(&[]) {
            if id.len() != 17 || !id.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            out.push(SteamAccount {
                id: id.clone(),
                account_name: user.get_str("AccountName").unwrap_or("").to_string(),
                persona_name: user.get_str("PersonaName").unwrap_or("").to_string(),
                timestamp: user.get_str("timestamp").and_then(|t| t.parse().ok()).unwrap_or(0),
            });
        }
    }
    out.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    out
}

/// Accounts the user marked "never use" (`blocked_accounts.txt`, one SteamID64 per line).
pub fn blocked_accounts(paths: &DarkLuaPaths) -> Vec<String> {
    fs::read_to_string(paths.support_dir().join("blocked_accounts.txt"))
        .map(|t| t.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default()
}

pub fn set_account_blocked(paths: &DarkLuaPaths, id: &str, blocked: bool) -> std::io::Result<()> {
    let mut list = blocked_accounts(paths);
    list.retain(|x| x != id);
    if blocked {
        list.push(id.to_string());
    }
    fs::create_dir_all(paths.support_dir())?;
    fs::write(paths.support_dir().join("blocked_accounts.txt"), list.join("
"))
}

/// The account chosen in the app, if it still exists and is not blocked.
pub fn chosen_account(paths: &DarkLuaPaths) -> Option<String> {
    let id = fs::read_to_string(paths.support_dir().join("owner_account.txt")).ok()?;
    let id = id.trim().to_string();
    let blocked = blocked_accounts(paths);
    list_accounts(&paths.loginusers_path())
        .iter()
        .any(|a| a.id == id && !blocked.contains(&a.id))
        .then_some(id)
}

/// The account games are stamped with: the chosen one, else the most recent sign-in that is not
/// blocked. Returns `"0"` when every account is blocked.
pub fn owner_account(paths: &DarkLuaPaths) -> String {
    if let Some(id) = chosen_account(paths) {
        return id;
    }
    let blocked = blocked_accounts(paths);
    list_accounts(&paths.loginusers_path())
        .into_iter()
        .find(|a| !blocked.contains(&a.id))
        .map(|a| a.id)
        .unwrap_or_else(|| "0".into())
}

/// Reads the most recently active SteamID64 from `loginusers.vdf`, or `"0"`.
pub fn last_owner(loginusers_path: &Path) -> String {
    let Ok(txt) = fs::read_to_string(loginusers_path) else {
        return "0".into();
    };
    let mut best_id = "0".to_string();
    let mut best_ts: i64 = -1;
    for cap in re_loginuser().captures_iter(&txt) {
        if let (Some(id), Some(ts_m)) = (cap.get(1), cap.get(2)) {
            if let Ok(ts) = ts_m.as_str().parse::<i64>() {
                if ts > best_ts {
                    best_ts = ts;
                    best_id = id.as_str().to_string();
                }
            }
        }
    }
    best_id
}

fn parse_acf_appstate(content: &str) -> Option<(u32, u64, Option<String>, Option<u32>)> {
    let kv = KeyValues::parse(content).ok()?;
    let (_, root) = kv
        .root
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("AppState"))?;
    let flags = root
        .get_str("StateFlags")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let size = root
        .get_str("SizeOnDisk")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let installdir = root.get_str("installdir").map(String::from);
    let buildid = root
        .get_str("buildid")
        .and_then(|s| s.parse::<u32>().ok());
    Some((flags, size, installdir, buildid))
}

/// Returns the `installdir` recorded in an app's appmanifest, if any.
pub fn manifest_installdir(steamapps: &std::path::Path, appid: u32) -> Option<String> {
    let content = std::fs::read_to_string(steamapps.join(format!("appmanifest_{appid}.acf"))).ok()?;
    parse_acf_appstate(&content)?.2
}

/// Checks if an app is installed on disk (validating `installdir` against path traversal).
pub fn is_game_installed<P: AsRef<Path>>(steamapps_dir: P, appid: u32) -> bool {
    let dir = steamapps_dir.as_ref();
    let acf_path = dir.join(format!("appmanifest_{appid}.acf"));
    let Ok(content) = fs::read_to_string(&acf_path) else {
        return false;
    };
    let Some((flags, size, installdir, _)) = parse_acf_appstate(&content) else {
        return false;
    };
    if (flags & 4) != 0 || size > 0 {
        if let Some(inst) = installdir {
            let Ok(g_dir) = safe_join_relative(&dir.join("common"), &inst) else {
                return false;
            };
            return g_dir.is_dir()
                && fs::read_dir(&g_dir)
                    .map(|mut it| it.next().is_some())
                    .unwrap_or(false);
        }
        return (flags & 4) != 0;
    }
    false
}

/// Creates a minimal `appmanifest_<appid>.acf` atomically if not present, escaping KV strings.
pub fn create_appmanifest<P: AsRef<Path>>(
    steamapps_dir: P,
    appid: u32,
    name: &str,
    installdir: &str,
    buildid: u32,
    owner: &str,
) -> Result<PathBuf, InstallError> {
    // Validate installdir cannot escape steamapps/common
    normalize_relative_path(installdir)?;

    let acf_path = steamapps_dir
        .as_ref()
        .join(format!("appmanifest_{appid}.acf"));
    if acf_path.is_file() {
        return Ok(acf_path);
    }

    let esc_name = escape_kv_str(name);
    let esc_dir = escape_kv_str(installdir);
    let esc_owner = escape_kv_str(owner);

    let body = format!(
        "\"AppState\"\n{{\n\t\"appid\"\t\t\"{appid}\"\n\t\"Universe\"\t\t\"1\"\n\t\"name\"\t\t\"{esc_name}\"\n\t\"StateFlags\"\t\t\"2\"\n\t\"installdir\"\t\t\"{esc_dir}\"\n\t\"LastUpdated\"\t\t\"0\"\n\t\"LastPlayed\"\t\t\"0\"\n\t\"SizeOnDisk\"\t\t\"0\"\n\t\"StagingSize\"\t\t\"0\"\n\t\"buildid\"\t\t\"{buildid}\"\n\t\"LastOwner\"\t\t\"{esc_owner}\"\n\t\"DownloadType\"\t\t\"1\"\n\t\"UpdateResult\"\t\t\"0\"\n\t\"BytesToDownload\"\t\t\"0\"\n\t\"BytesDownloaded\"\t\t\"0\"\n\t\"BytesToStage\"\t\t\"0\"\n\t\"BytesStaged\"\t\t\"0\"\n\t\"TargetBuildID\"\t\t\"{buildid}\"\n\t\"AutoUpdateBehavior\"\t\t\"1\"\n\t\"AllowOtherDownloadsWhileRunning\"\t\t\"0\"\n\t\"ScheduledAutoUpdate\"\t\t\"0\"\n\t\"InstalledDepots\"\n\t{{\n\t}}\n\t\"UserConfig\"\n\t{{\n\t\t\"language\"\t\t\"english\"\n\t}}\n\t\"MountedConfig\"\n\t{{\n\t}}\n}}\n"
    );

    atomic_write(&acf_path, body.as_bytes())?;
    Ok(acf_path)
}

fn set_acf_kv(text: String, key: &str, value: &str) -> (String, bool) {
    let re = re_acf_field(key);
    let esc = escape_kv_str(value);
    if re.is_match(&text) {
        let replaced = re
            .replace(&text, format!("${{1}}\"{esc}\""))
            .into_owned();
        return (replaced, true);
    }
    if let Some(pos) = text.find("\"InstalledDepots\"") {
        let mut out = String::with_capacity(text.len() + key.len() + esc.len() + 16);
        out.push_str(&text[..pos]);
        out.push_str(&format!("\t\"{key}\"\t\t\"{esc}\"\n"));
        out.push_str(&text[pos..]);
        return (out, true);
    }
    (text, false)
}

/// Surgically updates `appmanifest_<appid>.acf` with `StateFlags = 4` (Fully Installed),
/// `SizeOnDisk`, `buildid`, and `InstalledDepots` using atomic write.
pub fn patch_appmanifest(
    acf_path: &Path,
    depot_info: &BTreeMap<u32, (String, u64)>,
    size_on_disk: u64,
    buildid: Option<u32>,
) -> Result<PathBuf, InstallError> {
    let mut txt = fs::read_to_string(acf_path)?;
    let (next_txt, ok) = set_acf_kv(txt, "StateFlags", "4");
    if !ok {
        return Err(InstallError::InvalidAppManifest(
            "appmanifest without StateFlags".into(),
        ));
    }
    txt = next_txt;

    let now_str = unix_secs().to_string();
    let size_str = size_on_disk.to_string();
    for (k, v) in [
        ("SizeOnDisk", size_str.as_str()),
        ("UpdateResult", "0"),
        ("LastUpdated", now_str.as_str()),
        ("BytesToDownload", "0"),
        ("BytesDownloaded", "0"),
        ("BytesToStage", "0"),
        ("BytesStaged", "0"),
        ("AutoUpdateBehavior", "1"),
        ("ScheduledAutoUpdate", "0"),
    ] {
        (txt, _) = set_acf_kv(txt, k, v);
    }
    if let Some(b) = buildid.filter(|&b| b > 0) {
        let b_str = b.to_string();
        (txt, _) = set_acf_kv(txt, "buildid", &b_str);
        (txt, _) = set_acf_kv(txt, "TargetBuildID", &b_str);
    }

    let mut lines: Vec<String> = txt.split('\n').map(String::from).collect();
    let mut start = None;
    let mut end = None;
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed == "\"InstalledDepots\"" {
            start = Some(i);
        } else if start.is_some() && trimmed == "\"UserConfig\"" {
            end = Some(i);
            break;
        }
    }

    let (Some(start_i), Some(end_i)) = (start, end) else {
        return Err(InstallError::InvalidAppManifest(
            "unrecognized appmanifest InstalledDepots/UserConfig layout".into(),
        ));
    };

    let mut block = vec!["\t\"InstalledDepots\"".to_string(), "\t{".to_string()];
    for (dep, (gid, dep_size)) in depot_info {
        block.push(format!("\t\t\"{dep}\""));
        block.push("\t\t{".into());
        block.push(format!("\t\t\t\"manifest\"\t\t\"{}\"", escape_kv_str(gid)));
        block.push(format!("\t\t\t\"size\"\t\t\"{dep_size}\""));
        block.push("\t\t}".into());
    }
    block.push("\t}".into());

    lines.splice(start_i..end_i, block);
    let final_txt = lines.join("\n");
    atomic_write(acf_path, final_txt.as_bytes())?;
    Ok(acf_path.to_path_buf())
}

/// Cleans up ghost/dummy appmanifest files (`StateFlags` 2 or 18 with `SizeOnDisk == 0`
/// and no files in `common/<installdir>`).
pub fn cleanup_broken_appmanifests<P: AsRef<Path>>(steamapps_dir: P) -> Vec<u32> {
    let mut cleaned = Vec::new();
    let dir = steamapps_dir.as_ref();
    let Ok(entries) = fs::read_dir(dir) else {
        return cleaned;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !file_name.starts_with("appmanifest_") || !file_name.ends_with(".acf") {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        let Some((flags, size, installdir, _)) = parse_acf_appstate(&content) else {
            continue;
        };
        if (flags == 2 || flags == 18) && size == 0 {
            let has_files = installdir
                .as_deref()
                .and_then(|inst| safe_join_relative(&dir.join("common"), inst).ok())
                .map(|common_dir| {
                    common_dir.is_dir()
                        && fs::read_dir(&common_dir)
                            .map(|mut it| it.next().is_some())
                            .unwrap_or(false)
                })
                .unwrap_or(false);
            if !has_files {
                let appid = file_name
                    .strip_prefix("appmanifest_")
                    .and_then(|s| s.strip_suffix(".acf"))
                    .and_then(|s| s.parse::<u32>().ok())
                    .unwrap_or(0);
                if fs::remove_file(&path).is_ok() {
                    cleaned.push(appid);
                }
            }
        }
    }
    cleaned
}

/// Reconciles appmanifests of managed games already installed on disk:
/// 1. When `auto_update_apps` is enabled, removes `.preferred_*` pins and comments out `setManifestid` in `.lua`.
/// 2. Unwraps any legacy `<bin>.real` wrappers from obsolete launcher helpers.
/// 3. Aligns `StateFlags != 4` or drifted PICS buildids back to `StateFlags = 4` while
///    saving the actual installed GIDs/buildid to `.installed_<appid>.json`.
pub fn reconcile_installed_appmanifests(paths: &DarkLuaPaths, auto_update_apps: bool) -> Vec<u32> {
    let steamapps_dir = paths.steamapps_dir();
    if !steamapps_dir.is_dir() {
        return Vec::new();
    }

    let stplug_dir = paths.stplug_in_dir();
    let store_dir = paths.manifest_store_dir();
    let depotcache_dir = paths.depotcache_dir();

    if auto_update_apps {
        if let Ok(entries) = fs::read_dir(&store_dir) {
            for e in entries.flatten() {
                if e.file_name().to_string_lossy().starts_with(".preferred_") {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        if let Ok(entries) = fs::read_dir(&stplug_dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) == Some("lua") {
                    if let Ok(orig) = fs::read_to_string(&p) {
                        let cleaned = comment_out_manifest_pins(&orig);
                        if cleaned != orig {
                            let _ = atomic_write(&p, cleaned.as_bytes());
                        }
                    }
                }
            }
        }
    }

    let appinfo_reader = appinfo::open_cached(paths.appinfo_path()).ok();
    let mut reconciled = Vec::new();

    let Ok(entries) = fs::read_dir(&steamapps_dir) else {
        return reconciled;
    };
    let mut acf_files: Vec<(u32, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let aid = name
                .strip_prefix("appmanifest_")?
                .strip_suffix(".acf")?
                .parse::<u32>()
                .ok()?;
            Some((aid, e.path()))
        })
        .collect();
    acf_files.sort_unstable_by_key(|(aid, _)| *aid);

    for (appid, acf_path) in acf_files {
        if !stplug_dir.join(format!("{appid}.lua")).is_file() {
            continue;
        }
        if !is_game_installed(&steamapps_dir, appid) {
            continue;
        }
        let Ok(txt) = fs::read_to_string(&acf_path) else {
            continue;
        };
        let Some((flags, size_on_disk, _installdir, cur_build_opt)) = parse_acf_appstate(&txt) else {
            continue;
        };

        let cur_build = cur_build_opt.unwrap_or(0);
        let cur_gids = installed_gids(&txt);
        let pub_build = appinfo_reader
            .as_ref()
            .and_then(|r| r.get_public_buildid(appid));
        let app_depots = appinfo_reader
            .as_ref()
            .and_then(|r| r.get_depots(appid).ok())
            .unwrap_or_default();

        let live_gids: HashMap<u32, String> = app_depots
            .into_iter()
            .filter_map(|d| d.gid.filter(|g| !g.is_empty()).map(|g| (d.id, g)))
            .collect();

        let mut needs_patch = flags != 4;
        if let Some(pb) = pub_build {
            if cur_build > 0 && pb != cur_build {
                needs_patch = true;
            }
        }
        for (dep, gid) in &cur_gids {
            if live_gids.get(dep).is_some_and(|lg| lg != gid) {
                needs_patch = true;
            }
        }

        if !needs_patch {
            continue;
        }

        let existing_state = read_installed_state(&store_dir, appid);
        let acf_manifests_local = !cur_gids.is_empty()
            && cur_gids.iter().all(|(dep, gid)| {
                let fname = format!("{dep}_{gid}.manifest");
                store_dir.join(&fname).is_file() || depotcache_dir.join(&fname).is_file()
            });

        if acf_manifests_local || existing_state.is_none() {
            let _ = write_installed_state(&store_dir, appid, cur_build, &cur_gids);
        }

        let mut depot_sizes: HashMap<u32, u64> = HashMap::new();
        for cap in re_acf_depot().captures_iter(&txt) {
            if let Some(dep) = cap.get(1).and_then(|m| m.as_str().parse::<u32>().ok()) {
                let sz = cap
                    .get(3)
                    .and_then(|m| m.as_str().parse::<u64>().ok())
                    .unwrap_or(0);
                depot_sizes.insert(dep, sz);
            }
        }

        let mut new_depot_info = BTreeMap::new();
        for (dep, old_gid) in &cur_gids {
            let target_gid = live_gids
                .get(dep)
                .cloned()
                .unwrap_or_else(|| old_gid.clone());
            let dep_sz = depot_sizes.get(dep).copied().unwrap_or(size_on_disk);
            new_depot_info.insert(*dep, (target_gid, dep_sz));
        }

        if patch_appmanifest(&acf_path, &new_depot_info, size_on_disk, pub_build.or(Some(cur_build))).is_ok() {
            reconciled.push(appid);
        }
    }

    reconciled
}

/// Full async in-place download / delta update pipeline for an app (Windows depots).
#[allow(clippy::too_many_arguments)]
pub async fn fetch_app(
    client: &reqwest::Client,
    appid: u32,
    paths: &DarkLuaPaths,
    workers: usize,
    dry_run: bool,
    cancel: Option<Arc<AtomicBool>>,
    progress: Option<ProgressCallback>,
    total_bytes_hook: Option<Arc<dyn Fn(u64) + Send + Sync>>,
) -> Result<FetchAppReport, InstallError> {
    let stplug_dir = paths.stplug_in_dir();
    let cache_dir = paths.key_cache_dir();
    let store_dir = paths.manifest_store_dir();
    let steamapps_dir = paths.steamapps_dir_for(appid);
    let depotcache_dir = paths.depotcache_dir();

    let lua_path = stplug_dir.join(format!("{appid}.lua"));
    let lua_txt = fs::read_to_string(&lua_path).map_err(|_| InstallError::MissingLua(appid))?;
    let parsed_lua = parse_lua(&lua_txt);

    for (&depot, keyhex) in &parsed_lua.keys {
        depotkeys::write_cache(&cache_dir, appid, depot, keyhex)?;
    }

    let keyed: HashSet<u32> = parsed_lua.keys.keys().copied().collect();
    let ai_reader = appinfo::open_cached(paths.appinfo_path()).ok();

    let mut appinfo_depots: Vec<AppDepotInfo> = ai_reader
        .as_ref()
        .and_then(|r| r.get_depots(appid).ok())
        .unwrap_or_default();
    let mut seen_depots: HashSet<u32> = appinfo_depots.iter().map(|d| d.id).collect();
    if let Some(ref r) = ai_reader {
        for dlc_id in r.get_dlcs(appid) {
            if let Ok(dlc_deps) = r.get_depots(dlc_id) {
                for d in dlc_deps {
                    if seen_depots.insert(d.id) {
                        appinfo_depots.push(d);
                    }
                }
            }
        }
    }

    let (wanted, _skipped) = select_depots(appid, &keyed, &appinfo_depots);
    if wanted.is_empty() {
        return Err(InstallError::NoDepots(appid));
    }

    let acf_path = paths.appmanifest_path(appid);
    let acf_text = match fs::read_to_string(&acf_path) {
        Ok(txt) => txt,
        Err(_) => {
            let cfg = ai_reader
                .as_ref()
                .and_then(|r| r.get_config(appid))
                .ok_or(InstallError::MissingAppManifest(appid))?;
            let (Some(name), Some(installdir)) = (cfg.name, cfg.installdir) else {
                return Err(InstallError::MissingAppManifest(appid));
            };
            let owner = owner_account(paths);
            create_appmanifest(
                &steamapps_dir,
                appid,
                &name,
                &installdir,
                cfg.build_id.unwrap_or(0),
                &owner,
            )?;
            fs::read_to_string(&acf_path)?
        }
    };

    let (_, _, installdir_opt, _) = parse_acf_appstate(&acf_text)
        .ok_or_else(|| InstallError::InvalidAppManifest("unreadable AppState".into()))?;
    let installdir = installdir_opt
        .ok_or_else(|| InstallError::InvalidAppManifest("missing installdir".into()))?;
    let out_dir = safe_join_relative(&steamapps_dir.join("common"), &installdir)?;
    fs::create_dir_all(&out_dir)?;

    let live_by_depot: HashMap<u32, String> = appinfo_depots
        .iter()
        .filter_map(|d| d.gid.clone().filter(|g| !g.is_empty()).map(|g| (d.id, g)))
        .collect();

    let mut parsed_manifests: Vec<(u32, DepotManifest, [u8; 32])> = Vec::new();
    let mut depot_info: BTreeMap<u32, (String, u64)> = BTreeMap::new();
    let mut grand_bytes = 0u64;

    for &depot in &wanted {
        let man_path = resolve_manifest(
            &store_dir,
            &depotcache_dir,
            depot,
            live_by_depot.get(&depot).map(String::as_str),
        )?;
        let info = parse_manifest_file(&man_path)?;
        let key = depotkeys::load_key(&cache_dir, depot)?;
        let total: u64 = info.files.iter().map(|f| f.size).sum();
        depot_info.insert(depot, (info.gid.to_string(), total));
        grand_bytes = grand_bytes.saturating_add(total);
        parsed_manifests.push((depot, info, key));
    }

    if let Some(ref hook) = total_bytes_hook {
        hook(grand_bytes);
    }

    if dry_run {
        let total_files = parsed_manifests.iter().map(|(_, m, _)| m.files.len()).sum();
        return Ok(FetchAppReport {
            app: appid,
            depots: wanted,
            out: out_dir.to_string_lossy().into_owned(),
            bytes: grand_bytes,
            files: total_files,
            manifest: acf_path.to_string_lossy().into_owned(),
        });
    }

    // Clean obsolete files removed between previous manifest and new manifest
    let mut old_gids = installed_gids(&acf_text);
    if let Some(prev) = read_installed_state(&store_dir, appid) {
        for (k, v) in prev.depots {
            if let Ok(d) = k.parse::<u32>() {
                old_gids.insert(d, v);
            }
        }
    }
    for (depot, new_info, _) in &parsed_manifests {
        if let Some(old_gid) = old_gids.get(depot) {
            if *old_gid != new_info.gid.to_string() {
                for cand_dir in [&store_dir, &depotcache_dir] {
                    let old_man = cand_dir.join(format!("{depot}_{old_gid}.manifest"));
                    if let Ok(old_info) = parse_manifest_file(&old_man) {
                        let new_rels: HashSet<PathBuf> = new_info
                            .files
                            .iter()
                            .filter(|e| (e.flags & FLAG_DIRECTORY) == 0)
                            .filter_map(|e| normalize_relative_path(&e.name).ok())
                            .collect();
                        for old_e in &old_info.files {
                            if (old_e.flags & FLAG_DIRECTORY) != 0 {
                                continue;
                            }
                            if let Ok(old_rel) = normalize_relative_path(&old_e.name) {
                                if !new_rels.contains(&old_rel) {
                                    let obsolete = out_dir.join(&old_rel);
                                    if let Ok(m) = fs::symlink_metadata(&obsolete) {
                                        if m.file_type().is_file() || m.file_type().is_symlink() {
                                            let _ = fs::remove_file(&obsolete);
                                        }
                                    }
                                }
                            }
                        }
                        break;
                    }
                }
            }
        }
    }

    let bases: Vec<String> = DEFAULT_CDN_BASES.iter().map(|s| (*s).to_string()).collect();
    let sem = Arc::new(Semaphore::new(workers.clamp(1, 32)));
    let mut nfiles = 0usize;

    for (depot, info, key) in &parsed_manifests {
        for entry in &info.files {
            fetch::download_file(
                client,
                *depot,
                entry,
                *key,
                &bases,
                &out_dir,
                Arc::clone(&sem),
                cancel.clone(),
                progress.clone(),
            )
            .await?;
            nfiles += 1;
        }
    }

    let pub_build = ai_reader
        .as_ref()
        .and_then(|r| r.get_public_buildid(appid));
    let installed_depot_gids: BTreeMap<u32, String> = depot_info
        .iter()
        .map(|(&d, (gid, _))| (d, gid.clone()))
        .collect();
    let all_live = installed_depot_gids
        .iter()
        .all(|(dep, gid)| live_by_depot.get(dep).is_none_or(|lg| lg == gid));
    let real_build = if all_live { pub_build.unwrap_or(0) } else { 0 };
    let _ = write_installed_state(&store_dir, appid, real_build, &installed_depot_gids);

    // Write live GIDs to Steam's appmanifest so Steam keeps StateFlags=4
    let mut acf_depot_info = BTreeMap::new();
    for (&dep, (gid, sz)) in &depot_info {
        let target_gid = live_by_depot.get(&dep).cloned().unwrap_or_else(|| gid.clone());
        acf_depot_info.insert(dep, (target_gid, *sz));
    }
    patch_appmanifest(&acf_path, &acf_depot_info, grand_bytes, pub_build)?;

    Ok(FetchAppReport {
        app: appid,
        depots: wanted,
        out: out_dir.to_string_lossy().into_owned(),
        bytes: grand_bytes,
        files: nfiles,
        manifest: acf_path.to_string_lossy().into_owned(),
    })
}

/// Streaming chunk-by-chunk Adler-32 integrity verifier for an installed app.
/// Returns the list of missing or mismatched relative file paths.
pub fn verify_app(appid: u32, paths: &DarkLuaPaths) -> Result<Vec<String>, InstallError> {
    let steamapps_dir = paths.steamapps_dir_for(appid);
    let store_dir = paths.manifest_store_dir();
    let depotcache_dir = paths.depotcache_dir();

    let acf_path = paths.appmanifest_path(appid);
    let acf_text =
        fs::read_to_string(&acf_path).map_err(|_| InstallError::MissingAppManifest(appid))?;
    let (_, _, installdir_opt, _) = parse_acf_appstate(&acf_text)
        .ok_or_else(|| InstallError::InvalidAppManifest("unreadable AppState".into()))?;
    let installdir = installdir_opt
        .ok_or_else(|| InstallError::InvalidAppManifest("missing installdir".into()))?;
    let out_dir = safe_join_relative(&steamapps_dir.join("common"), &installdir)?;

    let state = read_installed_state(&store_dir, appid);
    let mut bad = Vec::new();
    let mut scratch = Vec::new();

    for (depot, gid) in installed_gids(&acf_text) {
        let mut cand = store_dir.join(format!("{depot}_{gid}.manifest"));
        if !cand.is_file() {
            cand = depotcache_dir.join(format!("{depot}_{gid}.manifest"));
        }
        if !cand.is_file() {
            if let Some(ref st) = state {
                if let Some(real_gid) = st.depots.get(&depot.to_string()) {
                    let alt1 = store_dir.join(format!("{depot}_{real_gid}.manifest"));
                    let alt2 = depotcache_dir.join(format!("{depot}_{real_gid}.manifest"));
                    if alt1.is_file() {
                        cand = alt1;
                    } else if alt2.is_file() {
                        cand = alt2;
                    }
                }
            }
        }
        let info = parse_manifest_file(&cand)?;
        for entry in &info.files {
            if (entry.flags & FLAG_DIRECTORY) != 0 {
                continue;
            }
            let Ok(rel_path) = normalize_relative_path(&entry.name) else {
                bad.push(entry.name.clone());
                continue;
            };
            let rel_str = rel_path.to_string_lossy().replace('\\', "/");
            let p = out_dir.join(&rel_path);
            let real_cand = PathBuf::from(format!("{}.real", p.display()));
            let check_p = if real_cand.is_file() { real_cand } else { p };

            let Ok(meta) = fs::metadata(&check_p) else {
                bad.push(rel_str);
                continue;
            };
            if meta.len() != entry.size {
                bad.push(rel_str);
                continue;
            }
            let Ok(mut f) = File::open(&check_p) else {
                bad.push(rel_str);
                continue;
            };

            let mut file_ok = true;
            for chunk in &entry.chunks {
                let len = chunk.cb_original as usize;
                scratch.resize(len, 0);
                if f.seek(SeekFrom::Start(chunk.offset)).is_err()
                    || f.read_exact(&mut scratch).is_err()
                    || steam_adler32(&scratch) != chunk.crc
                {
                    file_ok = false;
                    break;
                }
            }
            if !file_ok {
                bad.push(rel_str);
            }
        }
    }

    Ok(bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_appmanifest_rejects_traversal_and_escapes_quotes() {
        let mut rnd = [0u8; 6];
        let _ = getrandom::getrandom(&mut rnd);
        let dir = std::env::temp_dir().join(format!("darklua_inst_{}", hex::encode(rnd)));
        fs::create_dir_all(&dir).unwrap();

        assert!(create_appmanifest(&dir, 400, "Portal", "../evil", 1, "0").is_err());

        let acf = create_appmanifest(&dir, 400, r#"Portal "2""#, "Portal 2", 123, "0").unwrap();
        let raw = fs::read_to_string(&acf).unwrap();
        let kv = KeyValues::parse(&raw).unwrap();
        assert_eq!(kv.root[0].1.get_str("name"), Some(r#"Portal "2""#));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn select_depots_filters_windows_and_skips_shared_and_other_os() {
        let keyed: HashSet<u32> = [400, 401, 402, 403, 404].into_iter().collect();
        let app_depots = vec![
            AppDepotInfo {
                id: 401,
                oslist: Some("windows".into()),
                gid: Some("1".into()),
                size: Some(100),
                shared: false,
                language: None,
                dlcappid: None,
            },
            AppDepotInfo {
                id: 402,
                oslist: Some("linux".into()),
                gid: Some("2".into()),
                size: Some(100),
                shared: false,
                language: None,
                dlcappid: None,
            },
            AppDepotInfo {
                id: 403,
                oslist: None,
                gid: Some("3".into()),
                size: Some(100),
                shared: true,
                language: None,
                dlcappid: None,
            },
            AppDepotInfo {
                id: 404,
                oslist: None,
                gid: Some("4".into()),
                size: Some(100),
                shared: false,
                language: None,
                dlcappid: None,
            },
        ];
        let (wanted, skipped) = select_depots(400, &keyed, &app_depots);
        assert_eq!(wanted, vec![401, 404]);
        assert!(skipped.contains_key(&400));
        assert!(skipped.contains_key(&402));
        assert!(skipped.contains_key(&403));
    }

    #[test]
    fn filter_required_depots_inherits_app_oslist_and_ignores_unpublished_gids() {
        // Case 1: Windows-only game (like Ori) with common/oslist="windows" and depot oslist=None
        let ori_depots = vec![
            AppDepotInfo {
                id: 228988,
                oslist: Some("windows".into()),
                gid: None,
                size: None,
                shared: true,
                language: None,
                dlcappid: None,
            },
            AppDepotInfo {
                id: 1057091,
                oslist: None,
                gid: Some("1069298212161557632".into()),
                size: Some(12_000_000_000),
                shared: false,
                language: None,
                dlcappid: None,
            },
        ];
        assert_eq!(
            filter_required_depots(1057090, &ori_depots, Some("windows")),
            vec![1057091]
        );

        // Case 2: multi-OS game with unpublished depots (gid=None) and optional language packs
        let omori_depots = vec![
            AppDepotInfo {
                id: 1150691,
                oslist: None,
                gid: None,
                size: None,
                shared: false,
                language: None,
                dlcappid: None,
            },
            AppDepotInfo {
                id: 1150692,
                oslist: Some("windows".into()),
                gid: Some("81996".into()),
                size: Some(2_200_000_000),
                shared: false,
                language: Some("english".into()),
                dlcappid: None,
            },
            AppDepotInfo {
                id: 1150693,
                oslist: Some("macos".into()),
                gid: Some("39428".into()),
                size: Some(2_500_000_000),
                shared: false,
                language: Some("english".into()),
                dlcappid: None,
            },
            AppDepotInfo {
                id: 1150695,
                oslist: Some("macos".into()),
                gid: Some("14651".into()),
                size: Some(2_300_000_000),
                shared: false,
                language: Some("japanese".into()),
                dlcappid: None,
            },
            AppDepotInfo {
                id: 2126641,
                oslist: Some("macos".into()),
                gid: None,
                size: None,
                shared: false,
                language: None,
                dlcappid: None,
            },
        ];
        // Unpublished 1150691 & 2126641 and non-Windows depots are NOT required
        assert_eq!(
            filter_required_depots(1150690, &omori_depots, Some("windows,macos")),
            vec![1150692]
        );
    }
}
