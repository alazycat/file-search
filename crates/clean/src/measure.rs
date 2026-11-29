//! Size measurement: directory walks (for junk locations) and O(1)-ish prefix
//! sums over the in-memory index (for installed software).

use std::fs;
use std::path::Path;

use rayon::prelude::*;

/// Aggregated size of a directory tree.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirSize {
    pub bytes: u64,
    pub files: u64,
    pub dirs: u64,
    /// Entries that could not be read (permissions, I/O errors).
    pub errors: u64,
    /// Reparse points (junctions/symlinks) that were not followed.
    pub skipped: u64,
}

impl DirSize {
    pub fn merge(&mut self, other: DirSize) {
        self.bytes += other.bytes;
        self.files += other.files;
        self.dirs += other.dirs;
        self.errors += other.errors;
        self.skipped += other.skipped;
    }
}

/// Size of a path: walks directories, stats files.
pub fn path_size(path: &Path) -> DirSize {
    match fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_symlink() => DirSize {
            skipped: 1,
            ..DirSize::default()
        },
        Ok(md) if md.is_dir() => dir_size(path),
        Ok(md) => DirSize {
            bytes: md.len(),
            files: 1,
            ..DirSize::default()
        },
        Err(_) => DirSize {
            errors: 1,
            ..DirSize::default()
        },
    }
}

/// Recursively sum a directory. Reparse points are never followed, so junctions
/// cannot make us count the same file twice or walk into another volume.
pub fn dir_size(path: &Path) -> DirSize {
    dir_size_at(path, 0)
}

fn dir_size_at(path: &Path, depth: usize) -> DirSize {
    if depth > 64 {
        return DirSize {
            errors: 1,
            ..DirSize::default()
        };
    }
    let Ok(rd) = fs::read_dir(path) else {
        return DirSize {
            errors: 1,
            ..DirSize::default()
        };
    };
    let entries: Vec<fs::DirEntry> = rd.filter_map(|e| e.ok()).collect();
    entries
        .par_iter()
        .map(|entry| {
            let Ok(ft) = entry.file_type() else {
                return DirSize {
                    errors: 1,
                    ..DirSize::default()
                };
            };
            if ft.is_symlink() {
                return DirSize {
                    skipped: 1,
                    ..DirSize::default()
                };
            }
            if ft.is_dir() {
                let mut size = dir_size_at(&entry.path(), depth + 1);
                size.dirs += 1;
                return size;
            }
            match entry.metadata() {
                Ok(md) => DirSize {
                    bytes: md.len(),
                    files: 1,
                    ..DirSize::default()
                },
                Err(_) => DirSize {
                    errors: 1,
                    ..DirSize::default()
                },
            }
        })
        .reduce(DirSize::default, |mut acc, part| {
            acc.merge(part);
            acc
        })
}

/// Normalise a path prefix: `c:/x/` -> `C:\x`. Drive roots keep the trailing `\`.
pub fn norm_prefix(prefix: &str) -> String {
    let mut p = prefix.trim().replace('/', "\\");
    while p.len() > 3 && p.ends_with('\\') {
        p.pop();
    }
    if p.ends_with(':') {
        p.push('\\');
    }
    p
}

/// True if `path` is `prefix` itself or lies below it (ASCII case-insensitive).
pub fn under(path: &str, prefix: &str) -> bool {
    if path.len() < prefix.len() {
        return false;
    }
    if !path.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes()) {
        return false;
    }
    if prefix.ends_with('\\') || path.len() == prefix.len() {
        return true;
    }
    path.as_bytes()[prefix.len()] == b'\\'
}

/// Sum sizes of all files under each prefix, in one parallel pass over the index.
pub fn index_prefix_sizes(index: &fs_core::index::Index, prefixes: &[String]) -> Vec<(u64, u64)> {
    let len = index.entries_len();
    let mut totals = vec![(0u64, 0u64); prefixes.len()];
    if prefixes.is_empty() || len == 0 {
        return totals;
    }
    const CHUNK: usize = 1 << 16;
    let starts: Vec<usize> = (0..len).step_by(CHUNK).collect();
    let partials: Vec<Vec<(u64, u64)>> = starts
        .par_iter()
        .map(|&start| {
            let mut local = vec![(0u64, 0u64); prefixes.len()];
            let end = (start + CHUNK).min(len);
            for i in start..end {
                let entry = index.entry(i);
                if entry.is_deleted() || entry.is_dir() {
                    continue;
                }
                let path = index.path(i);
                for (slot, prefix) in local.iter_mut().zip(prefixes) {
                    if under(path, prefix) {
                        slot.0 += entry.size;
                        slot.1 += 1;
                    }
                }
            }
            local
        })
        .collect();
    for part in partials {
        for (total, local) in totals.iter_mut().zip(part) {
            total.0 += local.0;
            total.1 += local.1;
        }
    }
    totals
}

pub fn index_prefix_size(index: &fs_core::index::Index, prefix: &str) -> (u64, u64) {
    index_prefix_sizes(index, &[norm_prefix(prefix)])[0]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("fs-clean-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn measures_nested_dirs() {
        let dir = temp_dir("size");
        fs::create_dir_all(dir.join("a/b")).unwrap();
        fs::write(dir.join("a/one.txt"), vec![0u8; 100]).unwrap();
        fs::write(dir.join("a/b/two.txt"), vec![0u8; 250]).unwrap();
        fs::write(dir.join("three.txt"), vec![0u8; 50]).unwrap();

        let size = dir_size(&dir);
        assert_eq!(size.bytes, 400);
        assert_eq!(size.files, 3);
        assert_eq!(size.dirs, 2);
        assert_eq!(size.errors, 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_path_counts_one_error() {
        let size = path_size(Path::new(r"Z:\definitely\not\here"));
        assert_eq!(size.errors, 1);
        assert_eq!(size.bytes, 0);
    }

    #[test]
    fn prefix_normalisation() {
        assert_eq!(norm_prefix("c:/Windows/"), r"c:\Windows");
        assert_eq!(norm_prefix(r"C:\"), r"C:\");
        assert_eq!(norm_prefix("C:"), r"C:\");
    }

    #[test]
    fn prefix_boundaries() {
        assert!(under(r"C:\Windows\Temp", r"C:\Windows"));
        assert!(under(r"c:\windows\Temp", r"C:\Windows"));
        assert!(under(r"C:\Windows", r"C:\Windows"));
        assert!(!under(r"C:\WindowsApps\x", r"C:\Windows"));
        assert!(under(r"C:\Windows\System32", r"C:\"));
        assert!(!under(r"D:\Windows", r"C:\"));
    }
}
