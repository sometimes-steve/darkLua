//! Sushi manifest source (public GitHub repo of `<appid>.zip` files) plus a GitHub manifest mirror.
//!
//! Hardened against ZIP bombs, path traversal, symlinks, malformed manifests,
//! and mismatched Lua appids.

use std::collections::HashMap;
use std::io::{Cursor, Read};
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::engine::lua::{merge_lua, parse_lua};
use crate::engine::manifest::{parse_manifest_bytes, valid_manifest_name};

pub const SUSHI_PRIMARY: &str =
    "https://raw.githubusercontent.com/sushi-dev55/sushitools-games-repo/main";
pub const GITHUB_MANIFEST_MIRROR: &str =
    "https://raw.githubusercontent.com/qwe213312/k25FCdfEOoEJ42S6/main";

pub const MAX_ZIP_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_ENTRIES: usize = 10_000;
pub const MAX_EXPANDED_BYTES: u64 = 1024 * 1024 * 1024;
pub const MAX_LUA_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceStatus {
    pub name: String,
    pub display_name: String,
    pub available: bool,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceCandidateSummary {
    pub source: String,
    pub newest_creation_time: u32,
    pub target_gid_matches: usize,
    pub key_matches: usize,
    pub total_keys: usize,
    pub manifests_count: usize,
}

#[derive(Debug, Clone)]
pub struct ExtractedGame {
    pub appid: u32,
    pub lua: String,
    pub manifests: HashMap<String, Vec<u8>>,
    pub source: String,
    pub winning_source: String,
    pub newest_creation_time: Option<u32>,
    pub checked_sources: Vec<SourceCandidateSummary>,
}

#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    #[error("network request failed: {0}")]
    Network(#[from] reqwest::Error),
    #[error("invalid or corrupt zip archive: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("no database available for this appid: {0}")]
    NotFound(u32),
    #[error("remote payload exceeds the safety limit ({0} bytes)")]
    PayloadTooLarge(usize),
    #[error("error during safe extraction: {0}")]
    Extraction(String),
}

fn re_manifest_pin() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(\s*)(setManifestid\s*\()")
            .unwrap_or_else(|_| unreachable!("static regex"))
    })
}

async fn download_bounded(
    client: &reqwest::Client,
    url: &str,
    user_agent: &str,
    timeout: Duration,
    max_bytes: usize,
) -> Result<Vec<u8>, SourceError> {
    let mut res = client
        .get(url)
        .header("User-Agent", user_agent)
        .timeout(timeout)
        .send()
        .await?;

    if !res.status().is_success() {
        return Err(SourceError::Extraction(format!("HTTP {}", res.status())));
    }

    if let Some(len) = res.content_length() {
        if len as usize > max_bytes {
            return Err(SourceError::PayloadTooLarge(len as usize));
        }
    }

    let mut buf = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(SourceError::PayloadTooLarge(
                buf.len().saturating_add(chunk.len()),
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Checks whether the Sushi repo has a zip for `appid`.
pub async fn check_sources(client: &reqwest::Client, appid: u32) -> Vec<SourceStatus> {
    let url = format!("{SUSHI_PRIMARY}/{appid}.zip");
    let available = client
        .head(&url)
        .header("User-Agent", "darkLua/1.0")
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false);
    vec![SourceStatus {
        name: "sushi".to_string(),
        display_name: "Sushi".to_string(),
        available,
        description: "Free GitHub database (mostly Windows manifests, no key required)".to_string(),
    }]
}

/// Downloads a single `<depot_id>_<manifest_id>.manifest` from the free GitHub mirror.
pub async fn fetch_depot_manifest(
    client: &reqwest::Client,
    depot_id: u32,
    manifest_id: &str,
) -> Option<Vec<u8>> {
    let gid = manifest_id.trim();
    if gid.is_empty() || !gid.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let url = format!("{GITHUB_MANIFEST_MIRROR}/{depot_id}_{gid}.manifest");
    let blob = download_bounded(
        client,
        &url,
        "darkLua/1.0",
        Duration::from_secs(12),
        MAX_MANIFEST_BYTES,
    )
    .await
    .ok()?;
    let parsed = parse_manifest_bytes(&blob).ok()?;
    (parsed.gid.to_string() == gid).then_some(blob)
}

async fn fetch_from_sushi(client: &reqwest::Client, appid: u32) -> Option<ExtractedGame> {
    let url = format!("{SUSHI_PRIMARY}/{appid}.zip");
    let bytes = download_bounded(
        client,
        &url,
        "darkLua/1.0",
        Duration::from_secs(15),
        MAX_ZIP_BYTES,
    )
    .await
    .ok()?;
    extract_zip_payload(appid, &bytes, "Sushi").ok()
}

fn missing_target_gids(
    manifests: &HashMap<String, Vec<u8>>,
    target_gids: Option<&HashMap<u32, String>>,
) -> HashMap<u32, String> {
    let Some(targets) = target_gids else {
        return HashMap::new();
    };
    let mut missing = HashMap::new();
    for (&dep, gid) in targets {
        if !gid.is_empty() && !manifests.contains_key(&format!("{dep}_{gid}.manifest")) {
            missing.insert(dep, gid.clone());
        }
    }
    missing
}

fn manifest_creation_time(blob: &[u8]) -> u32 {
    parse_manifest_bytes(blob)
        .ok()
        .and_then(|m| m.creation_time)
        .unwrap_or(0)
}

fn score_candidate(
    cand: &ExtractedGame,
    required_depots: Option<&[u32]>,
    target_gids: Option<&HashMap<u32, String>>,
) -> SourceCandidateSummary {
    let parsed = parse_lua(&cand.lua);
    let key_matches = required_depots
        .map(|req| {
            req.iter()
                .filter(|dep| parsed.keys.contains_key(dep))
                .count()
        })
        .unwrap_or(0);

    let target_gid_matches = target_gids
        .map(|targets| {
            targets
                .iter()
                .filter(|(dep, gid)| {
                    !gid.is_empty() && cand.manifests.contains_key(&format!("{dep}_{gid}.manifest"))
                })
                .count()
        })
        .unwrap_or(0);

    let newest_creation_time = cand
        .manifests
        .values()
        .map(|blob| manifest_creation_time(blob))
        .max()
        .unwrap_or(0);

    SourceCandidateSummary {
        source: cand.source.clone(),
        newest_creation_time,
        target_gid_matches,
        key_matches,
        total_keys: parsed.keys.len(),
        manifests_count: cand.manifests.len(),
    }
}

fn rank_key(s: &SourceCandidateSummary) -> (usize, usize, u32, usize, usize) {
    (
        s.key_matches,
        s.target_gid_matches,
        s.newest_creation_time,
        s.total_keys,
        s.manifests_count,
    )
}

/// Ranks multiple source candidates by freshness and completeness, then merges their keys
/// and manifests so the newest build wins while preserving any extra depot/DLC keys.
pub fn merge_ranked_candidates(
    candidates: Vec<ExtractedGame>,
    required_depots: Option<&[u32]>,
    target_gids: Option<&HashMap<u32, String>>,
) -> Option<ExtractedGame> {
    if candidates.is_empty() {
        return None;
    }

    let mut scored: Vec<(SourceCandidateSummary, ExtractedGame)> = candidates
        .into_iter()
        .map(|c| (score_candidate(&c, required_depots, target_gids), c))
        .collect();

    scored.sort_by_key(|(a, _)| std::cmp::Reverse(rank_key(a)));

    let summaries: Vec<SourceCandidateSummary> = scored.iter().map(|(s, _)| s.clone()).collect();
    let mut iter = scored.into_iter();
    let (best_summary, mut winner) = iter.next()?;
    let winning_source = best_summary.source.clone();

    let mut merged_lua = winner.lua.clone();
    let mut merged_manifests = winner.manifests;
    let mut best_ct = best_summary.newest_creation_time;
    let mut contributors = vec![winning_source.clone()];

    // Track best known creation_time per depot so we notice when another source brings a newer manifest
    let mut best_depot_ct: HashMap<u32, u32> = HashMap::new();
    for (fname, blob) in &merged_manifests {
        if let Some(dep) = fname.split('_').next().and_then(|s| s.parse::<u32>().ok()) {
            let ct = manifest_creation_time(blob);
            let entry = best_depot_ct.entry(dep).or_insert(0);
            if ct > *entry {
                *entry = ct;
            }
        }
    }

    let mut known_keys: HashMap<u32, String> = parse_lua(&merged_lua).keys;

    for (sum, cand) in iter {
        let mut contributed = false;

        let cand_parsed = parse_lua(&cand.lua);
        if cand_parsed
            .keys
            .keys()
            .any(|dep| !known_keys.contains_key(dep))
        {
            merged_lua = merge_lua(&merged_lua, &cand.lua);
            known_keys = parse_lua(&merged_lua).keys;
            contributed = true;
        }

        for (fname, blob) in cand.manifests {
            let ct = manifest_creation_time(&blob);
            let is_new_file = !merged_manifests.contains_key(&fname);
            let is_newer_for_depot = fname
                .split('_')
                .next()
                .and_then(|s| s.parse::<u32>().ok())
                .is_some_and(|dep| {
                    let cur = best_depot_ct.get(&dep).copied().unwrap_or(0);
                    if ct > cur {
                        best_depot_ct.insert(dep, ct);
                        true
                    } else {
                        false
                    }
                });

            if is_new_file {
                merged_manifests.insert(fname, blob);
                if is_newer_for_depot {
                    contributed = true;
                }
            }
            if ct > best_ct {
                best_ct = ct;
            }
        }

        if contributed && !contributors.contains(&sum.source) {
            contributors.push(sum.source);
        }
    }

    winner.lua = merged_lua;
    winner.manifests = merged_manifests;
    winner.source = contributors.join("+");
    winner.winning_source = winning_source;
    winner.newest_creation_time = if best_ct > 0 { Some(best_ct) } else { None };
    winner.checked_sources = summaries;
    Some(winner)
}

/// Downloads and extracts the game's lua and manifest files from the Sushi repo, then fills in
/// any live manifests still missing from the GitHub mirror.
pub async fn fetch_game(
    client: &reqwest::Client,
    appid: u32,
    auto_update: bool,
    target_gids: Option<&HashMap<u32, String>>,
) -> Result<ExtractedGame, SourceError> {
    let mut extracted = fetch_from_sushi(client, appid)
        .await
        .ok_or(SourceError::NotFound(appid))?;
    extracted.checked_sources = vec![score_candidate(&extracted, None, target_gids)];

    for (dep, gid) in missing_target_gids(&extracted.manifests, target_gids) {
        if let Some(blob) = fetch_depot_manifest(client, dep, &gid).await {
            extracted
                .manifests
                .insert(format!("{dep}_{gid}.manifest"), blob);
        }
    }

    if auto_update {
        extracted.lua = comment_out_manifest_pins(&extracted.lua);
    }

    Ok(extracted)
}

/// Safely extracts `<appid>.lua` and strictly validated `<depot>_<gid>.manifest` files from a ZIP.
/// Enforces entry count, expanded size, per-file size limits, path traversal rejection, symlink
/// rejection, and verifies the `.lua` declares `appid`.
pub fn extract_zip_payload(
    appid: u32,
    zip_bytes: &[u8],
    source_name: &str,
) -> Result<ExtractedGame, SourceError> {
    if zip_bytes.len() > MAX_ZIP_BYTES {
        return Err(SourceError::PayloadTooLarge(zip_bytes.len()));
    }

    let reader = Cursor::new(zip_bytes);
    let mut archive = zip::ZipArchive::new(reader)?;

    if archive.len() > MAX_ENTRIES {
        return Err(SourceError::Extraction("too many files in zip".into()));
    }

    // Pass 1: validate every entry metadata before reading any data
    let mut total_expanded = 0u64;
    let want_lua_name = format!("{appid}.lua");
    let mut lua_indices = Vec::new();
    let mut manifest_entries: Vec<(usize, String)> = Vec::new();

    for i in 0..archive.len() {
        let file = archive.by_index(i)?;
        total_expanded = total_expanded.saturating_add(file.size());
        if total_expanded > MAX_EXPANDED_BYTES {
            return Err(SourceError::Extraction(
                "archive expands beyond the 1GB limit".into(),
            ));
        }

        let normalized = file.name().replace('\\', "/");
        if normalized.starts_with('/') || normalized.split('/').any(|p| p == "..") {
            return Err(SourceError::Extraction(format!(
                "unsafe path in zip: {normalized}"
            )));
        }
        if let Some(mode) = file.unix_mode() {
            if (mode & 0o170000) == 0o120000 {
                return Err(SourceError::Extraction(format!(
                    "symlink not allowed in zip: {normalized}"
                )));
            }
        }
        if file.is_dir() {
            continue;
        }

        let base_name = normalized.rsplit('/').next().unwrap_or(&normalized);
        if base_name.eq_ignore_ascii_case(&want_lua_name) {
            lua_indices.push(i);
        } else if valid_manifest_name(base_name) {
            manifest_entries.push((i, base_name.to_string()));
        }
    }

    if lua_indices.len() != 1 {
        return Err(SourceError::Extraction(format!(
            "zip is missing {want_lua_name} (or has a duplicate)"
        )));
    }

    // Pass 2: bounded reads
    let lua_text = {
        let file = archive.by_index(lua_indices[0])?;
        let mut raw = Vec::new();
        file.take((MAX_LUA_BYTES as u64) + 1).read_to_end(&mut raw)?;
        if raw.is_empty() || raw.len() > MAX_LUA_BYTES {
            return Err(SourceError::Extraction(format!(
                "{want_lua_name} vuoto o troppo grande"
            )));
        }
        String::from_utf8(raw)
            .map_err(|_| SourceError::Extraction(format!("{want_lua_name} is not valid UTF-8")))?
    };

    let parsed = parse_lua(&lua_text);
    if !parsed.bare.contains(&appid) && !parsed.keys.contains_key(&appid) {
        return Err(SourceError::Extraction(format!(
            "the downloaded lua file does not belong to appid {appid}"
        )));
    }

    let mut manifests = HashMap::new();
    for (idx, base_name) in manifest_entries {
        let file = archive.by_index(idx)?;
        let mut data = Vec::new();
        file.take((MAX_MANIFEST_BYTES as u64) + 1)
            .read_to_end(&mut data)?;
        if data.len() > MAX_MANIFEST_BYTES {
            return Err(SourceError::Extraction(format!(
                "manifest oltre 64MB: {base_name}"
            )));
        }
        manifests.insert(base_name, data);
    }

    Ok(ExtractedGame {
        appid,
        lua: lua_text,
        manifests,
        source: source_name.to_string(),
        winning_source: source_name.to_string(),
        newest_creation_time: None,
        checked_sources: Vec::new(),
    })
}

/// Comments out `setManifestid(...)` lines so the app isn't pinned to an old build,
/// allowing Steam & darkLua to track the latest public version.
pub fn comment_out_manifest_pins(lua: &str) -> String {
    let re = re_manifest_pin();
    let had_trailing_nl = lua.ends_with('\n');
    let mut output = Vec::new();

    for line in lua.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("--") {
            output.push(line.to_string());
        } else if re.is_match(line) {
            output.push(re.replace(line, "$1-- $2").into_owned());
        } else {
            output.push(line.to_string());
        }
    }

    let mut joined = output.join("\n");
    if had_trailing_nl {
        joined.push('\n');
    }
    joined
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn make_minimal_manifest_blob(depot_id: u32, gid: u64, creation_time: u32, filename: &str) -> Vec<u8> {
        // Minimal valid Valve protobuf manifest: payload (MAGIC 0x71F617D0) + metadata (MAGIC 0x1F4812BE) + EOF (0x32C415AB)
        fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
            loop {
                let mut byte = (v & 0x7F) as u8;
                v >>= 7;
                if v != 0 {
                    byte |= 0x80;
                }
                out.push(byte);
                if v == 0 {
                    break;
                }
            }
        }
        fn push_tag_varint(field: u32, val: u64, out: &mut Vec<u8>) {
            encode_varint((field as u64) << 3, out);
            encode_varint(val, out);
        }
        fn push_tag_bytes(field: u32, bytes: &[u8], out: &mut Vec<u8>) {
            encode_varint(((field as u64) << 3) | 2, out);
            encode_varint(bytes.len() as u64, out);
            out.extend_from_slice(bytes);
        }

        let mut mapping = Vec::new();
        push_tag_bytes(1, filename.as_bytes(), &mut mapping);
        push_tag_varint(2, 1024, &mut mapping);

        let mut payload = Vec::new();
        push_tag_bytes(1, &mapping, &mut payload);

        let mut meta = Vec::new();
        push_tag_varint(1, depot_id as u64, &mut meta);
        push_tag_varint(2, gid, &mut meta);
        push_tag_varint(3, creation_time as u64, &mut meta);

        let mut blob = Vec::new();
        blob.extend_from_slice(&0x71F6_17D0u32.to_le_bytes());
        blob.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        blob.extend_from_slice(&payload);
        blob.extend_from_slice(&0x1F48_12BEu32.to_le_bytes());
        blob.extend_from_slice(&(meta.len() as u32).to_le_bytes());
        blob.extend_from_slice(&meta);
        blob.extend_from_slice(&0x32C4_15ABu32.to_le_bytes());
        blob
    }

    #[test]
    fn comment_out_manifest_pins_comments_uncommented_only() {
        let input = "addappid(1332010)\nsetManifestid(1332011, \"12345\", 0)\naddappid(1332012)";
        let output = comment_out_manifest_pins(input);
        assert!(output.contains("-- setManifestid(1332011, \"12345\", 0)"));
        assert!(output.contains("addappid(1332010)"));

        let already = "addappid(1332010)\n-- setManifestid(1332011, \"12345\", 0)";
        assert_eq!(comment_out_manifest_pins(already), already);
    }

    #[test]
    fn extract_zip_rejects_traversal_and_invalid_manifests() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("../evil.lua", opts).unwrap();
            zip.write_all(b"addappid(400)").unwrap();
            zip.finish().unwrap();
        }
        assert!(extract_zip_payload(400, &buf.into_inner(), "test").is_err());

        let mut buf2 = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf2);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("400.lua", opts).unwrap();
            zip.write_all(b"addappid(400)\n").unwrap();
            zip.start_file("401_12345.manifest", opts).unwrap();
            zip.write_all(b"ok").unwrap();
            zip.start_file("bogus.manifest", opts).unwrap();
            zip.write_all(b"skip").unwrap();
            zip.finish().unwrap();
        }
        let ex = extract_zip_payload(400, &buf2.into_inner(), "test").unwrap();
        assert!(ex.manifests.contains_key("401_12345.manifest"));
        assert!(!ex.manifests.contains_key("bogus.manifest"));
    }

    #[test]
    fn smart_ranking_picks_newest_creation_time_and_key_coverage() {
        let old_sushi_blob = make_minimal_manifest_blob(401, 1001, 1_700_000_000, "game.exe");
        let new_morrenus_blob = make_minimal_manifest_blob(401, 2002, 1_760_000_000, "game.exe");

        let sushi = ExtractedGame {
            appid: 400,
            lua: format!("addappid(400)\naddappid(401, 1, \"{}\")\n", "a".repeat(64)),
            manifests: [("401_1001.manifest".into(), old_sushi_blob)].into(),
            source: "Sushi".into(),
            winning_source: "Sushi".into(),
            newest_creation_time: None,
            checked_sources: Vec::new(),
        };
        let morrenus = ExtractedGame {
            appid: 400,
            lua: format!("addappid(400)\naddappid(401, 1, \"{}\")\n", "a".repeat(64)),
            manifests: [("401_2002.manifest".into(), new_morrenus_blob)].into(),
            source: "Morrenus".into(),
            winning_source: "Morrenus".into(),
            newest_creation_time: None,
            checked_sources: Vec::new(),
        };

        let merged = merge_ranked_candidates(vec![sushi, morrenus], None, None).unwrap();
        assert_eq!(merged.winning_source, "Morrenus");
        assert_eq!(merged.newest_creation_time, Some(1_760_000_000));
        assert!(merged.manifests.contains_key("401_2002.manifest"));
    }

}
