//! The list of games the Sushi repo can provide, with names.
//!
//! IDs come from the repo's file list (`<appid>.zip`), names from a community-maintained Steam
//! app list. The joined result is cached on disk for a day.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::util::paths::DarkLuaPaths;

const TREE_URL: &str = "https://api.github.com/repos/sushi-dev55/sushitools-games-repo/git/trees/main";
const NAME_LISTS: [&str; 2] = [
    "https://raw.githubusercontent.com/jsnli/steamappidlist/master/data/games_appid.json",
    "https://raw.githubusercontent.com/jsnli/steamappidlist/master/data/dlc_appid.json",
];
const MAX_LIST_BYTES: usize = 64 * 1024 * 1024;
const CACHE_TTL_SECS: i64 = 24 * 3600;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogList {
    /// Unix seconds when the list was built (0 = never).
    pub updated: i64,
    /// `(appid, name)`, sorted by name.
    pub games: Vec<(u32, String)>,
}

fn cache_path(paths: &DarkLuaPaths) -> std::path::PathBuf {
    paths.support_dir().join("sushi_catalog.json")
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Reads the cached list from disk (empty if missing or unreadable).
pub fn load_cached(paths: &DarkLuaPaths) -> CatalogList {
    fs::read(cache_path(paths))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn is_fresh(list: &CatalogList) -> bool {
    !list.games.is_empty() && now() - list.updated < CACHE_TTL_SECS
}

async fn get_bytes(client: &reqwest::Client, url: &str, timeout: Duration) -> Result<Vec<u8>, String> {
    let mut res = client
        .get(url)
        .header("User-Agent", "darkLua/1.0")
        .header("Accept", "application/vnd.github+json")
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("HTTP {} from {url}", res.status()));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
        if buf.len() + chunk.len() > MAX_LIST_BYTES {
            return Err("list too large".into());
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

#[derive(Deserialize)]
struct Tree {
    tree: Vec<TreeEntry>,
}
#[derive(Deserialize)]
struct TreeEntry {
    path: String,
}
#[derive(Deserialize)]
struct NameRow {
    appid: u32,
    name: String,
}

/// Downloads the repo file list and the name lists, joins them, and writes the cache.
pub async fn refresh(client: &reqwest::Client, paths: &DarkLuaPaths) -> Result<CatalogList, String> {
    let tree_bytes = get_bytes(client, TREE_URL, Duration::from_secs(30)).await?;
    let tree: Tree = serde_json::from_slice(&tree_bytes).map_err(|e| e.to_string())?;
    let mut ids: HashSet<u32> = HashSet::new();
    for e in &tree.tree {
        if let Some(stem) = e.path.strip_suffix(".zip") {
            if !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(id) = stem.parse::<u32>() {
                    ids.insert(id);
                }
            }
        }
    }
    if ids.is_empty() {
        return Err("the Sushi repo returned no games".into());
    }

    let mut names: HashMap<u32, String> = HashMap::new();
    for url in NAME_LISTS {
        // Names are a nicety: if a list is unreachable, the games still show by AppID.
        if let Ok(bytes) = get_bytes(client, url, Duration::from_secs(120)).await {
            if let Ok(rows) = serde_json::from_slice::<Vec<NameRow>>(&bytes) {
                for r in rows {
                    if ids.contains(&r.appid) {
                        names.entry(r.appid).or_insert(r.name);
                    }
                }
            }
        }
    }

    let mut games: Vec<(u32, String)> = ids
        .into_iter()
        .map(|id| (id, names.remove(&id).unwrap_or_else(|| format!("App {id}"))))
        .collect();
    games.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()).then(a.0.cmp(&b.0)));

    let list = CatalogList { updated: now(), games };
    if let Ok(bytes) = serde_json::to_vec(&list) {
        let _ = fs::create_dir_all(paths.support_dir());
        let _ = fs::write(cache_path(paths), bytes);
    }
    Ok(list)
}
