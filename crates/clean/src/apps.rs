//! Installed-software inventory: uninstall registry entries + real on-disk size.
//!
//! The registry gives us the install location; the in-memory index turns that
//! into an accurate size in milliseconds. When a location is missing or lives on
//! a volume that was not indexed, we fall back to the registry's `EstimatedSize`
//! and say so.

use std::collections::HashSet;

use serde::Serialize;

use fs_core::index::Index;

use super::measure::{index_prefix_sizes, norm_prefix};

#[derive(Clone, Debug, Serialize)]
pub struct AppUsage {
    pub name: String,
    pub version: String,
    pub publisher: String,
    pub location: String,
    /// Bytes measured on disk (0 when the location is unknown/unindexed).
    pub bytes: u64,
    /// `EstimatedSize` from the uninstall key, in bytes.
    pub estimated_bytes: u64,
    /// Size of user-data directories that are known to belong to this app.
    pub data_bytes: u64,
    pub data_paths: Vec<String>,
}

impl AppUsage {
    /// Measured size when available, otherwise the registry estimate.
    pub fn effective_bytes(&self) -> u64 {
        if self.bytes > 0 {
            self.bytes
        } else {
            self.estimated_bytes
        }
    }

    pub fn total_bytes(&self) -> u64 {
        self.effective_bytes() + self.data_bytes
    }

    /// True when `bytes` came from the registry instead of the index.
    pub fn size_is_estimate(&self) -> bool {
        self.bytes == 0 && self.estimated_bytes > 0
    }
}

/// Best-known user-data locations, keyed by the normalised display name.
/// Only used for measurement, never for deletion.
const DATA_HINTS: &[(&str, &[&str])] = &[
    (
        "visualstudiocode",
        &["%APPDATA%\\Code", "%USERPROFILE%\\.vscode"],
    ),
    (
        "googlechrome",
        &["%LOCALAPPDATA%\\Google\\Chrome\\User Data"],
    ),
    (
        "microsoftedge",
        &["%LOCALAPPDATA%\\Microsoft\\Edge\\User Data"],
    ),
    (
        "dockerdesktop",
        &["%APPDATA%\\Docker", "%LOCALAPPDATA%\\Docker"],
    ),
    (
        "wechat",
        &[
            "%USERPROFILE%\\Documents\\WeChat Files",
            "%APPDATA%\\Tencent\\WeChat",
        ],
    ),
    ("微信", &["%USERPROFILE%\\Documents\\WeChat Files"]),
    ("qq", &["%USERPROFILE%\\Documents\\Tencent Files"]),
    ("telegramdesktop", &["%APPDATA%\\Telegram Desktop"]),
    ("discord", &["%APPDATA%\\discord"]),
    ("slack", &["%APPDATA%\\Slack"]),
    ("obsstudio", &["%APPDATA%\\obs-studio"]),
    ("wps", &["%APPDATA%\\kingsoft", "%LOCALAPPDATA%\\Kingsoft"]),
    ("microsoftteams", &["%APPDATA%\\Microsoft\\Teams"]),
    (
        "spotify",
        &["%APPDATA%\\Spotify", "%LOCALAPPDATA%\\Spotify"],
    ),
];

pub fn installed(index: &Index, limit: usize) -> Vec<AppUsage> {
    let mut apps = raw_entries();
    if apps.is_empty() {
        return Vec::new();
    }

    // Measure install locations in one parallel pass over the index.
    let prefixes: Vec<String> = apps
        .iter()
        .map(|app| {
            if app.location.is_empty() {
                String::new()
            } else {
                norm_prefix(&app.location)
            }
        })
        .collect();
    let non_empty: Vec<String> = prefixes.iter().filter(|p| !p.is_empty()).cloned().collect();
    let sizes = index_prefix_sizes(index, &non_empty);
    let mut measured = vec![(0u64, 0u64); prefixes.len()];
    let mut cursor = 0usize;
    for (i, prefix) in prefixes.iter().enumerate() {
        if !prefix.is_empty() {
            measured[i] = sizes[cursor];
            cursor += 1;
        }
    }
    for (app, (bytes, _)) in apps.iter_mut().zip(measured) {
        app.bytes = bytes;
    }

    // Attach user-data directories (deduplicated across apps).
    let mut used: HashSet<String> = HashSet::new();
    let mut wanted: Vec<(usize, Vec<String>)> = Vec::new();
    let mut all_prefixes: Vec<String> = Vec::new();
    for (i, app) in apps.iter().enumerate() {
        let mut list = Vec::new();
        for path in data_hints(&app.name) {
            if !used.insert(path.to_ascii_lowercase()) {
                continue;
            }
            list.push(norm_prefix(&path));
        }
        if !list.is_empty() {
            all_prefixes.extend(list.iter().cloned());
            wanted.push((i, list));
        }
    }
    if !all_prefixes.is_empty() {
        let sums = index_prefix_sizes(index, &all_prefixes);
        let mut cursor = 0usize;
        for (i, list) in wanted {
            let mut bytes = 0u64;
            let mut paths = Vec::new();
            for prefix in &list {
                let (size, files) = sums[cursor];
                cursor += 1;
                if files > 0 {
                    bytes += size;
                    paths.push(prefix.clone());
                }
            }
            apps[i].data_bytes = bytes;
            apps[i].data_paths = paths;
        }
    }

    // The same program is often registered in both the 32- and 64-bit views.
    let mut seen: HashSet<(String, String)> = HashSet::new();
    apps.retain(|app| {
        let key = (app.name.to_lowercase(), app.location.to_ascii_lowercase());
        seen.insert(key)
    });
    apps.sort_by_key(|app| std::cmp::Reverse(app.bytes + app.data_bytes));
    apps.truncate(limit);
    apps.into_iter()
        .map(|app| AppUsage {
            name: app.name,
            version: app.version,
            publisher: app.publisher,
            location: app.location,
            bytes: app.bytes,
            estimated_bytes: app.estimated_bytes,
            data_bytes: app.data_bytes,
            data_paths: app.data_paths,
        })
        .collect()
}

fn data_hints(name: &str) -> Vec<String> {
    let key = normalize(name);
    let mut out = Vec::new();
    for (hint, paths) in DATA_HINTS {
        if key.contains(hint) {
            for path in *paths {
                if let Some(path) = expand_env(path)
                    && std::path::Path::new(&path).is_dir()
                {
                    out.push(path);
                }
            }
        }
    }
    out
}

fn expand_env(pattern: &str) -> Option<String> {
    let mut out = String::with_capacity(pattern.len());
    let mut rest = pattern;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after.find('%')?;
        let name = &after[..end];
        match std::env::var(name) {
            Ok(value) => out.push_str(value.trim_end_matches('\\')),
            Err(_) => return None,
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

fn normalize(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Raw rows from the three uninstall registry views.
struct RawApp {
    name: String,
    version: String,
    publisher: String,
    location: String,
    estimated_bytes: u64,
    bytes: u64,
    data_bytes: u64,
    data_paths: Vec<String>,
}

#[cfg(windows)]
fn raw_entries() -> Vec<RawApp> {
    use winreg::RegKey;
    use winreg::enums::{
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
    };

    const UNINSTALL: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall";
    let mut apps = Vec::new();
    let views = [
        (HKEY_LOCAL_MACHINE, KEY_READ | KEY_WOW64_64KEY),
        (HKEY_LOCAL_MACHINE, KEY_READ | KEY_WOW64_32KEY),
        (HKEY_CURRENT_USER, KEY_READ),
    ];
    for (hive, flags) in views {
        let Ok(root) = RegKey::predef(hive).open_subkey_with_flags(UNINSTALL, flags) else {
            continue;
        };
        for key_name in root.enum_keys().flatten() {
            let Ok(key) = root.open_subkey(&key_name) else {
                continue;
            };
            // Updates, hotfixes and child components are not separate apps.
            if key.get_value::<u32, _>("SystemComponent").unwrap_or(0) == 1 {
                continue;
            }
            if key
                .get_value::<String, _>("ParentKeyName")
                .is_ok_and(|p| !p.trim().is_empty())
            {
                continue;
            }
            let release = key
                .get_value::<String, _>("ReleaseType")
                .unwrap_or_default()
                .to_lowercase();
            if release.contains("update") || release.contains("hotfix") {
                continue;
            }
            let name = key
                .get_value::<String, _>("DisplayName")
                .unwrap_or_default()
                .trim()
                .to_string();
            if name.is_empty() || is_obviously_not_an_app(&name) {
                continue;
            }
            let version = key
                .get_value::<String, _>("DisplayVersion")
                .unwrap_or_default();
            let publisher = key.get_value::<String, _>("Publisher").unwrap_or_default();
            let mut location = key
                .get_value::<String, _>("InstallLocation")
                .unwrap_or_default();
            location = clean_location(&location).unwrap_or_default();
            if location.is_empty()
                && let Ok(icon) = key.get_value::<String, _>("DisplayIcon")
            {
                location = location_from_icon(&icon).unwrap_or_default();
            }
            let estimated_bytes = estimated_size(&key);
            apps.push(RawApp {
                name,
                version,
                publisher,
                location,
                estimated_bytes,
                bytes: 0,
                data_bytes: 0,
                data_paths: Vec::new(),
            });
        }
    }
    apps
}

#[cfg(not(windows))]
fn raw_entries() -> Vec<RawApp> {
    Vec::new()
}

#[cfg(windows)]
fn estimated_size(key: &winreg::RegKey) -> u64 {
    use winreg::enums::{REG_DWORD, REG_QWORD};
    let Ok(value) = key.get_raw_value("EstimatedSize") else {
        return 0;
    };
    let kb = match value.bytes.len() {
        4 if value.vtype == REG_DWORD => {
            u32::from_le_bytes(value.bytes[..4].try_into().unwrap()) as u64
        }
        8 if value.vtype == REG_QWORD => u64::from_le_bytes(value.bytes[..8].try_into().unwrap()),
        _ => 0,
    };
    kb * 1024
}

fn is_obviously_not_an_app(name: &str) -> bool {
    let lower = name.to_lowercase();
    if lower.starts_with("update for")
        || lower.starts_with("security update")
        || lower.starts_with("hotfix for")
    {
        return true;
    }
    // "KB5031234" style update ids.
    let trimmed = lower.trim_start_matches("kb");
    trimmed.len() >= 6
        && trimmed.len() != lower.len()
        && trimmed.starts_with(|c: char| c.is_ascii_digit())
}

/// Strip quotes and trailing separators from a registry path.
fn clean_location(raw: &str) -> Option<String> {
    let mut value = raw.trim().trim_matches('"').trim();
    while value.ends_with('\\') && value.len() > 3 {
        value = value[..value.len() - 1].trim_end();
    }
    if value.is_empty() || value.len() < 3 {
        return None;
    }
    Some(value.to_string())
}

/// `"C:\App\app.exe",0` -> `C:\App`.
fn location_from_icon(icon: &str) -> Option<String> {
    let icon = icon.trim().trim_matches('"');
    let path = match icon.rsplit_once(',') {
        Some((head, tail)) if tail.trim().parse::<i32>().is_ok() => head.trim(),
        _ => icon,
    };
    let path = path.trim_matches('"');
    let lower = path.to_lowercase();
    for suffix in [".exe", ".ico", ".dll"] {
        if lower.ends_with(suffix) {
            let parent = path.rsplit_once('\\')?.0;
            if parent.to_lowercase().contains(r"\windows\installer\") {
                return None;
            }
            return clean_location(parent);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations_are_cleaned() {
        assert_eq!(
            clean_location(r#""C:\Program Files\App\\"#).as_deref(),
            Some(r#"C:\Program Files\App"#)
        );
        assert_eq!(clean_location("  "), None);
        assert_eq!(clean_location("C:\\").as_deref(), Some("C:\\"));
    }

    #[test]
    fn icons_map_to_install_dirs() {
        assert_eq!(
            location_from_icon(r#""C:\Program Files\Foo\foo.exe",0"#).as_deref(),
            Some(r#"C:\Program Files\Foo"#)
        );
        assert_eq!(
            location_from_icon(r"C:\Program Files\Foo\unins000.exe").as_deref(),
            Some(r"C:\Program Files\Foo")
        );
        assert_eq!(
            location_from_icon(r"C:\Windows\Installer\{abc}\icon.exe"),
            None
        );
    }

    #[test]
    fn update_entries_are_filtered() {
        assert!(is_obviously_not_an_app("Update for Microsoft Edge"));
        assert!(is_obviously_not_an_app("Security Update for Windows"));
        assert!(is_obviously_not_an_app("KB5031234"));
        assert!(!is_obviously_not_an_app("Visual Studio Code"));
        assert!(!is_obviously_not_an_app("KBoom"));
    }

    #[test]
    fn names_are_normalised() {
        assert_eq!(
            normalize("Microsoft Visual Studio Code"),
            "microsoftvisualstudiocode"
        );
        assert_eq!(normalize("微信 (WeChat)"), "微信wechat");
    }
}
