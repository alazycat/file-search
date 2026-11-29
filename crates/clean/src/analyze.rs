//! Index-based analysis: biggest files, biggest directories, user-data hotspots.

use std::path::Path;

use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::Serialize;

use fs_core::index::Index;

use super::measure::{norm_prefix, under};

#[derive(Clone, Debug, Serialize)]
pub struct LargeFile {
    pub path: String,
    pub bytes: u64,
    pub mtime: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct DirUsage {
    pub path: String,
    pub bytes: u64,
    pub files: u64,
}

/// The `limit` biggest files of at least `min` bytes, largest first.
pub fn large_files(index: &Index, min: u64, limit: usize) -> Vec<LargeFile> {
    if limit == 0 || index.entries_len() == 0 {
        return Vec::new();
    }
    let mut found: Vec<(u64, u32)> = (0..index.entries_len())
        .into_par_iter()
        .filter_map(|i| {
            let entry = index.entry(i);
            (!entry.is_deleted() && !entry.is_dir() && entry.size >= min)
                .then_some((entry.size, i as u32))
        })
        .collect();
    if found.len() > limit {
        found.select_nth_unstable_by(limit, |a, b| b.0.cmp(&a.0));
        found.truncate(limit);
    }
    found.sort_unstable_by_key(|file| std::cmp::Reverse(file.0));
    found
        .into_iter()
        .map(|(bytes, i)| {
            let i = i as usize;
            LargeFile {
                path: index.path(i).to_string(),
                bytes,
                mtime: index.entry(i).mtime,
            }
        })
        .collect()
}

/// Aggregate file sizes by ancestor directory, `depth` components below the drive
/// (`1` -> `C:\Windows`, `2` -> `C:\Users\jin`).
pub fn top_dirs(index: &Index, depth: usize, limit: usize) -> Vec<DirUsage> {
    let mut map: FxHashMap<&str, (u64, u64)> = FxHashMap::default();
    for (i, path) in index.iter() {
        let entry = index.entry(i);
        if entry.is_dir() {
            continue;
        }
        let key = ancestor_key(path, depth.max(1));
        if key.is_empty() {
            continue;
        }
        let slot = map.entry(key).or_default();
        slot.0 += entry.size;
        slot.1 += 1;
    }
    let mut rows: Vec<DirUsage> = map
        .into_iter()
        .map(|(path, (bytes, files))| DirUsage {
            path: path.to_string(),
            bytes,
            files,
        })
        .collect();
    rows.sort_unstable_by_key(|row| std::cmp::Reverse(row.bytes));
    rows.truncate(limit);
    rows
}

/// `C:\a\b\c` -> `C:\a\b` for depth 2. Empty when there is nothing to group.
fn ancestor_key(path: &str, depth: usize) -> &str {
    if path.len() <= 3 {
        return "";
    }
    let bytes = path.as_bytes();
    let mut seps = 0usize;
    for (i, &b) in bytes.iter().enumerate().skip(3) {
        if b == b'\\' {
            seps += 1;
            if seps == depth {
                return &path[..i];
            }
        }
    }
    match path.rfind('\\') {
        Some(i) if i > 3 => &path[..i],
        _ => "",
    }
}

/// Per-application data directories that often dwarf the install itself.
pub fn data_dirs(index: &Index, limit: usize) -> Vec<DirUsage> {
    let mut roots: Vec<(String, usize)> = Vec::new();
    if let Ok(p) = std::env::var("LOCALAPPDATA") {
        roots.push((norm_prefix(&p), 5));
    }
    if let Ok(p) = std::env::var("APPDATA") {
        roots.push((norm_prefix(&p), 5));
    }
    if let Ok(p) = std::env::var("USERPROFILE") {
        roots.push((norm_prefix(&format!("{p}\\Documents")), 4));
        roots.push((norm_prefix(&p), 4));
    }
    // These aggregate rows are shown by their children instead.
    let mut aggregates: Vec<String> = Vec::new();
    if let Ok(home) = std::env::var("USERPROFILE") {
        for sub in [
            "AppData",
            r"AppData\Local",
            r"AppData\Roaming",
            r"AppData\LocalLow",
        ] {
            aggregates.push(norm_prefix(&format!("{home}\\{sub}")).to_ascii_lowercase());
        }
    }
    let mut seen: FxHashMap<String, ()> = FxHashMap::default();
    let mut rows: Vec<DirUsage> = Vec::new();
    for (root, depth) in roots {
        for row in top_dirs(index, depth, usize::MAX) {
            if row.path.eq_ignore_ascii_case(&root) || !under(&row.path, &root) {
                continue;
            }
            let key = row.path.to_ascii_lowercase();
            if aggregates.contains(&key) {
                continue;
            }
            if seen.insert(key, ()).is_some() {
                continue;
            }
            rows.push(row);
        }
    }
    rows.sort_unstable_by_key(|row| std::cmp::Reverse(row.bytes));
    rows.truncate(limit);
    rows
}

/// (total, free) bytes of the volume that contains `root`.
pub fn volume_space(root: &Path) -> (u64, u64) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let wide = wide(&root.to_string_lossy());
        let mut free_to_caller = 0u64;
        let mut total = 0u64;
        let mut free = 0u64;
        let ok = unsafe {
            GetDiskFreeSpaceExW(wide.as_ptr(), &mut free_to_caller, &mut total, &mut free)
        };
        if ok != 0 { (total, free) } else { (0, 0) }
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        (0, 0)
    }
}

/// `C:\Users\jin` -> `C:`; `\\?\C:\` -> `C:`.
pub fn volume_name(root: &Path) -> String {
    let text = root.to_string_lossy();
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    match text.find('\\') {
        Some(i) => text[..i].to_string(),
        None => text.to_string(),
    }
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs_core::index::{FLAG_DIR, Index};

    fn sample() -> Index {
        let mut index = Index::new();
        index.insert(r"C:\Windows\Temp\a.tmp", 100, 1, 0);
        index.insert(r"C:\Windows\Temp\b.tmp", 200, 1, 0);
        index.insert(r"C:\Windows\System32\kernel.dll", 900, 1, 0);
        index.insert(r"C:\Users\jin\Downloads\big.iso", 5000, 1, 0);
        index.insert(r"C:\Users\jin\AppData\Local\Temp\c.tmp", 300, 1, 0);
        index.insert(r"C:\Users\jin", 0, 1, FLAG_DIR);
        index.rebuild_lookup();
        index
    }

    #[test]
    fn largest_files_are_sorted_and_limited() {
        let index = sample();
        let top = large_files(&index, 0, 2);
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].path, r"C:\Users\jin\Downloads\big.iso");
        assert_eq!(top[1].bytes, 900);
        let none = large_files(&index, 10_000, 10);
        assert!(none.is_empty());
    }

    #[test]
    fn directories_aggregate_by_depth() {
        let index = sample();
        let rows = top_dirs(&index, 1, 10);
        let windows = rows.iter().find(|r| r.path == r"C:\Windows").unwrap();
        assert_eq!(windows.bytes, 1200);
        assert_eq!(windows.files, 3);

        let rows = top_dirs(&index, 2, 10);
        let user = rows.iter().find(|r| r.path == r"C:\Users\jin").unwrap();
        assert_eq!(user.bytes, 5300);
    }

    #[test]
    fn ancestor_keys() {
        assert_eq!(ancestor_key(r"C:\a\b\c", 1), r"C:\a");
        assert_eq!(ancestor_key(r"C:\a\b\c", 2), r"C:\a\b");
        assert_eq!(ancestor_key(r"C:\a\file.txt", 2), r"C:\a");
        assert_eq!(ancestor_key(r"C:\file.txt", 2), "");
    }

    #[test]
    fn volume_names() {
        assert_eq!(volume_name(Path::new(r"C:\")), "C:");
        assert_eq!(volume_name(Path::new(r"C:\Users")), "C:");
    }
}
