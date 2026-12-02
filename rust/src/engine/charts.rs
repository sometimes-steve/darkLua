//! Public Steam charts (top sellers, most played, top rated, most wishlisted) used to sort the
//! list of available games. Only AppIDs are kept; they are matched against the Sushi list.

use std::collections::BTreeMap;
use std::fs;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::util::paths::DarkLuaPaths;

const CACHE_TTL_SECS: i64 = 6 * 3600;
const COUNTRY: &str = "CA";
const SELLERS_PAGES: usize = 3; // 100 per page
const SEARCH_PAGES: usize = 5; // 100 per page

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Charts {
    /// Unix seconds when the charts were fetched (0 = never).
    pub updated: i64,
    /// Chart key -> AppIDs in rank order (rank 1 first).
    pub lists: BTreeMap<String, Vec<u32>>,
}

fn cache_path(paths: &DarkLuaPaths) -> std::path::PathBuf {
    paths.support_dir().join("steam_charts.json")
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn load_cached(paths: &DarkLuaPaths) -> Charts {
    fs::read(cache_path(paths))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn is_fresh(c: &Charts) -> bool {
    c.lists.values().any(|l| !l.is_empty()) && now() - c.updated < CACHE_TTL_SECS
}

async fn get_json(client: &reqwest::Client, url: &str) -> Result<Value, String> {
    let res = client
        .get(url)
        .header("User-Agent", "Mozilla/5.0")
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        return Err(format!("HTTP {}", res.status()));
    }
    res.json::<Value>().await.map_err(|e| e.to_string())
}

fn push_unique(out: &mut Vec<u32>, id: u32) {
    if !out.contains(&id) {
        out.push(id);
    }
}

async fn most_played(client: &reqwest::Client) -> Result<Vec<u32>, String> {
    let v = get_json(
        client,
        "https://api.steampowered.com/ISteamChartsService/GetMostPlayedGames/v1/",
    )
    .await?;
    let mut out = Vec::new();
    for r in v["response"]["ranks"].as_array().unwrap_or(&Vec::new()) {
        if let Some(id) = r["appid"].as_u64() {
            push_unique(&mut out, id as u32);
        }
    }
    Ok(out)
}

async fn top_sellers(client: &reqwest::Client) -> Result<Vec<u32>, String> {
    let mut out = Vec::new();
    for page in 0..SELLERS_PAGES {
        let input = serde_json::json!({
            "context": { "language": "english", "country_code": COUNTRY },
            "page_start": page * 100,
            "page_count": 100,
        });
        let url = format!(
            "https://api.steampowered.com/IStoreTopSellersService/GetWeeklyTopSellers/v1/?input_json={}",
            urlencoding::encode(&input.to_string())
        );
        let v = get_json(client, &url).await?;
        let ranks = v["response"]["ranks"].as_array().cloned().unwrap_or_default();
        if ranks.is_empty() {
            break;
        }
        for r in &ranks {
            if let Some(id) = r["appid"].as_u64() {
                push_unique(&mut out, id as u32);
            }
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    Ok(out)
}

/// Store search results (games only) for a `sort_by=` or `filter=` query.
async fn store_search(client: &reqwest::Client, query: &str) -> Result<Vec<u32>, String> {
    let re = Regex::new(r#"data-ds-appid="(\d+)""#).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for page in 0..SEARCH_PAGES {
        let url = format!(
            "https://store.steampowered.com/search/results/?query&start={}&count=100&{query}&category1=998&json=1&infinite=1",
            page * 100
        );
        let v = get_json(client, &url).await?;
        let html = v["results_html"].as_str().unwrap_or("");
        let before = out.len();
        for cap in re.captures_iter(html) {
            if let Ok(id) = cap[1].parse::<u32>() {
                push_unique(&mut out, id);
            }
        }
        if out.len() == before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    Ok(out)
}

/// Fetches all four charts. A chart that fails is left out; the call only errors if all fail.
pub async fn refresh(client: &reqwest::Client, paths: &DarkLuaPaths) -> Result<Charts, String> {
    let mut lists = BTreeMap::new();
    let mut errors = Vec::new();
    for (key, res) in [
        ("sellers", top_sellers(client).await),
        ("played", most_played(client).await),
        ("rated", store_search(client, "sort_by=Reviews_DESC").await),
        ("wishlist", store_search(client, "filter=popularwishlist").await),
    ] {
        match res {
            Ok(l) => {
                lists.insert(key.to_string(), l);
            }
            Err(e) => errors.push(format!("{key}: {e}")),
        }
    }
    if lists.values().all(|l| l.is_empty()) {
        return Err(errors.join("; "));
    }
    let charts = Charts { updated: now(), lists };
    if let Ok(bytes) = serde_json::to_vec(&charts) {
        let _ = fs::create_dir_all(paths.support_dir());
        let _ = fs::write(cache_path(paths), bytes);
    }
    Ok(charts)
}
