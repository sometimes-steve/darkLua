//! Depot keys cache (`depotkey_<id>.yaml`, atomic `0600`) and lossless surgical
//! synchronization into Steam's `config.vdf` (`"depots"` block).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use base64::prelude::BASE64_STANDARD;
use base64::Engine;
use regex::Regex;

use super::lua::parse_lua;
use crate::util::atomic::atomic_write;

#[derive(Debug, thiserror::Error)]
pub enum DepotKeyError {
    #[error("invalid hex string for depot {0}")]
    InvalidHex(u32),
    #[error("key length must be 32 bytes for depot {0}, got {1}")]
    InvalidLength(u32, usize),
    #[error("no key in cache for depot {0}")]
    NotFound(u32),
    #[error("corrupt key cache for depot {0}")]
    CorruptCache(u32),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

fn re_depot_pair() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#""(\d+)"\s*\{\s*"DecryptionKey"\s*"([0-9a-fA-F]{64})""#)
            .unwrap_or_else(|_| unreachable!("static regex"))
    })
}

fn re_steam_block() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(\t*"Steam"\s*\{)"#).unwrap_or_else(|_| unreachable!("static regex"))
    })
}

/// Collects all `{depot_id: (appid, key_hex)}` from `<appid>.lua` files in `stplug_dir`.
pub fn collect_keys<P: AsRef<Path>>(stplug_dir: P) -> HashMap<u32, (u32, String)> {
    let mut map = HashMap::new();
    let Ok(entries) = std::fs::read_dir(stplug_dir.as_ref()) else {
        return map;
    };

    let mut files: Vec<(u32, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("lua") {
                return None;
            }
            let aid = p.file_stem()?.to_str()?.parse::<u32>().ok()?;
            Some((aid, p))
        })
        .collect();
    files.sort_unstable_by_key(|(aid, _)| *aid);

    for (appid, path) in files {
        if let Ok(content) = std::fs::read_to_string(&path) {
            let parsed = parse_lua(&content);
            for (depot_id, key_hex) in parsed.keys {
                map.insert(depot_id, (appid, key_hex));
            }
        }
    }

    map
}

/// Path to cached YAML key: `<cache_dir>/depotkey_<depot_id>.yaml`.
pub fn key_path<P: AsRef<Path>>(cache_dir: P, depot_id: u32) -> PathBuf {
    cache_dir.as_ref().join(format!("depotkey_{depot_id}.yaml"))
}

/// Writes `depotkey_<d>.yaml` atomically with `0600` permissions from creation.
/// Idempotent when content is identical.
pub fn write_cache<P: AsRef<Path>>(
    cache_dir: P,
    appid: u32,
    depot_id: u32,
    key_hex: &str,
) -> Result<PathBuf, DepotKeyError> {
    let raw = hex::decode(key_hex).map_err(|_| DepotKeyError::InvalidHex(depot_id))?;
    if raw.len() != 32 {
        return Err(DepotKeyError::InvalidLength(depot_id, raw.len()));
    }

    let b64_key = BASE64_STANDARD.encode(&raw);
    let body = format!("appId: {appid}\ndepotId: {depot_id}\nkey: {b64_key}\nmanaged: true\n");

    let target = key_path(cache_dir.as_ref(), depot_id);
    if let Ok(existing) = std::fs::read_to_string(&target) {
        if existing == body {
            return Ok(target);
        }
    }

    atomic_write(&target, body.as_bytes())?;
    Ok(target)
}

/// Loads raw 32-byte decryption key from YAML cache, validating `appId` and `depotId`.
pub fn load_key<P: AsRef<Path>>(cache_dir: P, depot_id: u32) -> Result<[u8; 32], DepotKeyError> {
    let p = key_path(cache_dir, depot_id);
    let text = std::fs::read_to_string(&p).map_err(|_| DepotKeyError::NotFound(depot_id))?;

    let mut found_app = false;
    let mut found_depot = false;
    let mut key_b64: Option<&str> = None;

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("appId:") {
            if rest.trim().parse::<u32>().is_ok() {
                found_app = true;
            }
        } else if let Some(rest) = line.strip_prefix("depotId:") {
            if rest.trim().parse::<u32>().ok() == Some(depot_id) {
                found_depot = true;
            }
        } else if let Some(rest) = line.strip_prefix("key:") {
            key_b64 = Some(rest.trim());
        }
    }

    let Some(b64) = key_b64 else {
        return Err(DepotKeyError::CorruptCache(depot_id));
    };
    if !found_app || !found_depot {
        return Err(DepotKeyError::CorruptCache(depot_id));
    }

    let bytes = BASE64_STANDARD
        .decode(b64)
        .map_err(|_| DepotKeyError::CorruptCache(depot_id))?;
    if bytes.len() != 32 {
        return Err(DepotKeyError::CorruptCache(depot_id));
    }

    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Ok(key)
}

/// Reads existing `{depot_id: decryption_key_hex}` entries from Steam's `config.vdf` `"depots"` block.
pub fn read_config_vdf_keys<P: AsRef<Path>>(config_vdf_path: P) -> HashMap<u32, String> {
    let mut existing = HashMap::new();
    let Ok(text) = std::fs::read_to_string(config_vdf_path.as_ref()) else {
        return existing;
    };
    let Some((brace_pos, closing_pos)) = locate_depots_braces(&text) else {
        return existing;
    };
    let inner = &text[brace_pos + 1..closing_pos];
    for cap in re_depot_pair().captures_iter(inner) {
        if let (Some(dep_m), Some(key_m)) = (cap.get(1), cap.get(2)) {
            if let Ok(did) = dep_m.as_str().parse::<u32>() {
                existing.insert(did, key_m.as_str().to_ascii_lowercase());
            }
        }
    }
    existing
}

fn find_depots_key(text: &str) -> Option<usize> {
    text.find("\"depots\"").or_else(|| text.find("\"Depots\""))
}

fn find_named_block_braces(text: &str, key_pos: usize) -> Option<(usize, usize)> {
    let rel_brace = text[key_pos..].find('{')?;
    let brace_pos = key_pos + rel_brace;

    let mut depth = 0i32;
    let mut in_str = false;
    let mut escape = false;

    for (rel, ch) in text[brace_pos..].char_indices() {
        if escape {
            escape = false;
            continue;
        }
        if ch == '\\' {
            escape = true;
            continue;
        }
        if ch == '"' {
            in_str = !in_str;
            continue;
        }
        if !in_str {
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth -= 1;
                if depth == 0 {
                    return Some((brace_pos, brace_pos + rel));
                }
            }
        }
    }
    None
}

fn locate_depots_braces(text: &str) -> Option<(usize, usize)> {
    let depots_pos = find_depots_key(text)?;
    find_named_block_braces(text, depots_pos)
}

/// Surgically synchronizes depot decryption keys into Steam's `config.vdf` (`"depots"` block)
/// without re-serializing unrelated sections of Valve's `config.vdf`.
/// Skips writing altogether if no new or changed keys were found.
pub fn sync_config_vdf<P: AsRef<Path>>(
    config_vdf_path: P,
    keys_map: &HashMap<u32, (u32, String)>,
) -> Result<usize, DepotKeyError> {
    let path = config_vdf_path.as_ref();
    if !path.is_file() {
        return Ok(0);
    }

    let mut text = std::fs::read_to_string(path)?;
    let mut depots_pos = find_depots_key(&text);
    if depots_pos.is_none() {
        let Some(m) = re_steam_block().find(&text) else {
            return Ok(0);
        };
        let indent = "\t\t\t\t";
        let block = format!("\n{indent}\"depots\"\n{indent}{{\n{indent}}}");
        text.insert_str(m.end(), &block);
        depots_pos = find_depots_key(&text);
    }
    let Some(depots_pos) = depots_pos else {
        return Ok(0);
    };

    let Some((brace_pos, closing_pos)) = locate_depots_braces(&text) else {
        return Ok(0);
    };

    let inner = &text[brace_pos + 1..closing_pos];
    let mut existing: BTreeMap<u32, String> = BTreeMap::new();
    for cap in re_depot_pair().captures_iter(inner) {
        if let (Some(dep_m), Some(key_m)) = (cap.get(1), cap.get(2)) {
            if let Ok(did) = dep_m.as_str().parse::<u32>() {
                existing.insert(did, key_m.as_str().to_ascii_lowercase());
            }
        }
    }

    let mut injected = 0usize;
    for (&depot_id, (_, key_hex)) in keys_map {
        if key_hex.len() != 64 || !key_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let lower = key_hex.to_ascii_lowercase();
        if existing.get(&depot_id) != Some(&lower) {
            existing.insert(depot_id, lower);
            injected += 1;
        }
    }

    if injected == 0 {
        return Ok(0);
    }

    let mut block = String::with_capacity(existing.len() * 100 + 64);
    block.push_str("\t\t\t\t\"depots\"\n\t\t\t\t{\n");
    for (dep_id, key) in &existing {
        block.push_str(&format!(
            "\t\t\t\t\t\"{dep_id}\"\n\t\t\t\t\t{{\n\t\t\t\t\t\t\"DecryptionKey\"\t\t\"{key}\"\n\t\t\t\t\t}}\n"
        ));
    }
    block.push_str("\t\t\t\t}");

    let depots_line_start = text[..depots_pos]
        .rfind('\n')
        .map(|i| i + 1)
        .unwrap_or(0);
    let mut new_text = String::with_capacity(text.len() + block.len());
    new_text.push_str(&text[..depots_line_start]);
    new_text.push_str(&block);
    new_text.push_str(&text[closing_pos + 1..]);

    atomic_write(path, new_text.as_bytes())?;
    Ok(injected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_config_vdf_preserves_unrelated_escaped_values_and_is_idempotent() {
        let mut rnd = [0u8; 6];
        let _ = getrandom::getrandom(&mut rnd);
        let dir = std::env::temp_dir().join(format!("darklua_dk_{}", hex::encode(rnd)));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.vdf");

        let original = r#""InstallConfigStore"
{
	"Software"
	{
		"Valve"
		{
			"Steam"
			{
				"AutoUpdateWindowEnabled"		"0"
				"SomeEscaped"		"C:\\Path\\\"Quoted\""
				"depots"
				{
					"100"
					{
						"DecryptionKey"		"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
					}
				}
			}
		}
	}
}
"#;
        std::fs::write(&cfg, original).unwrap();

        let mut map = HashMap::new();
        map.insert(200, (10, "b".repeat(64)));
        let added = sync_config_vdf(&cfg, &map).unwrap();
        assert_eq!(added, 1);

        let updated = std::fs::read_to_string(&cfg).unwrap();
        // Unrelated escaped value untouched byte-for-byte
        assert!(updated.contains(r#""SomeEscaped"		"C:\\Path\\\"Quoted\"""#));
        assert!(updated.contains(&"a".repeat(64)));
        assert!(updated.contains(&"b".repeat(64)));

        // Second sync is a no-op
        assert_eq!(sync_config_vdf(&cfg, &map).unwrap(), 0);
    }
}
