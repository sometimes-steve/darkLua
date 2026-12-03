//! Steam and darkLua filesystem paths on Windows.
//!
//! All paths derive from an explicit `DarkLuaPaths` root so both production code and isolated
//! tests operate without mutating the user's real profile or Steam install.

use std::path::{Component, Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum PathError {
    #[error("USERPROFILE environment variable is not set or empty")]
    HomeNotSet,
    #[error("insecure relative path rejected: {0}")]
    InsecureRelativePath(String),
}

/// Complete set of filesystem paths used by darkLua.
#[derive(Debug, Clone)]
pub struct DarkLuaPaths {
    home: PathBuf,
    /// Steam install directory discovered from the registry by `from_env` only, so paths built
    /// with `from_home` (e.g. in tests) never touch a real Steam install.
    steam_root_override: Option<PathBuf>,
}

impl DarkLuaPaths {
    /// Creates paths anchored at an explicit home directory (useful for tests).
    pub fn from_home<P: Into<PathBuf>>(home: P) -> Self {
        Self {
            home: home.into(),
            steam_root_override: None,
        }
    }

    /// Creates paths anchored at `%USERPROFILE%` and discovers the real Steam install.
    /// Fails closed if `USERPROFILE` is unset or empty.
    pub fn from_env() -> Result<Self, PathError> {
        let home = std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .ok_or(PathError::HomeNotSet)?;
        Ok(Self {
            home,
            steam_root_override: windows_steam_root(),
        })
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    /// `%APPDATA%\darkLua`: settings, database, token, vault.
    pub fn support_dir(&self) -> PathBuf {
        self.home.join("AppData/Roaming/darkLua")
    }

    pub fn bin_dir(&self) -> PathBuf {
        self.support_dir().join("bin")
    }

    pub fn installed_binary(&self) -> PathBuf {
        self.bin_dir().join("darklua.exe")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.home.join("AppData/Local/darkLua/Logs")
    }

    /// Per-user Startup folder (autostart launchers live here).
    pub fn startup_dir(&self) -> PathBuf {
        self.home
            .join("AppData/Roaming/Microsoft/Windows/Start Menu/Programs/Startup")
    }

    pub fn db_path(&self) -> PathBuf {
        self.support_dir().join("darklua.db")
    }

    pub fn token_path(&self) -> PathBuf {
        self.support_dir().join("bridge_token")
    }

    pub fn vault_dir(&self) -> PathBuf {
        self.support_dir().join("vault")
    }

    pub fn config_json_path(&self) -> PathBuf {
        self.support_dir().join("config.json")
    }

    pub fn settings_json_path(&self) -> PathBuf {
        self.support_dir().join("settings.json")
    }

    pub fn updates_json_path(&self) -> PathBuf {
        self.support_dir().join("updates.json")
    }

    pub fn hook_manifest_path(&self) -> PathBuf {
        self.support_dir().join("hook_manifest.json")
    }

    pub fn collections_cache_path(&self) -> PathBuf {
        self.support_dir().join("collections_cache.json")
    }

    pub fn ensure_lock_path(&self) -> PathBuf {
        self.support_dir().join("ensure.lock")
    }

    pub fn update_lock_path(&self, appid: u32) -> PathBuf {
        self.support_dir().join(format!("update_{appid}.lock"))
    }

    /// darkLua's own store for depot key caches, staged manifests and managed-game state.
    pub fn store_dir(&self) -> PathBuf {
        self.support_dir().join("store")
    }

    pub fn key_cache_dir(&self) -> PathBuf {
        self.store_dir().join("cache")
    }

    pub fn manifest_store_dir(&self) -> PathBuf {
        self.store_dir().join("manifests")
    }

    pub fn managed_state_path(&self) -> PathBuf {
        self.store_dir().join(".managed.json")
    }

    pub fn steam_root(&self) -> PathBuf {
        if let Some(p) = &self.steam_root_override {
            return p.clone();
        }
        self.home.join("Steam")
    }

    pub fn steamapps_dir(&self) -> PathBuf {
        self.steam_root().join("steamapps")
    }

    pub fn appmanifest_path(&self, appid: u32) -> PathBuf {
        self.steamapps_dir_for(appid)
            .join(format!("appmanifest_{appid}.acf"))
    }

    /// Every Steam library root (the Steam install plus the folders in `libraryfolders.vdf`
    /// whose `steamapps` directory exists). The Steam install is always first.
    pub fn library_roots(&self) -> Vec<PathBuf> {
        let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_ascii_lowercase();
        let mut out = vec![self.steam_root()];
        if let Ok(txt) = std::fs::read_to_string(self.steamapps_dir().join("libraryfolders.vdf")) {
            for line in txt.lines() {
                let parts: Vec<&str> = line.split('"').collect();
                if parts.len() >= 4 && parts[1].eq_ignore_ascii_case("path") {
                    let p = PathBuf::from(parts[3].replace("\\\\", "\\"));
                    if p.join("steamapps").is_dir() && !out.iter().any(|o| norm(o) == norm(&p)) {
                        out.push(p);
                    }
                }
            }
        }
        out
    }

    fn library_setting_path(&self) -> PathBuf {
        self.support_dir().join("library.json")
    }

    /// The library new downloads go to, if the user chose one that is still a Steam library.
    pub fn default_library(&self) -> Option<PathBuf> {
        let txt = std::fs::read_to_string(self.library_setting_path()).ok()?;
        let v: serde_json::Value = serde_json::from_str(&txt).ok()?;
        let want = PathBuf::from(v.get("default")?.as_str()?);
        let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_ascii_lowercase();
        self.library_roots().into_iter().find(|r| norm(r) == norm(&want))
    }

    /// Saves the library new downloads go to. Only an existing Steam library is accepted.
    pub fn set_default_library(&self, root: &Path) -> Result<(), String> {
        let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_ascii_lowercase();
        let found = self
            .library_roots()
            .into_iter()
            .find(|r| norm(r) == norm(root))
            .ok_or("That isn't one of Steam's library folders.")?;
        let path = self.library_setting_path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let body = serde_json::json!({ "default": found.to_string_lossy() });
        std::fs::write(path, body.to_string()).map_err(|e| e.to_string())
    }

    /// `steamapps` folder for one app: where its appmanifest already lives, else the chosen
    /// default library, else the Steam install.
    pub fn steamapps_dir_for(&self, appid: u32) -> PathBuf {
        let file = format!("appmanifest_{appid}.acf");
        for root in self.library_roots() {
            let sa = root.join("steamapps");
            if sa.join(&file).is_file() {
                return sa;
            }
        }
        match self.default_library() {
            Some(d) => d.join("steamapps"),
            None => self.steamapps_dir(),
        }
    }

    pub fn appcache_dir(&self) -> PathBuf {
        self.steam_root().join("appcache")
    }

    pub fn depotcache_dir(&self) -> PathBuf {
        self.steam_root().join("depotcache")
    }

    pub fn steam_config_dir(&self) -> PathBuf {
        self.steam_root().join("config")
    }

    pub fn stplug_in_dir(&self) -> PathBuf {
        let config_dir = self.steam_config_dir().join("stplug-in");
        if config_dir.exists() {
            return config_dir;
        }
        let common_dir = self.steamapps_dir().join("common/stplug-in");
        if common_dir.exists() {
            return common_dir;
        }
        let root_dir = self.steam_root().join("stplug-in");
        if root_dir.exists() {
            return root_dir;
        }
        config_dir
    }

    pub fn config_vdf_path(&self) -> PathBuf {
        self.steam_config_dir().join("config.vdf")
    }

    pub fn packageinfo_path(&self) -> PathBuf {
        self.appcache_dir().join("packageinfo.vdf")
    }

    pub fn appinfo_path(&self) -> PathBuf {
        self.appcache_dir().join("appinfo.vdf")
    }

    pub fn loginusers_path(&self) -> PathBuf {
        self.steam_config_dir().join("loginusers.vdf")
    }

    /// Locations where Steam checks for the `.cef-enable-remote-debugging` marker.
    pub fn cef_marker_candidates(&self) -> Vec<PathBuf> {
        vec![self.steam_root().join(".cef-enable-remote-debugging")]
    }
}

/// Locates the Steam install directory on Windows: registry (`HKCU\Software\Valve\Steam`),
/// then the default Program Files locations.
fn windows_steam_root() -> Option<PathBuf> {
    use std::process::Command;
    if let Ok(out) = Command::new("reg")
        .args(["query", r"HKCU\Software\Valve\Steam", "/v", "SteamPath"])
        .output()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(line) = text.lines().find(|l| l.contains("SteamPath")) {
            if let Some(idx) = line.find("REG_SZ") {
                let v = line[idx + 6..].trim();
                if !v.is_empty() {
                    let p = PathBuf::from(v.replace('/', "\\"));
                    if p.is_dir() {
                        return Some(p);
                    }
                }
            }
        }
    }
    for var in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(base) = std::env::var_os(var) {
            let p = PathBuf::from(base).join("Steam");
            if p.is_dir() {
                return Some(p);
            }
        }
    }
    None
}

/// Normalizes a Steam/Windows relative path (`\` -> `/`) and validates that it cannot
/// escape `base` via `..`, root prefixes, or NUL bytes.
pub fn normalize_relative_path(raw: &str) -> Result<PathBuf, PathError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(PathError::InsecureRelativePath(raw.to_string()));
    }
    let normalized = raw.replace('\\', "/");
    if normalized.starts_with('/') {
        return Err(PathError::InsecureRelativePath(raw.to_string()));
    }

    let mut clean = PathBuf::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains(':') {
            return Err(PathError::InsecureRelativePath(raw.to_string()));
        }
        clean.push(part);
    }

    if clean.as_os_str().is_empty() {
        return Err(PathError::InsecureRelativePath(raw.to_string()));
    }

    // Double check parsed path components only contain Normal segments.
    for comp in clean.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(PathError::InsecureRelativePath(raw.to_string()));
        }
    }

    Ok(clean)
}

/// Safely joins an untrusted relative path (`installdir` or manifest entry) under `base`.
pub fn safe_join_relative(base: &Path, untrusted_rel: &str) -> Result<PathBuf, PathError> {
    let rel = normalize_relative_path(untrusted_rel)?;
    Ok(base.join(rel))
}

/// Convenience helper returning default paths from `%USERPROFILE%`.
pub fn default_paths() -> Result<DarkLuaPaths, PathError> {
    DarkLuaPaths::from_env()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_relative_path_accepts_normal_and_windows_separators() {
        assert_eq!(
            normalize_relative_path(r"bin\x64\Game.exe").unwrap(),
            PathBuf::from("bin/x64/Game.exe")
        );
        assert_eq!(
            normalize_relative_path("./data//file.bin").unwrap(),
            PathBuf::from("data/file.bin")
        );
    }

    #[test]
    fn normalize_relative_path_rejects_traversal_and_absolute_paths() {
        assert!(normalize_relative_path("../etc/passwd").is_err());
        assert!(normalize_relative_path("a/../../b").is_err());
        assert!(normalize_relative_path("/etc/passwd").is_err());
        assert!(normalize_relative_path(r"\Windows\System32").is_err());
        assert!(normalize_relative_path("C:\\evil").is_err());
        assert!(normalize_relative_path("bad\0name").is_err());
        assert!(normalize_relative_path("").is_err());
        assert!(normalize_relative_path(".").is_err());
    }
}
