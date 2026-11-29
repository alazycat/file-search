//! Known cleanup locations ("junk"): temp files, update caches, browser caches,
//! developer caches, dumps and a few "don't touch" system files.
//!
//! Rules are declarative: `id`, display name, category, safety level and one or
//! more `%VAR%` paths that may contain `*`/`?` globs. A rule is only reported
//! when at least one of its paths exists, so the report is about this machine.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde::Serialize;

use super::measure::{DirSize, path_size};
use super::{Category, Safety};

pub struct JunkRule {
    pub id: &'static str,
    pub name: &'static str,
    pub category: Category,
    pub safety: Safety,
    pub paths: &'static [&'static str],
    pub note: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct JunkHit {
    pub id: String,
    pub name: String,
    pub category: Category,
    pub safety: Safety,
    pub bytes: u64,
    pub files: u64,
    /// Unreadable paths (usually: needs administrator).
    pub errors: u64,
    pub paths: Vec<String>,
    pub note: String,
}

impl JunkHit {
    pub fn needs_admin(&self) -> bool {
        self.bytes == 0 && self.errors > 0
    }
}

/// The rule table. Every entry is measured, none is deleted by this module.
pub fn rules() -> &'static [JunkRule] {
    &[
        JunkRule {
            id: "user_temp",
            name: "用户临时文件",
            category: Category::Temp,
            safety: Safety::Safe,
            paths: &["%TEMP%", "%LOCALAPPDATA%\\Temp"],
            note: "程序运行产生的临时文件，占用中的文件会被跳过",
        },
        JunkRule {
            id: "windows_temp",
            name: "Windows 临时文件",
            category: Category::Temp,
            safety: Safety::Safe,
            paths: &["%WINDIR%\\Temp"],
            note: "系统临时文件，需要管理员权限",
        },
        JunkRule {
            id: "windows_update",
            name: "Windows 更新缓存",
            category: Category::Update,
            safety: Safety::Safe,
            paths: &["%WINDIR%\\SoftwareDistribution\\Download"],
            note: "已下载的更新包；删除后需要时会重新下载，需要管理员权限",
        },
        JunkRule {
            id: "store_cache",
            name: "微软商店缓存",
            category: Category::Store,
            safety: Safety::Safe,
            paths: &["%LOCALAPPDATA%\\Microsoft\\Windows Store\\Cache"],
            note: "应用商店下载缓存，会自动重建",
        },
        JunkRule {
            id: "crash_dumps",
            name: "崩溃转储",
            category: Category::Dump,
            safety: Safety::Safe,
            paths: &[
                "%LOCALAPPDATA%\\CrashDumps",
                "%WINDIR%\\Minidump",
                "%WINDIR%\\LiveKernelReports",
            ],
            note: "程序/系统崩溃时的内存转储，可安全删除",
        },
        JunkRule {
            id: "browser_edge",
            name: "Edge 浏览器缓存",
            category: Category::Browser,
            safety: Safety::Safe,
            paths: &[
                "%LOCALAPPDATA%\\Microsoft\\Edge\\User Data\\*\\Cache",
                "%LOCALAPPDATA%\\Microsoft\\Edge\\User Data\\*\\Code Cache",
                "%LOCALAPPDATA%\\Microsoft\\Edge\\User Data\\*\\GPUCache",
                "%LOCALAPPDATA%\\Microsoft\\Edge\\User Data\\*\\Service Worker\\CacheStorage",
                "%LOCALAPPDATA%\\Microsoft\\Edge\\User Data\\*\\DawnCache",
                "%LOCALAPPDATA%\\Microsoft\\Edge\\User Data\\*\\GrShaderCache",
                "%LOCALAPPDATA%\\Microsoft\\Edge\\User Data\\*\\ShaderCache",
            ],
            note: "网页缓存/着色器缓存；登录状态与书签不受影响",
        },
        JunkRule {
            id: "browser_chrome",
            name: "Chrome 浏览器缓存",
            category: Category::Browser,
            safety: Safety::Safe,
            paths: &[
                "%LOCALAPPDATA%\\Google\\Chrome\\User Data\\*\\Cache",
                "%LOCALAPPDATA%\\Google\\Chrome\\User Data\\*\\Code Cache",
                "%LOCALAPPDATA%\\Google\\Chrome\\User Data\\*\\GPUCache",
                "%LOCALAPPDATA%\\Google\\Chrome\\User Data\\*\\Service Worker\\CacheStorage",
                "%LOCALAPPDATA%\\Google\\Chrome\\User Data\\*\\DawnCache",
                "%LOCALAPPDATA%\\Google\\Chrome\\User Data\\*\\GrShaderCache",
                "%LOCALAPPDATA%\\Google\\Chrome\\User Data\\*\\ShaderCache",
            ],
            note: "网页缓存/着色器缓存；登录状态与书签不受影响",
        },
        JunkRule {
            id: "browser_brave",
            name: "Brave 浏览器缓存",
            category: Category::Browser,
            safety: Safety::Safe,
            paths: &[
                "%LOCALAPPDATA%\\BraveSoftware\\Brave-Browser\\User Data\\*\\Cache",
                "%LOCALAPPDATA%\\BraveSoftware\\Brave-Browser\\User Data\\*\\Code Cache",
                "%LOCALAPPDATA%\\BraveSoftware\\Brave-Browser\\User Data\\*\\GPUCache",
            ],
            note: "网页缓存，可安全删除",
        },
        JunkRule {
            id: "browser_firefox",
            name: "Firefox 缓存",
            category: Category::Browser,
            safety: Safety::Safe,
            paths: &["%LOCALAPPDATA%\\Mozilla\\Firefox\\Profiles\\*\\cache2"],
            note: "网页缓存，可安全删除",
        },
        JunkRule {
            id: "teams_cache",
            name: "Teams 缓存",
            category: Category::AppCache,
            safety: Safety::Safe,
            paths: &[
                "%APPDATA%\\Microsoft\\Teams\\Cache",
                "%APPDATA%\\Microsoft\\Teams\\Code Cache",
                "%APPDATA%\\Microsoft\\Teams\\GPUCache",
            ],
            note: "聊天记录在云端，删除缓存不影响历史消息",
        },
        JunkRule {
            id: "delivery_optimization",
            name: "传递优化缓存",
            category: Category::Update,
            safety: Safety::Review,
            paths: &[
                "%WINDIR%\\ServiceProfiles\\NetworkService\\AppData\\Local\\Microsoft\\Windows\\DeliveryOptimization",
            ],
            note: "Windows 更新 P2P 缓存；删除后更新可能重新下载，需要管理员权限",
        },
        JunkRule {
            id: "thumbnails",
            name: "缩略图/图标缓存",
            category: Category::System,
            safety: Safety::Review,
            paths: &[
                "%LOCALAPPDATA%\\Microsoft\\Windows\\Explorer\\thumbcache_*.db",
                "%LOCALAPPDATA%\\Microsoft\\Windows\\Explorer\\iconcache_*.db",
            ],
            note: "删除后资源管理器会重建缩略图，首次浏览稍慢",
        },
        JunkRule {
            id: "prefetch",
            name: "预读取文件",
            category: Category::System,
            safety: Safety::Review,
            paths: &["%WINDIR%\\Prefetch"],
            note: "删除后程序首次启动稍慢，系统会自动重建，需要管理员权限",
        },
        JunkRule {
            id: "cbs_logs",
            name: "组件服务日志",
            category: Category::Dump,
            safety: Safety::Review,
            paths: &["%WINDIR%\\Logs\\CBS"],
            note: "系统组件安装日志，排障时有用，需要管理员权限",
        },
        JunkRule {
            id: "uwp_cache",
            name: "商店应用缓存",
            category: Category::Store,
            safety: Safety::Review,
            paths: &[
                "%LOCALAPPDATA%\\Packages\\*\\LocalCache",
                "%LOCALAPPDATA%\\Packages\\*\\TempState",
                "%LOCALAPPDATA%\\Packages\\*\\AC\\Temp",
            ],
            note: "UWP 应用的缓存；个别应用会清理自己的登录状态，请确认后删除",
        },
        JunkRule {
            id: "pip_cache",
            name: "pip 缓存",
            category: Category::DevCache,
            safety: Safety::Review,
            paths: &["%LOCALAPPDATA%\\pip\\Cache"],
            note: "Python 包缓存，删除后重装依赖需要重新下载",
        },
        JunkRule {
            id: "npm_cache",
            name: "npm 缓存",
            category: Category::DevCache,
            safety: Safety::Review,
            paths: &["%LOCALAPPDATA%\\npm-cache", "%APPDATA%\\npm-cache"],
            note: "npm 包缓存，删除后安装依赖需要重新下载",
        },
        JunkRule {
            id: "cargo_cache",
            name: "Cargo 缓存",
            category: Category::DevCache,
            safety: Safety::Review,
            paths: &[
                "%USERPROFILE%\\.cargo\\registry\\cache",
                "%USERPROFILE%\\.cargo\\registry\\src",
            ],
            note: "Rust 依赖缓存，删除后 cargo build 需要重新下载",
        },
        JunkRule {
            id: "nuget_cache",
            name: "NuGet 缓存",
            category: Category::DevCache,
            safety: Safety::Review,
            paths: &["%USERPROFILE%\\.nuget\\packages"],
            note: ".NET 依赖缓存，删除后还原项目需要重新下载",
        },
        JunkRule {
            id: "gradle_cache",
            name: "Gradle 缓存",
            category: Category::DevCache,
            safety: Safety::Review,
            paths: &["%USERPROFILE%\\.gradle\\caches"],
            note: "Java/Gradle 依赖缓存，删除后构建需要重新下载",
        },
        JunkRule {
            id: "maven_cache",
            name: "Maven 缓存",
            category: Category::DevCache,
            safety: Safety::Review,
            paths: &["%USERPROFILE%\\.m2\\repository"],
            note: "Java/Maven 依赖缓存，删除后构建需要重新下载",
        },
        JunkRule {
            id: "yarn_pnpm_cache",
            name: "Yarn/pnpm 缓存",
            category: Category::DevCache,
            safety: Safety::Review,
            paths: &["%LOCALAPPDATA%\\Yarn\\Cache", "%LOCALAPPDATA%\\pnpm-store"],
            note: "前端包缓存，删除后安装依赖需要重新下载",
        },
        JunkRule {
            id: "go_cache",
            name: "Go 构建缓存",
            category: Category::DevCache,
            safety: Safety::Review,
            paths: &["%LOCALAPPDATA%\\go-build"],
            note: "Go 编译缓存，删除后首次编译变慢",
        },
        JunkRule {
            id: "jetbrains_cache",
            name: "JetBrains 索引缓存",
            category: Category::DevCache,
            safety: Safety::Review,
            paths: &[
                "%LOCALAPPDATA%\\JetBrains\\*\\caches",
                "%LOCALAPPDATA%\\JetBrains\\*\\index",
            ],
            note: "IDE 索引缓存，删除后首次打开项目会重建索引",
        },
        JunkRule {
            id: "downloaded_installers",
            name: "已下载的安装包",
            category: Category::System,
            safety: Safety::Risky,
            paths: &["%LOCALAPPDATA%\\Downloaded Installations"],
            note: "某些程序的修复/卸载需要这些文件",
        },
        JunkRule {
            id: "installer_cache",
            name: "Windows Installer 缓存",
            category: Category::System,
            safety: Safety::Risky,
            paths: &["%WINDIR%\\Installer\\$PatchCache$"],
            note: "删除会导致程序修复/卸载失败，不建议清理",
        },
        JunkRule {
            id: "windows_old",
            name: "上一版 Windows",
            category: Category::System,
            safety: Safety::Risky,
            paths: &["%SystemDrive%\\Windows.old"],
            note: "回退系统的唯一途径；建议用「存储感知/磁盘清理」删除",
        },
        JunkRule {
            id: "memory_dump",
            name: "内存转储文件",
            category: Category::Dump,
            safety: Safety::Risky,
            paths: &["%WINDIR%\\MEMORY.DMP"],
            note: "蓝屏分析文件；不需要排查问题时可用「磁盘清理」删除",
        },
        JunkRule {
            id: "hiberfil",
            name: "休眠文件 (hiberfil.sys)",
            category: Category::System,
            safety: Safety::Risky,
            paths: &["%SystemDrive%\\hiberfil.sys"],
            note: "关闭休眠可释放：管理员执行 powercfg /h off（会同时关闭快速启动）",
        },
        JunkRule {
            id: "pagefile",
            name: "页面文件 (pagefile.sys)",
            category: Category::System,
            safety: Safety::Risky,
            paths: &["%SystemDrive%\\pagefile.sys", "%SystemDrive%\\swapfile.sys"],
            note: "系统内存交换文件，不建议删除；可在系统属性里调整大小或换盘",
        },
        JunkRule {
            id: "wechat_files",
            name: "微信聊天文件",
            category: Category::AppCache,
            safety: Safety::Risky,
            paths: &["%USERPROFILE%\\Documents\\WeChat Files"],
            note: "包含聊天记录/图片/文件，删除不可恢复；请在微信内清理缓存",
        },
        JunkRule {
            id: "qq_files",
            name: "QQ 聊天文件",
            category: Category::AppCache,
            safety: Safety::Risky,
            paths: &["%USERPROFILE%\\Documents\\Tencent Files"],
            note: "包含聊天记录/接收的文件，删除不可恢复",
        },
        JunkRule {
            id: "docker_data",
            name: "Docker 数据",
            category: Category::AppCache,
            safety: Safety::Risky,
            paths: &["%LOCALAPPDATA%\\Docker\\wsl"],
            note: "包含镜像与容器，删除会丢失容器数据；请用 docker system prune",
        },
    ]
}

/// Measure every rule; hits with no existing path are omitted.
pub fn scan(roots: &[PathBuf]) -> Vec<JunkHit> {
    let mut hits: Vec<JunkHit> = rules().par_iter().filter_map(measure_rule).collect();
    if let Some(hit) = recycle_bin(roots) {
        hits.push(hit);
    }
    hits.sort_by(|a, b| a.safety.cmp(&b.safety).then(b.bytes.cmp(&a.bytes)));
    hits
}

fn measure_rule(rule: &JunkRule) -> Option<JunkHit> {
    let mut paths: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for pattern in rule.paths {
        for path in expand_pattern(pattern) {
            let key = path.to_string_lossy().to_ascii_lowercase();
            if seen.insert(key) {
                paths.push(path.to_string_lossy().into_owned());
            }
        }
    }
    if paths.is_empty() {
        return None;
    }
    let mut size = DirSize::default();
    for path in &paths {
        size.merge(path_size(Path::new(path)));
    }
    Some(JunkHit {
        id: rule.id.to_string(),
        name: rule.name.to_string(),
        category: rule.category,
        safety: rule.safety,
        bytes: size.bytes,
        files: size.files,
        errors: size.errors,
        paths,
        note: rule.note.to_string(),
    })
}

/// Expand `%VARS%` and `*`/`?` components, returning only existing paths.
pub fn expand_pattern(pattern: &str) -> Vec<PathBuf> {
    let Some(expanded) = expand_env(pattern) else {
        return Vec::new();
    };
    let mut parts = expanded.split('\\');
    let Some(first) = parts.next() else {
        return Vec::new();
    };
    let mut bases = vec![first.to_string()];
    for part in parts {
        if part.is_empty() {
            continue;
        }
        if part.contains(['*', '?']) {
            let mut next = Vec::new();
            for base in &bases {
                let dir = if base.ends_with(':') {
                    format!("{base}\\")
                } else {
                    base.clone()
                };
                let Ok(rd) = fs::read_dir(&dir) else {
                    continue;
                };
                for entry in rd.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if glob_match(&name, part) {
                        next.push(format!("{}\\{name}", base.trim_end_matches('\\')));
                    }
                }
            }
            bases = next;
        } else {
            for base in &mut bases {
                base.push('\\');
                base.push_str(part);
            }
        }
        if bases.is_empty() {
            break;
        }
        if bases.len() > 512 {
            bases.truncate(512);
        }
    }
    bases
        .into_iter()
        .map(PathBuf::from)
        .filter(|p| p.symlink_metadata().is_ok())
        .collect()
}

fn expand_env(pattern: &str) -> Option<String> {
    let mut out = String::with_capacity(pattern.len());
    let mut rest = pattern;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let end = after.find('%')?;
        let name = &after[..end];
        let value = std::env::var(name).ok()?;
        out.push_str(value.trim_end_matches('\\'));
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Some(out)
}

/// Case-insensitive shell-style match (`*`, `?`), for a single component.
pub fn glob_match(name: &str, pattern: &str) -> bool {
    let name: Vec<char> = name.chars().flat_map(char::to_lowercase).collect();
    let pattern: Vec<char> = pattern.chars().flat_map(char::to_lowercase).collect();
    let (mut ni, mut pi) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ni < name.len() {
        if pi < pattern.len() && (pattern[pi] == '?' || pattern[pi] == name[ni]) {
            ni += 1;
            pi += 1;
        } else if pi < pattern.len() && pattern[pi] == '*' {
            star = Some(pi);
            mark = ni;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '*' {
        pi += 1;
    }
    pi == pattern.len()
}

/// Size of the recycle bin on every analysed volume.
fn recycle_bin(roots: &[PathBuf]) -> Option<JunkHit> {
    let mut bytes = 0u64;
    let mut items = 0u64;
    let mut paths = Vec::new();
    for root in roots {
        let name = super::analyze::volume_name(root);
        let volume = format!("{name}\\");
        let (size, count) = recycle_bin_size(&volume);
        if count > 0 {
            bytes += size;
            items += count;
            paths.push(volume);
        }
    }
    (items > 0).then(|| JunkHit {
        id: "recycle_bin".to_string(),
        name: "回收站".to_string(),
        category: Category::Recycle,
        safety: Safety::Safe,
        bytes,
        files: items,
        errors: 0,
        paths,
        note: "清空回收站即可释放；删除前请确认里面没有需要的文件".to_string(),
    })
}

#[cfg(windows)]
fn recycle_bin_size(volume: &str) -> (u64, u64) {
    use windows_sys::Win32::UI::Shell::{SHQUERYRBINFO, SHQueryRecycleBinW};
    let wide: Vec<u16> = volume.encode_utf16().chain(std::iter::once(0)).collect();
    let mut info: SHQUERYRBINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHQUERYRBINFO>() as u32;
    let hr = unsafe { SHQueryRecycleBinW(wide.as_ptr(), &mut info) };
    if hr < 0 {
        return (0, 0);
    }
    (info.i64Size.max(0) as u64, info.i64NumItems.max(0) as u64)
}

#[cfg(not(windows))]
fn recycle_bin_size(_volume: &str) -> (u64, u64) {
    (0, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob_match("thumbcache_256.db", "thumbcache_*.db"));
        assert!(glob_match("THUMBCACHE_256.DB", "thumbcache_*.db"));
        assert!(glob_match("Default", "*"));
        assert!(glob_match("Profile 1", "Profile ?"));
        assert!(!glob_match("Profile 12", "Profile ?"));
        assert!(!glob_match("Cache", "cache2"));
        assert!(glob_match("aaab", "a*b"));
        assert!(glob_match("ab", "a**b"));
    }

    #[test]
    fn env_expansion() {
        let windir = expand_env("%WINDIR%\\Temp").unwrap();
        assert!(!windir.contains('%'));
        assert!(windir.to_lowercase().ends_with("\\temp"));
        assert_eq!(expand_env("%NO_SUCH_VAR_XYZ%\\x"), None);
    }

    #[test]
    fn expands_wildcards_on_disk() {
        let base = std::env::temp_dir().join(format!("fs-junk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("profiles/A/cache")).unwrap();
        fs::create_dir_all(base.join("profiles/B/cache")).unwrap();
        let pattern = format!("{}\\profiles\\*\\cache", base.display());
        let found = expand_pattern(&pattern);
        assert_eq!(found.len(), 2);
        let none = format!("{}\\profiles\\*\\missing", base.display());
        assert!(expand_pattern(&none).is_empty());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn rules_are_unique_and_well_formed() {
        let mut ids = HashSet::new();
        for rule in rules() {
            assert!(ids.insert(rule.id), "duplicate rule id {}", rule.id);
            assert!(!rule.paths.is_empty(), "{} has no paths", rule.id);
            assert!(!rule.note.is_empty(), "{} has no note", rule.id);
            for path in rule.paths {
                assert!(
                    path.starts_with('%') || path.starts_with("C:"),
                    "{}: path must be absolute: {path}",
                    rule.id
                );
            }
        }
    }
}
