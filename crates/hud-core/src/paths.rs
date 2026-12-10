use std::path::PathBuf;

pub fn directories_base() -> PathBuf {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME");
    home.map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    let base = directories_base()
        .join("Library")
        .join("Application Support");
    #[cfg(not(target_os = "macos"))]
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(directories_base);
    base.join("magpie-hud").join("config.json")
}

pub fn magpie_models_cache_path() -> PathBuf {
    #[cfg(not(windows))]
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("magpie").join("models.json");
    }
    directories_base()
        .join(".cache")
        .join("magpie")
        .join("models.json")
}
pub fn local_timezone() -> String {
    if let Some(tz) = std::env::var("TZ")
        .ok()
        .map(|value| value.trim().to_string())
    {
        if is_iana_name(&tz) {
            return tz;
        }
    }
    iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".to_string())
}

fn is_iana_name(value: &str) -> bool {
    if value.len() < 3 || !value.contains('/') {
        return false;
    }
    if value.starts_with('/') || value.ends_with('/') || value.contains("//") {
        return false;
    }
    value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '/'))
}
