//! Unified SQLite storage engine in WAL mode for darkLua state.
//!
//! Stores settings, applied fixes, download queue history, Lua vault snapshots,
//! update tracking status, and Steam Store catalog cache in atomic transactions,
//! 

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};
use serde_json::{json, Map, Value};

use crate::util::paths::DarkLuaPaths;

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("SQLite database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O error during database initialization: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("path error: {0}")]
    Path(#[from] crate::util::paths::PathError),
}

/// Default settings matching the darkLua Steam UI and daemon specification.
pub fn default_settings() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("dns_mode".into(), json!("auto"));
    m.insert("doh_provider".into(), json!("cloudflare"));
    m.insert("max_parallel_downloads".into(), json!(4));
    m.insert("auto_update_apps".into(), json!(true));
    m.insert("steam_hook_enabled".into(), json!(false));
    m.insert("fast_fetch".into(), json!(true));
    m.insert("theme".into(), json!("dark"));
    m.insert("accent_color".into(), json!("#38bdf8"));
    m.insert("card_opacity".into(), json!(0.85));
    m.insert("background_mode".into(), json!("default"));
    m.insert("background_path".into(), json!(""));
    m.insert("background_blur".into(), json!(15.0));
    m.insert("background_dim".into(), json!(0.35));
    m.insert("low_power_pause_gif".into(), json!(true));
    m.insert("auto_restart_steam".into(), json!(true));
    m.insert("donate_keys".into(), json!(false));
    m.insert("language".into(), json!("en"));
    m
}

fn unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

pub struct Database {
    conn: Connection,
}

impl Database {
    /// Opens the default SQLite database for `%USERPROFILE%`.
    pub fn open_default() -> Result<Self, DbError> {
        let paths = DarkLuaPaths::from_env()?;
        Self::open_for_paths(&paths)
    }

    /// Opens the SQLite database anchored at `paths`.
    pub fn open_for_paths(paths: &DarkLuaPaths) -> Result<Self, DbError> {
        std::fs::create_dir_all(paths.support_dir())?;
        let db_path = paths.db_path();
        Self::open_raw(&db_path)
    }

    /// Opens an isolated database at `path` (including `":memory:"`) WITHOUT touching user home files.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, DbError> {
        Self::open_raw(path)
    }

    fn open_raw<P: AsRef<Path>>(path: P) -> Result<Self, DbError> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS fixes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                appid INTEGER NOT NULL,
                fix_type TEXT NOT NULL,
                details TEXT NOT NULL,
                timestamp INTEGER NOT NULL,
                UNIQUE(appid, fix_type)
            );

            CREATE TABLE IF NOT EXISTS queue_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                appid INTEGER NOT NULL,
                name TEXT,
                status TEXT NOT NULL,
                bytes INTEGER,
                error TEXT,
                completed_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS vault_snapshots (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                appid INTEGER NOT NULL,
                hash TEXT NOT NULL,
                timestamp INTEGER NOT NULL,
                bytes INTEGER NOT NULL,
                note TEXT,
                lua_content TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS catalog_cache (
                appid INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                app_type TEXT NOT NULL DEFAULT 'game',
                parent_id INTEGER,
                parent_name TEXT,
                dlcs TEXT NOT NULL DEFAULT '[]',
                updated_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS update_status (
                appid INTEGER PRIMARY KEY,
                payload TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );
            "#,
        )?;

        Ok(Self { conn })
    }

    // --- Settings API ---

    /// Reads the raw JSON value for `key`.
    pub fn get_setting_value(&self, key: &str) -> Result<Option<Value>, DbError> {
        let mut stmt = self
            .conn
            .prepare("SELECT value FROM settings WHERE key = ?1")?;
        let mut rows = stmt.query(params![key])?;
        if let Some(row) = rows.next()? {
            let raw: String = row.get(0)?;
            let parsed = serde_json::from_str(&raw).unwrap_or(Value::String(raw));
            Ok(Some(parsed))
        } else {
            Ok(None)
        }
    }

    /// Reads a setting as an unquoted string (properly handling JSON-encoded strings).
    pub fn get_setting_str(&self, key: &str) -> Result<Option<String>, DbError> {
        Ok(match self.get_setting_value(key)? {
            Some(Value::String(s)) => Some(s),
            Some(Value::Null) | None => None,
            Some(other) => Some(other.to_string()),
        })
    }

    /// Reads a boolean setting with a default fallback.
    pub fn get_setting_bool(&self, key: &str, default: bool) -> Result<bool, DbError> {
        Ok(match self.get_setting_value(key)? {
            Some(Value::Bool(b)) => b,
            Some(Value::String(s)) => !s.eq_ignore_ascii_case("false") && s != "0",
            Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
            _ => default,
        })
    }

    /// Stores a raw string value (kept for compatibility; prefer `set_setting_value`).
    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), DbError> {
        let now = unix_secs();
        self.conn.execute(
            "INSERT INTO settings (key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            params![key, value, now],
        )?;
        Ok(())
    }

    /// Stores a typed JSON `Value` cleanly.
    pub fn set_setting_value(&self, key: &str, value: &Value) -> Result<(), DbError> {
        let encoded = serde_json::to_string(value)?;
        self.set_setting(key, &encoded)
    }

    /// Returns all settings merged with `default_settings()`.
    pub fn get_all_settings(&self) -> Result<Value, DbError> {
        let mut merged = default_settings();
        let mut stmt = self.conn.prepare("SELECT key, value FROM settings")?;
        let rows = stmt.query_map([], |row| {
            let k: String = row.get(0)?;
            let v: String = row.get(1)?;
            Ok((k, v))
        })?;

        for item in rows {
            let (k, v) = item?;
            let parsed = serde_json::from_str(&v).unwrap_or(Value::String(v));
            merged.insert(k, parsed);
        }
        Ok(Value::Object(merged))
    }

    // --- Fixes API ---

    pub fn record_fix(
        &self,
        appid: u32,
        fix_type: &str,
        details: &Value,
    ) -> Result<(), DbError> {
        let now = unix_secs();
        let details_str = details.to_string();
        self.conn.execute(
            "INSERT INTO fixes (appid, fix_type, details, timestamp) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(appid, fix_type) DO UPDATE SET details = excluded.details, timestamp = excluded.timestamp",
            params![appid, fix_type, details_str, now],
        )?;
        Ok(())
    }

    pub fn get_fixes(&self, appid: Option<u32>) -> Result<Vec<Value>, DbError> {
        let mut out = Vec::new();
        let mut collect_row = |aid: u32, ftype: String, det: String, ts: i64| {
            let det_json: Value = serde_json::from_str(&det).unwrap_or_default();
            out.push(json!({
                "appid": aid,
                "type": ftype,
                "details": det_json,
                "timestamp": ts,
            }));
        };

        if let Some(aid) = appid {
            let mut stmt = self.conn.prepare(
                "SELECT appid, fix_type, details, timestamp FROM fixes WHERE appid = ?1 ORDER BY timestamp DESC",
            )?;
            let rows = stmt.query_map(params![aid], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?;
            for r in rows {
                let (a, f, d, t) = r?;
                collect_row(a, f, d, t);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT appid, fix_type, details, timestamp FROM fixes ORDER BY timestamp DESC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?;
            for r in rows {
                let (a, f, d, t) = r?;
                collect_row(a, f, d, t);
            }
        }
        Ok(out)
    }

    // --- Vault Snapshots API ---

    pub fn save_vault_snapshot(
        &self,
        appid: u32,
        hash: &str,
        bytes: usize,
        note: Option<&str>,
        lua_content: &str,
    ) -> Result<i64, DbError> {
        let now = unix_millis();
        self.conn.execute(
            "INSERT INTO vault_snapshots (appid, hash, timestamp, bytes, note, lua_content)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![appid, hash, now, bytes as i64, note, lua_content],
        )?;
        Ok(now)
    }

    pub fn list_vault_snapshots(&self, appid: Option<u32>) -> Result<Vec<Value>, DbError> {
        let mut out = Vec::new();
        let mut push_row = |aid: u32, hash: String, ts: i64, bytes: i64, note: Option<String>| {
            out.push(json!({
                "appid": aid,
                "hash": hash,
                "timestamp": ts,
                "bytes": bytes,
                "note": note,
            }));
        };

        if let Some(aid) = appid {
            let mut stmt = self.conn.prepare(
                "SELECT appid, hash, timestamp, bytes, note FROM vault_snapshots WHERE appid = ?1 ORDER BY timestamp DESC",
            )?;
            let rows = stmt.query_map(params![aid], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })?;
            for r in rows {
                let (a, h, ts, b, n) = r?;
                push_row(a, h, ts, b, n);
            }
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT appid, hash, timestamp, bytes, note FROM vault_snapshots ORDER BY timestamp DESC",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, u32>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })?;
            for r in rows {
                let (a, h, ts, b, n) = r?;
                push_row(a, h, ts, b, n);
            }
        }
        Ok(out)
    }

    pub fn get_vault_snapshot(&self, appid: u32, timestamp: i64) -> Result<Option<String>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT lua_content FROM vault_snapshots WHERE appid = ?1 AND timestamp = ?2 LIMIT 1",
        )?;
        let mut rows = stmt.query(params![appid, timestamp])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get(0)?))
        } else {
            Ok(None)
        }
    }

    // --- Update Status API ---

    pub fn set_update_status(&self, appid: u32, entry: &Value) -> Result<(), DbError> {
        let now = unix_secs();
        let payload = serde_json::to_string(entry)?;
        self.conn.execute(
            "INSERT INTO update_status (appid, payload, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(appid) DO UPDATE SET payload = excluded.payload, updated_at = excluded.updated_at",
            params![appid, payload, now],
        )?;
        Ok(())
    }

    pub fn get_update_status(&self, appid: u32) -> Result<Option<Value>, DbError> {
        let mut stmt = self
            .conn
            .prepare("SELECT payload FROM update_status WHERE appid = ?1")?;
        let mut rows = stmt.query(params![appid])?;
        if let Some(row) = rows.next()? {
            let raw: String = row.get(0)?;
            Ok(serde_json::from_str(&raw).ok())
        } else {
            Ok(None)
        }
    }

    pub fn get_all_update_status(&self) -> Result<Map<String, Value>, DbError> {
        let mut out = Map::new();
        let mut stmt = self
            .conn
            .prepare("SELECT appid, payload FROM update_status")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, u32>(0)?, row.get::<_, String>(1)?))
        })?;
        for r in rows {
            let (aid, raw) = r?;
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                out.insert(aid.to_string(), val);
            }
        }
        Ok(out)
    }

    // --- Queue History API ---

    pub fn record_queue_history(
        &self,
        appid: u32,
        name: &str,
        status: &str,
        bytes: u64,
        error: Option<&str>,
    ) -> Result<(), DbError> {
        let now = unix_secs();
        self.conn.execute(
            "INSERT INTO queue_history (appid, name, status, bytes, error, completed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![appid, name, status, bytes as i64, error, now],
        )?;
        // Keep last 50 history rows
        let _ = self.conn.execute(
            "DELETE FROM queue_history WHERE id NOT IN (SELECT id FROM queue_history ORDER BY id DESC LIMIT 50)",
            [],
        );
        Ok(())
    }

    pub fn list_queue_history(&self, limit: usize) -> Result<Vec<Value>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT appid, name, status, bytes, error, completed_at
             FROM queue_history ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok((
                row.get::<_, u32>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            let (appid, name, status, bytes, error, completed_at) = r?;
            out.push(json!({
                "appid": appid,
                "name": name.unwrap_or_else(|| format!("Game {appid}")),
                "status": status,
                "bytes": bytes.unwrap_or(0),
                "error": error,
                "completed_at": completed_at,
            }));
        }
        Ok(out)
    }

    // --- Catalog Cache API ---

    pub fn get_cached_app(&self, appid: u32) -> Result<Option<CachedAppInfo>, DbError> {
        let mut stmt = self.conn.prepare(
            "SELECT appid, name, app_type, parent_id, parent_name, dlcs, updated_at
             FROM catalog_cache WHERE appid = ?1",
        )?;
        let mut rows = stmt.query(params![appid])?;
        if let Some(row) = rows.next()? {
            let dlcs_raw: String = row.get(5)?;
            let dlcs: Vec<u32> = serde_json::from_str(&dlcs_raw).unwrap_or_default();
            Ok(Some(CachedAppInfo {
                appid: row.get(0)?,
                name: row.get(1)?,
                app_type: row.get(2)?,
                parent_id: row.get(3)?,
                parent_name: row.get(4)?,
                dlcs,
                updated_at: row.get(6)?,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn upsert_cached_app(&self, info: &CachedAppInfo) -> Result<(), DbError> {
        let now = unix_secs();
        let dlcs_json = serde_json::to_string(&info.dlcs)?;
        self.conn.execute(
            "INSERT INTO catalog_cache (appid, name, app_type, parent_id, parent_name, dlcs, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(appid) DO UPDATE SET
               name = excluded.name,
               app_type = excluded.app_type,
               parent_id = excluded.parent_id,
               parent_name = excluded.parent_name,
               dlcs = excluded.dlcs,
               updated_at = excluded.updated_at",
            params![
                info.appid,
                info.name,
                info.app_type,
                info.parent_id,
                info.parent_name,
                dlcs_json,
                now
            ],
        )?;
        Ok(())
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CachedAppInfo {
    pub appid: u32,
    pub name: String,
    pub app_type: String,
    pub parent_id: Option<u32>,
    pub parent_name: Option<String>,
    pub dlcs: Vec<u32>,
    pub updated_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_settings_unquote_and_defaults() {
        let db = Database::open(":memory:").unwrap();
        db.set_setting_value("language", &json!("it")).unwrap();
        assert_eq!(db.get_setting_str("language").unwrap().as_deref(), Some("it"));
        db.set_setting_value("auto_update_apps", &json!(false))
            .unwrap();
        assert!(!db.get_setting_bool("auto_update_apps", true).unwrap());

        let all = db.get_all_settings().unwrap();
        assert_eq!(all["language"], "it");
    }

    #[test]
    fn db_fixes_vault_and_update_status_roundtrip() {
        let db = Database::open(":memory:").unwrap();
        db.record_fix(400, "codesign", &json!({"signed": true}))
            .unwrap();
        let fixes = db.get_fixes(Some(400)).unwrap();
        assert_eq!(fixes.len(), 1);
        assert_eq!(fixes[0]["type"], "codesign");

        let ts = db
            .save_vault_snapshot(400, "abc", 12, Some("test"), "addappid(400)")
            .unwrap();
        assert_eq!(
            db.get_vault_snapshot(400, ts).unwrap().as_deref(),
            Some("addappid(400)")
        );

        db.set_update_status(400, &json!({"status": "ok", "has_update": false}))
            .unwrap();
        let st = db.get_update_status(400).unwrap().unwrap();
        assert_eq!(st["status"], "ok");
    }
}
