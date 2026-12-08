use crate::error::{Error, Result};
use crate::types::{AppSettings, ConnectionProfile};
use directories::ProjectDirs;
use std::fs;
use std::path::PathBuf;

const KEYRING_SERVICE: &str = "ruStFTP-v1";

/// Cross-platform config & state directory (`%LOCALAPPDATA%\ruStFTP` on Windows,
/// `~/.config/ruStFTP` on Linux).
pub fn data_dir() -> PathBuf {
    if let Some(dirs) = ProjectDirs::from("io", "rustftp", "ruStFTP") {
        #[cfg(target_os = "windows")]
        {
            return dirs.data_local_dir().to_path_buf();
        }
        #[cfg(not(target_os = "windows"))]
        {
            return dirs.config_dir().to_path_buf();
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(".rustftp")
}

pub fn profiles_path() -> PathBuf {
    data_dir().join("profiles.json")
}

pub fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

pub fn load_profiles() -> Result<Vec<ConnectionProfile>> {
    let path = profiles_path();
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text = fs::read_to_string(&path)?;
    let profiles: Vec<ConnectionProfile> = serde_json::from_str(&text).unwrap_or_default();
    Ok(profiles)
}

pub fn save_profiles(profiles: &[ConnectionProfile]) -> Result<()> {
    let dir = data_dir();
    fs::create_dir_all(&dir)?;
    let json = serde_json::to_string_pretty(profiles)?;
    fs::write(profiles_path(), json)?;
    Ok(())
}

pub fn load_settings() -> AppSettings {
    let path = settings_path();
    let mut settings = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<AppSettings>(&s).ok())
        .unwrap_or_default();
    settings.clamp();
    settings
}

pub fn save_settings(settings: &AppSettings) -> Result<()> {
    let dir = data_dir();
    fs::create_dir_all(&dir)?;
    let mut clamped = settings.clone();
    clamped.clamp();
    let json = serde_json::to_string_pretty(&clamped)?;
    fs::write(settings_path(), json)?;
    Ok(())
}

pub fn get_saved_password(profile_name: &str) -> Result<Option<String>> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, profile_name)
        .map_err(|e| Error::Keyring(e.to_string()))?;
    match entry.get_password() {
        Ok(pw) => Ok(Some(pw)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(Error::Keyring(e.to_string())),
    }
}

pub fn set_saved_password(profile_name: &str, password: &str) -> Result<()> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, profile_name)
        .map_err(|e| Error::Keyring(e.to_string()))?;
    entry
        .set_password(password)
        .map_err(|e| Error::Keyring(e.to_string()))
}

pub fn delete_saved_password(profile_name: &str) -> Result<()> {
    let entry = keyring::Entry::new(KEYRING_SERVICE, profile_name)
        .map_err(|e| Error::Keyring(e.to_string()))?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(e) => Err(Error::Keyring(e.to_string())),
    }
}

/// Summary returned by importing profiles from PySFTP.
#[derive(Debug, Clone, Default)]
pub struct PySftpImportReport {
    pub source_path: PathBuf,
    pub imported: usize,
    pub updated: usize,
    pub skipped: usize,
    pub credentials_migrated: usize,
}

/// Default path to PySFTP's `profiles.json` (`%LOCALAPPDATA%\PySFTP\profiles.json` on Windows).
pub fn default_pysftp_profiles_path() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local_app_data)
                .join("PySFTP")
                .join("profiles.json");
        }
    }
    dirs_home_fallback().join("PySFTP").join("profiles.json")
}

fn dirs_home_fallback() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Read a password previously stored by Python's `keyring` under service `PySFTP-v1`.
fn read_pysftp_password(profile_name: &str) -> Option<String> {
    const PYSFTP_SERVICE: &str = "PySFTP-v1";
    // On Windows, Python's WinVaultKeyring stores credentials under `{user}@{service}`
    // when multiple profiles exist, or directly under `{service}` when only one exists.
    let compound = format!("{profile_name}@{PYSFTP_SERVICE}");
    if let Ok(entry) = keyring::Entry::new_with_target(&compound, PYSFTP_SERVICE, profile_name) {
        if let Ok(pw) = entry.get_password() {
            if !pw.is_empty() {
                return Some(pw);
            }
        }
    }
    if let Ok(entry) = keyring::Entry::new_with_target(PYSFTP_SERVICE, PYSFTP_SERVICE, profile_name)
    {
        if let Ok(pw) = entry.get_password() {
            if !pw.is_empty() {
                return Some(pw);
            }
        }
    }
    if let Ok(entry) = keyring::Entry::new(PYSFTP_SERVICE, profile_name) {
        if let Ok(pw) = entry.get_password() {
            if !pw.is_empty() {
                return Some(pw);
            }
        }
    }
    None
}

/// Import saved server profiles (including pinned host keys, starting paths, and OS keyring
/// passwords) from PySFTP into ruStFTP.
pub fn import_pysftp_profiles(
    source_override: Option<&std::path::Path>,
    overwrite: bool,
) -> Result<PySftpImportReport> {
    let source_path = source_override
        .map(|p| p.to_path_buf())
        .unwrap_or_else(default_pysftp_profiles_path);

    if !source_path.is_file() {
        return Err(Error::Other(format!(
            "PySFTP profiles file not found: {}",
            source_path.display()
        )));
    }

    let text = fs::read_to_string(&source_path)?;
    let incoming: Vec<ConnectionProfile> = serde_json::from_str(&text)?;
    let mut existing = load_profiles()?;
    let mut report = PySftpImportReport {
        source_path,
        ..Default::default()
    };

    for prof in incoming {
        if prof.name.trim().is_empty() || prof.host.trim().is_empty() {
            continue;
        }
        let pos = existing.iter().position(|p| p.name == prof.name);
        match pos {
            Some(idx) if overwrite => {
                existing[idx] = prof.clone();
                report.updated += 1;
            }
            Some(_) => {
                report.skipped += 1;
                continue;
            }
            None => {
                existing.push(prof.clone());
                report.imported += 1;
            }
        }

        if let Some(pw) = read_pysftp_password(&prof.name) {
            if set_saved_password(&prof.name, &pw).is_ok() {
                report.credentials_migrated += 1;
            }
        }
    }

    save_profiles(&existing)?;
    Ok(report)
}
