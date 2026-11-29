//! In-memory file index.
//!
//! Paths are stored once (original case) plus a lowercase copy of just the file
//! name. Path matching lowercases on the fly (SIMD byte search for ASCII), which
//! makes the index roughly 30% smaller than keeping a lowercased copy of every
//! full path.

use std::ffi::OsStr;
use std::hash::Hasher;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHasher};

pub const FLAG_DIR: u8 = 1 << 0;
pub const FLAG_HIDDEN: u8 = 1 << 1;
pub const FLAG_DELETED: u8 = 1 << 2;

/// One file or directory. 48 bytes (was 40, +8 for pinyin support).
/// Cache-friendly for whole-index scans; fits exactly two entries in a 128-byte SIMD lane.
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub size: u64,
    /// NTFS file reference (record number | sequence << 48); 0 for walker entries.
    pub frn: u64,
    /// Modification time, seconds since the Unix epoch.
    pub mtime: u32,
    /// Byte offset of the path in the path arena (also valid in the lowercase arena).
    pub path_off: u32,
    /// Byte length of the path.
    pub path_len: u32,
    /// Offset of the file name, relative to `path_off`.
    pub name_off: u32,
    /// Byte offset of the lowercased file name in the `lower_names` arena.
    pub lower_name_off: u32,
    /// Byte offset of the pinyin initials string in the `pinyin_initials` arena.
    pub pinyin_off: u32,
    /// Byte length of the pinyin initials (0 when the name has no transliterable characters).
    pub pinyin_len: u16,
    pub flags: u8,
    _pad: u8,
}

impl Entry {
    #[inline]
    pub fn is_dir(&self) -> bool {
        self.flags & FLAG_DIR != 0
    }

    #[inline]
    pub fn is_hidden(&self) -> bool {
        self.flags & FLAG_HIDDEN != 0
    }

    #[inline]
    pub fn is_deleted(&self) -> bool {
        self.flags & FLAG_DELETED != 0
    }

    pub fn path_range(&self) -> std::ops::Range<usize> {
        self.path_off as usize..(self.path_off + self.path_len) as usize
    }
}

/// How an index was produced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IndexSource {
    /// Classic directory walk (works without administrator rights).
    #[default]
    Walker,
    /// Parsed from the NTFS Master File Table.
    Mft,
    /// Some volumes came from the MFT, others from a directory walk.
    Mixed,
}

/// Position in a volume's USN change journal at scan time. Used to skip a
/// rescan when nothing has changed on the volume since.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalMark {
    pub volume: char,
    pub journal_id: u64,
    pub next_usn: i64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct WalkStats {
    pub scanned: usize,
    pub dirs: usize,
    pub skipped: usize,
    pub errors: usize,
    pub elapsed: Duration,
}

/// Default pruning: directories that never contain anything a user searches for.
const SKIP_DIR_NAMES: &[&str] = &[
    "$recycle.bin",
    "system volume information",
    "$winreagent",
    "config.msi",
    "$windows.~bt",
    "$windows.~ws",
    "recovery",
];

#[derive(Clone, Debug)]
pub struct BuildOptions {
    /// Prune OS/vendor caches that generate noise (`WinSxS`, `servicing`, ...).
    pub skip_system_dirs: bool,
    /// Extra absolute path prefixes to prune, e.g. `D:\games\cache`.
    pub excludes: Vec<String>,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            skip_system_dirs: true,
            excludes: Vec::new(),
        }
    }
}

pub struct Index {
    /// Original-case paths, `\`-separated, concatenated.
    paths: String,
    /// Lowercased file names (same byte length as the original name).
    lower_names: String,
    /// Pinyin initials of every file name, concatenated. One ASCII byte per initial.
    /// Offsets in `Entry.pinyin_off` point into here.
    pinyin_initials: String,
    pub(crate) entries: Vec<Entry>,
    /// hash(lowercase path) -> entry index, for O(1) updates from the file watcher.
    lookup: FxHashMap<u64, u32>,
    dead: usize,
    pub roots: Vec<std::path::PathBuf>,
    pub built_at: SystemTime,
    pub build_time: Duration,
    pub source: IndexSource,
    /// One mark per MFT-scanned volume.
    pub journal: Vec<JournalMark>,
    /// Identity of the base snapshot this index was loaded from / saved as.
    /// Delta blocks are only applied to a matching base; 0 means "not saved".
    pub snapshot_id: u64,
}

impl Default for Index {
    fn default() -> Self {
        Self::new()
    }
}

impl Index {
    pub fn new() -> Self {
        Self {
            paths: String::new(),
            lower_names: String::new(),
            pinyin_initials: String::new(),
            entries: Vec::new(),
            lookup: FxHashMap::default(),
            dead: 0,
            roots: Vec::new(),
            built_at: SystemTime::now(),
            build_time: Duration::ZERO,
            source: IndexSource::Walker,
            journal: Vec::new(),
            snapshot_id: 0,
        }
    }

    pub fn with_capacity(bytes: usize, entries: usize) -> Self {
        Self {
            paths: String::with_capacity(bytes),
            // File names are a small fraction of the path text.
            lower_names: String::with_capacity(bytes / 4),
            // Pinyin initials are even shorter (one byte per Chinese char).
            pinyin_initials: String::with_capacity(bytes / 8),
            entries: Vec::with_capacity(entries),
            lookup: FxHashMap::with_capacity_and_hasher(entries, Default::default()),
            dead: 0,
            roots: Vec::new(),
            built_at: SystemTime::now(),
            build_time: Duration::ZERO,
            source: IndexSource::Walker,
            journal: Vec::new(),
            snapshot_id: 0,
        }
    }

    /// Number of live (non-deleted) entries.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len() - self.dead
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn dead(&self) -> usize {
        self.dead
    }

    /// Number of entry slots, including deleted (tombstoned) ones.
    #[inline]
    pub fn entries_len(&self) -> usize {
        self.entries.len()
    }

    /// Approximate memory footprint in bytes.
    pub fn memory_bytes(&self) -> usize {
        self.paths.len()
            + self.lower_names.len()
            + self.pinyin_initials.len()
            + self.entries.capacity() * size_of::<Entry>()
            + self.lookup.capacity() * (size_of::<u64>() + size_of::<u32>())
    }

    #[inline]
    pub fn entry(&self, i: usize) -> &Entry {
        &self.entries[i]
    }

    #[inline]
    pub fn path(&self, i: usize) -> &str {
        let e = &self.entries[i];
        &self.paths[e.path_range()]
    }

    #[inline]
    pub fn name(&self, i: usize) -> &str {
        let e = &self.entries[i];
        let start = e.path_off as usize + e.name_off as usize;
        &self.paths[start..(e.path_off + e.path_len) as usize]
    }

    #[inline]
    pub fn lower_name(&self, i: usize) -> &str {
        let e = &self.entries[i];
        let start = e.lower_name_off as usize;
        let len = (e.path_len - e.name_off) as usize;
        &self.lower_names[start..start + len]
    }

    /// Pinyin initials of the file name, lowercased ASCII letters only.
    /// Empty when the name contains no transliterable characters.
    #[inline]
    pub fn pinyin(&self, i: usize) -> &str {
        let e = &self.entries[i];
        if e.pinyin_len == 0 {
            return "";
        }
        let start = e.pinyin_off as usize;
        let len = e.pinyin_len as usize;
        &self.pinyin_initials[start..start + len]
    }

    /// Add or update one path. Existing paths get their metadata refreshed.
    pub fn insert(&mut self, path: &str, size: u64, mtime: u32, flags: u8) -> u32 {
        self.insert_with_frn(path, size, mtime, flags, 0)
    }

    /// Add or update one path together with its NTFS file reference.
    pub fn insert_with_frn(
        &mut self,
        path: &str,
        size: u64,
        mtime: u32,
        flags: u8,
        frn: u64,
    ) -> u32 {
        let hash = hash_path_ci(path);
        if let Some(&idx) = self.lookup.get(&hash)
            && eq_path_ci(self.path(idx as usize), path)
        {
            let e = &mut self.entries[idx as usize];
            let was_deleted = e.is_deleted();
            e.size = size;
            e.mtime = mtime;
            e.flags = flags & !FLAG_DELETED;
            if frn != 0 {
                e.frn = frn;
            }
            if was_deleted {
                self.dead = self.dead.saturating_sub(1);
            }
            return idx;
        }

        let idx = self.push_raw(path, size, mtime, flags, frn);
        self.lookup.insert(hash, idx);
        idx
    }

    /// Append without consulting the lookup map (used by the bulk walker).
    pub(crate) fn push_unchecked(&mut self, path: &str, size: u64, mtime: u32, flags: u8) -> u32 {
        self.push_raw(path, size, mtime, flags, 0)
    }

    /// Append with an NTFS file reference (used by the MFT scan and USN replay).
    pub(crate) fn push_unchecked_frn(
        &mut self,
        path: &str,
        size: u64,
        mtime: u32,
        flags: u8,
        frn: u64,
    ) -> u32 {
        self.push_raw(path, size, mtime, flags, frn)
    }

    /// NTFS file reference of an entry (0 when unknown).
    #[inline]
    pub fn frn(&self, i: usize) -> u64 {
        self.entries[i].frn
    }

    /// Refresh size/time/flags in place, keeping the path and file reference.
    pub fn set_meta(&mut self, i: usize, size: u64, mtime: u32, flags: u8) {
        let e = &mut self.entries[i];
        if e.is_deleted() {
            return;
        }
        e.size = size;
        e.mtime = mtime;
        e.flags = flags & !FLAG_DELETED;
    }

    fn push_raw(&mut self, path: &str, size: u64, mtime: u32, flags: u8, frn: u64) -> u32 {
        let path_off = self.paths.len() as u32;
        let name_off = path.rfind(['\\', '/']).map(|p| p + 1).unwrap_or(0) as u32;
        let name = &path[name_off as usize..];
        let lower_name_off = self.lower_names.len() as u32;
        push_lower_aligned(&mut self.lower_names, name);
        let pinyin_off = self.pinyin_initials.len() as u32;
        let initials = crate::pinyin::gen_initials(name);
        let pinyin_len = if initials.is_empty() {
            0u16
        } else {
            // 文件名不可能超过 65535 个首字母，直接 push。
            self.pinyin_initials.push_str(&initials);
            if initials.len() > u16::MAX as usize {
                // 极端情况防御（长中文名截断）。
                u16::MAX
            } else {
                initials.len() as u16
            }
        };
        self.paths.push_str(path);
        self.entries.push(Entry {
            size,
            frn,
            mtime,
            path_off,
            path_len: path.len() as u32,
            name_off,
            lower_name_off,
            pinyin_off,
            pinyin_len,
            flags,
            _pad: 0,
        });
        (self.entries.len() - 1) as u32
    }

    /// Return excess capacity to the allocator (called after a full scan).
    pub fn shrink(&mut self) {
        self.paths.shrink_to_fit();
        self.lower_names.shrink_to_fit();
        self.pinyin_initials.shrink_to_fit();
        self.entries.shrink_to_fit();
        self.lookup.shrink_to_fit();
    }

    /// Rebuild the path -> index map (after a bulk load).
    pub fn rebuild_lookup(&mut self) {
        self.lookup.clear();
        self.lookup.reserve(self.len());
        let mut scratch = String::new();
        for i in 0..self.entries.len() {
            if self.entries[i].is_deleted() {
                continue;
            }
            let path = self.path(i);
            let key = if path.is_ascii() {
                hash_ascii_ci(path.as_bytes())
            } else {
                lower_into(&mut scratch, path);
                hash_bytes(scratch.as_bytes())
            };
            self.lookup.insert(key, i as u32);
        }
    }

    fn lookup_remove(&mut self, idx: u32) {
        let key = hash_path_ci(self.path(idx as usize));
        if self.lookup.get(&key) == Some(&idx) {
            self.lookup.remove(&key);
        }
    }

    /// Mark one path (and, if it was a directory, everything below it) deleted.
    pub fn remove_path(&mut self, path: &str) {
        self.remove_paths(std::slice::from_ref(&path.to_string()));
    }

    /// Batch removal: a single pass marks every entry equal to, or below, one of
    /// `paths`. Files are removed through the hash lookup; only directories (and
    /// paths already absent from the index) need the prefix scan.
    pub fn remove_paths(&mut self, paths: &[String]) {
        if paths.is_empty() {
            return;
        }
        let mut prefixes: Vec<String> = Vec::new();
        for path in paths {
            let hash = hash_path_ci(path);
            let exact = self
                .lookup
                .get(&hash)
                .copied()
                .filter(|&idx| eq_path_ci(self.path(idx as usize), path));
            match exact {
                Some(idx) if self.entries[idx as usize].is_dir() => {
                    let mut lower = String::with_capacity(path.len());
                    push_lower_aligned(&mut lower, path);
                    prefixes.push(lower);
                }
                Some(idx) => self.mark_deleted(idx),
                None => {
                    // Unknown path: it may be a directory whose children are still
                    // in the index.
                    let mut lower = String::with_capacity(path.len());
                    push_lower_aligned(&mut lower, path);
                    prefixes.push(lower);
                }
            }
        }
        if prefixes.is_empty() {
            return;
        }
        prefixes.sort_unstable();
        prefixes.dedup();

        let mut marked: Vec<u32> = Vec::new();
        let mut folded = String::new();
        for i in 0..self.entries.len() {
            if self.entries[i].is_deleted() {
                continue;
            }
            lower_into(&mut folded, self.path(i));
            // The largest prefix <= path is the only one that can contain it.
            let at = prefixes.partition_point(|pre| pre.as_str() <= folded.as_str());
            if at > 0 {
                let pre = &prefixes[at - 1];
                if folded.starts_with(pre.as_str())
                    && (folded.len() == pre.len() || folded.as_bytes()[pre.len()] == b'\\')
                {
                    marked.push(i as u32);
                }
            }
        }
        for idx in marked {
            self.mark_deleted(idx);
        }
    }

    /// Mark everything under `prefix` (already lowercased, `\`-separated) deleted.
    pub fn remove_prefix(&mut self, prefix: &str) {
        let mut removed = Vec::new();
        let mut folded = String::new();
        for i in 0..self.entries.len() {
            if self.entries[i].is_deleted() {
                continue;
            }
            lower_into(&mut folded, self.path(i));
            if folded.starts_with(prefix)
                && (folded.len() == prefix.len() || folded.as_bytes()[prefix.len()] == b'\\')
            {
                removed.push(i as u32);
            }
        }
        for idx in removed {
            self.mark_deleted(idx);
        }
    }

    /// Rewrite `old_prefix` to `new_prefix` for the directory itself and every
    /// entry below it. Returns `(frn, new_index)` pairs for entries with a FRN.
    ///
    /// Used by USN replay: Windows journals a directory rename only once, but
    /// all of its children change path.
    pub fn rebase_prefix(&mut self, old_prefix: &str, new_prefix: &str) -> Vec<(u64, u32)> {
        let mut old_folder = String::with_capacity(old_prefix.len());
        push_lower_aligned(&mut old_folder, old_prefix);
        let mut hits: Vec<(u32, String, u64, u64, u32, u8)> = Vec::new();
        let mut folded = String::new();
        for i in 0..self.entries.len() {
            let e = self.entries[i];
            if e.is_deleted() {
                continue;
            }
            lower_into(&mut folded, self.path(i));
            if !folded.starts_with(&old_folder)
                || (folded.len() != old_folder.len()
                    && folded.as_bytes()[old_folder.len()] != b'\\')
            {
                continue;
            }
            let tail = &self.path(i)[old_prefix.len()..];
            hits.push((
                i as u32,
                format!("{new_prefix}{tail}"),
                e.frn,
                e.size,
                e.mtime,
                e.flags,
            ));
        }
        let mut mapping = Vec::with_capacity(hits.len());
        for (old_index, path, frn, size, mtime, flags) in hits {
            self.mark_deleted(old_index);
            let index = self.push_raw(&path, size, mtime, flags & !FLAG_DELETED, frn);
            self.lookup.insert(hash_path_ci(&path), index);
            if frn != 0 {
                mapping.push((frn, index));
            }
        }
        mapping
    }

    fn mark_deleted(&mut self, idx: u32) {
        let e = &mut self.entries[idx as usize];
        if !e.is_deleted() {
            e.flags |= FLAG_DELETED;
            self.dead += 1;
            self.lookup_remove(idx);
        }
    }

    /// Duplicate-path-free compaction: drops deleted entries and dead arena bytes.
    pub fn compact(&mut self) {
        if self.dead == 0 && self.paths.len() <= self.entries.len() * 128 {
            return;
        }
        let mut new = Index::with_capacity(self.paths.len() - self.dead, self.len());
        for i in 0..self.entries.len() {
            let e = self.entries[i];
            if e.is_deleted() {
                continue;
            }
            new.push_unchecked_frn(self.path(i), e.size, e.mtime, e.flags, e.frn);
        }
        new.roots = std::mem::take(&mut self.roots);
        new.built_at = self.built_at;
        new.build_time = self.build_time;
        new.source = self.source;
        new.journal = std::mem::take(&mut self.journal);
        new.snapshot_id = self.snapshot_id;
        new.rebuild_lookup();
        *self = new;
    }

    /// Append another index (used to combine per-volume fast scans with walker
    /// fallbacks). Arena offsets are rebased onto this one.
    pub fn merge(&mut self, mut other: Index) {
        if other.dead > 0 {
            other.compact();
        }
        let had_entries = !self.entries.is_empty();
        let path_offset = self.paths.len() as u32;
        let lower_offset = self.lower_names.len() as u32;
        let pinyin_offset = self.pinyin_initials.len() as u32;
        self.paths.reserve(other.paths.len());
        self.lower_names.reserve(other.lower_names.len());
        self.pinyin_initials.reserve(other.pinyin_initials.len());
        self.entries.reserve(other.entries.len());
        for e in &mut other.entries {
            e.path_off += path_offset;
            e.lower_name_off += lower_offset;
            e.pinyin_off += pinyin_offset;
            self.entries.push(*e);
        }
        self.paths.push_str(&other.paths);
        self.lower_names.push_str(&other.lower_names);
        self.pinyin_initials.push_str(&other.pinyin_initials);
        self.journal.append(&mut other.journal);
        self.source = if !had_entries {
            other.source
        } else if self.source == other.source {
            self.source
        } else {
            IndexSource::Mixed
        };
        self.dead += other.dead;
        self.rebuild_lookup();
    }

    /// Record the identity of the base snapshot this index corresponds to.
    pub fn set_snapshot_id(&mut self, id: u64) {
        self.snapshot_id = id;
    }

    /// Resolve a path to a live entry index.
    pub fn find(&self, path: &str) -> Option<u32> {
        let idx = *self.lookup.get(&hash_path_ci(path))?;
        eq_path_ci(self.path(idx as usize), path).then_some(idx)
    }

    pub fn iter(&self) -> impl Iterator<Item = (usize, &str)> {
        (0..self.entries.len())
            .filter(move |&i| !self.entries[i].is_deleted())
            .map(move |i| (i, self.path(i)))
    }
}

/// Write the lowercased form of `s` into a reusable scratch buffer.
fn lower_into(out: &mut String, s: &str) {
    out.clear();
    push_lower_aligned(out, s);
}

fn hash_ascii_ci(bytes: &[u8]) -> u64 {
    let mut h = FxHasher::default();
    let mut folded = [0u8; 64];
    for chunk in bytes.chunks(64) {
        for (slot, byte) in folded.iter_mut().zip(chunk) {
            *slot = byte.to_ascii_lowercase();
        }
        h.write(&folded[..chunk.len()]);
    }
    h.finish()
}

/// Hash of the case-insensitive path (matches `eq_path_ci`).
fn hash_path_ci(path: &str) -> u64 {
    if path.is_ascii() {
        hash_ascii_ci(path.as_bytes())
    } else {
        let mut lower = String::with_capacity(path.len());
        push_lower_aligned(&mut lower, path);
        hash_bytes(lower.as_bytes())
    }
}

/// Case-insensitive path equality without allocating for ASCII paths.
fn eq_path_ci(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    let mut la = String::with_capacity(a.len());
    let mut lb = String::with_capacity(b.len());
    push_lower_aligned(&mut la, a);
    push_lower_aligned(&mut lb, b);
    la == lb
}

#[inline]
pub fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = FxHasher::default();
    h.write(bytes);
    h.finish()
}

/// Lowercase while keeping the exact same byte length (so path/lower arenas can
/// share offsets). Handles ASCII and 1:1 Unicode case mappings; exotic mappings
/// that change length are left untouched.
pub fn push_lower_aligned(out: &mut String, s: &str) {
    if s.is_ascii() {
        let start = out.len();
        out.push_str(s);
        // SAFETY: ASCII lowercasing only rewrites ASCII bytes, keeps UTF-8 valid.
        let bytes = unsafe { out.as_bytes_mut() };
        for b in &mut bytes[start..] {
            b.make_ascii_lowercase();
        }
        return;
    }
    for ch in s.chars() {
        let mut lower_buf = [0u8; 4];
        let lower = ch.to_lowercase().next().unwrap_or(ch);
        if lower.len_utf8() == ch.len_utf8() {
            out.push_str(lower.encode_utf8(&mut lower_buf));
        } else {
            out.push(ch);
        }
    }
}

pub fn normalize_path_str(s: &str) -> String {
    s.replace('/', "\\")
}

#[cfg_attr(windows, allow(dead_code))]
fn now_secs(t: SystemTime) -> u32 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
        .unwrap_or(0)
}

#[derive(Default)]
struct Listing {
    entries: Vec<RawEntry>,
    errors: usize,
    skipped: usize,
}

struct RawEntry {
    path: String,
    size: u64,
    mtime: u32,
    flags: u8,
}

fn join_path(dir: &str, name: &str) -> String {
    if dir.ends_with('\\') {
        format!("{dir}{name}")
    } else {
        format!("{dir}\\{name}")
    }
}

fn is_skipped_dir(path: &Path, opts: &BuildOptions) -> bool {
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    if name.starts_with('$') {
        return true;
    }
    if SKIP_DIR_NAMES.iter().any(|s| name.eq_ignore_ascii_case(s)) {
        return true;
    }
    if !opts.excludes.is_empty() {
        let p = path.to_string_lossy();
        let mut lower = String::with_capacity(p.len());
        push_lower_aligned(&mut lower, &p);
        if opts
            .excludes
            .iter()
            .any(|ex| lower.starts_with(&normalize_path_str(ex).to_ascii_lowercase()))
        {
            return true;
        }
    }
    if opts.skip_system_dirs {
        // Prune the biggest noisy OS caches.
        let p = path.to_string_lossy();
        let pl = p.to_ascii_lowercase();
        const SYSTEM_CACHE: &[&str] = &[
            "\\windows\\winsxs",
            "\\windows\\servicing",
            "\\windows\\installer",
            "\\windows\\assembly",
            "\\windows\\softwaredistribution",
        ];
        if SYSTEM_CACHE.iter().any(|s| pl.ends_with(s)) {
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn list_dir(dir: &Path, opts: &BuildOptions) -> Listing {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT, FindClose,
        FindFirstFileW, FindNextFileW, WIN32_FIND_DATAW,
    };

    let mut listing = Listing::default();
    let dir_str = dir.to_string_lossy().into_owned();
    // FindFirstFileW needs the extended-length prefix beyond MAX_PATH.
    let io_dir = if dir_str.len() > 230 && !dir_str.starts_with("\\\\?\\") {
        format!("\\\\?\\{dir_str}")
    } else {
        dir_str.clone()
    };
    let pattern = if io_dir.ends_with('\\') {
        format!("{io_dir}*")
    } else {
        format!("{io_dir}\\*")
    };
    let wide: Vec<u16> = std::ffi::OsStr::new(&pattern)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut data = unsafe { std::mem::zeroed::<WIN32_FIND_DATAW>() };
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        listing.errors += 1;
        return listing;
    }

    loop {
        let name_len = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        if name_len > 0 {
            let name = String::from_utf16_lossy(&data.cFileName[..name_len]);
            if name != "." && name != ".." {
                let attrs = data.dwFileAttributes;
                let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
                let is_reparse = attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0;
                if is_reparse {
                    // Junctions/symlinks: do not follow (avoids loops and duplicates).
                    listing.skipped += 1;
                } else {
                    let path = join_path(&dir_str, &name);
                    if is_dir && is_skipped_dir(Path::new(&path), opts) {
                        listing.skipped += 1;
                    } else {
                        let size = if is_dir {
                            0
                        } else {
                            ((data.nFileSizeHigh as u64) << 32) | data.nFileSizeLow as u64
                        };
                        let mut flags = 0u8;
                        if is_dir {
                            flags |= FLAG_DIR;
                        }
                        if attrs & FILE_ATTRIBUTE_HIDDEN != 0 {
                            flags |= FLAG_HIDDEN;
                        }
                        listing.entries.push(RawEntry {
                            path,
                            size,
                            mtime: filetime_to_unix(data.ftLastWriteTime),
                            flags,
                        });
                    }
                }
            }
        }
        if unsafe { FindNextFileW(handle, &mut data) } == 0 {
            break;
        }
    }
    unsafe { FindClose(handle) };
    listing
}

#[cfg(windows)]
fn filetime_to_unix(ft: windows_sys::Win32::Foundation::FILETIME) -> u32 {
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    let ticks = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
    if ticks < EPOCH_DIFF {
        return 0;
    }
    ((ticks - EPOCH_DIFF) / 10_000_000).min(u32::MAX as u64) as u32
}

#[cfg(not(windows))]
fn list_dir(dir: &Path, opts: &BuildOptions) -> Listing {
    let mut listing = Listing::default();
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        listing.errors += 1;
        return listing;
    };
    for entry in read_dir {
        let Ok(entry) = entry else {
            listing.errors += 1;
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            listing.errors += 1;
            continue;
        };
        if file_type.is_symlink() {
            listing.skipped += 1;
            continue;
        }
        let is_dir = file_type.is_dir();
        let path = entry.path();
        if is_dir && is_skipped_dir(&path, opts) {
            listing.skipped += 1;
            continue;
        }
        let Some(path_str) = path.to_str() else {
            listing.skipped += 1;
            continue;
        };
        let md = entry.metadata().ok();
        let size = if is_dir {
            0
        } else {
            md.as_ref().map(|m| m.len()).unwrap_or(0)
        };
        let mtime = md
            .as_ref()
            .and_then(|m| m.modified().ok())
            .map(now_secs)
            .unwrap_or(0);
        let mut flags = 0u8;
        if is_dir {
            flags |= FLAG_DIR;
        }
        listing.entries.push(RawEntry {
            path: normalize_path_str(path_str),
            size,
            mtime,
            flags,
        });
    }
    listing
}

fn root_key(p: &Path) -> String {
    let mut lower = String::new();
    push_lower_aligned(&mut lower, &p.to_string_lossy());
    let trimmed = lower.trim_end_matches('\\');
    if trimmed.is_empty() {
        lower
    } else {
        trimmed.to_string()
    }
}

/// Drop roots that are nested inside another root (avoids duplicate entries).
fn unique_roots(roots: &[std::path::PathBuf]) -> Vec<std::path::PathBuf> {
    let mut keyed: Vec<(String, std::path::PathBuf)> =
        roots.iter().map(|r| (root_key(r), r.clone())).collect();
    keyed.sort_by_key(|(k, _)| k.len());
    let mut out: Vec<(String, std::path::PathBuf)> = Vec::new();
    for (key, path) in keyed {
        let nested = out.iter().any(|(parent, _)| {
            key == *parent
                || (key.starts_with(parent.as_str())
                    && key.as_bytes().get(parent.len()) == Some(&b'\\'))
        });
        if !nested {
            out.push((key, path));
        }
    }
    out.into_iter().map(|(_, p)| p).collect()
}

/// Walk all roots in parallel and build an index.
///
/// Uses the directory-enumeration API on Windows (`FindFirstFileW`), which
/// returns name+size+timestamp in one batch and is orders of magnitude faster
/// than `stat`-ing every file. Non-Windows falls back to `read_dir`.
///
/// `progress` is invoked periodically with the number of entries scanned so far.
pub fn build(
    roots: &[std::path::PathBuf],
    opts: &BuildOptions,
    progress: &mut (dyn FnMut(usize) + Send),
) -> (Index, WalkStats) {
    let started = Instant::now();
    let mut stats = WalkStats::default();
    let roots = unique_roots(roots);
    let mut index = Index::with_capacity(1 << 20, 8192);
    index.roots = roots.clone();

    let mut frontier: Vec<std::path::PathBuf> = roots
        .into_iter()
        .filter(|root| {
            let ok = root.is_dir();
            if !ok {
                stats.errors += 1;
            }
            ok
        })
        .collect();

    while !frontier.is_empty() {
        let listings: Vec<Listing> = frontier.par_iter().map(|dir| list_dir(dir, opts)).collect();
        frontier.clear();
        for listing in listings {
            stats.errors += listing.errors;
            stats.skipped += listing.skipped;
            for entry in listing.entries {
                if entry.flags & FLAG_DIR != 0 {
                    frontier.push(std::path::PathBuf::from(&entry.path));
                    stats.dirs += 1;
                }
                index.push_unchecked(&entry.path, entry.size, entry.mtime, entry.flags);
                stats.scanned += 1;
                if stats.scanned % 8192 == 0 {
                    progress(stats.scanned);
                }
            }
        }
        progress(stats.scanned);
    }

    index.rebuild_lookup();
    index.shrink();
    index.build_time = started.elapsed();
    stats.elapsed = started.elapsed();
    (index, stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idx() -> Index {
        let mut i = Index::new();
        i.insert("C:\\Users\\Jin\\Notes\\TODO.md", 12, 100, 0);
        i.insert("C:\\Users\\Jin\\Documents", 0, 100, FLAG_DIR);
        i.insert("D:\\Games\\todo.txt", 3, 50, 0);
        i
    }

    #[test]
    fn paths_and_names() {
        let i = idx();
        assert_eq!(i.len(), 3);
        assert_eq!(i.name(0), "TODO.md");
        assert_eq!(i.lower_name(0), "todo.md");
        assert_eq!(i.path(2), "D:\\Games\\todo.txt");
        assert!(i.entry(1).is_dir());
    }

    #[test]
    fn insert_updates_existing() {
        let mut i = idx();
        let n = i.len();
        let id = i.insert("c:\\users\\jin\\notes\\todo.md", 99, 200, 0);
        assert_eq!(id, 0);
        assert_eq!(i.len(), n);
        assert_eq!(i.entry(0).size, 99);
        assert_eq!(i.entry(0).mtime, 200);
    }

    #[test]
    fn remove_prefix_marks_subtree() {
        let mut i = idx();
        i.remove_prefix("c:\\users\\jin");
        assert_eq!(i.len(), 1);
        assert!(i.find("C:\\Users\\Jin\\Notes\\TODO.md").is_none());
        assert_eq!(i.path(2), "D:\\Games\\todo.txt");
    }

    #[test]
    fn compact_keeps_live_entries() {
        let mut i = idx();
        i.remove_path("D:\\Games\\todo.txt");
        i.compact();
        assert_eq!(i.len(), 2);
        assert_eq!(i.dead(), 0);
        assert_eq!(i.path(0), "C:\\Users\\Jin\\Notes\\TODO.md");
    }

    #[test]
    fn case_insensitive_lookup_and_removal() {
        let mut i = Index::new();
        i.insert(r"C:\Users\Jin\Report.TXT", 10, 1, 0);
        i.rebuild_lookup();
        assert!(i.find(r"c:\users\jin\report.txt").is_some());
        assert!(i.find(r"C:\USERS\JIN\report.txt").is_some());
        assert_eq!(i.insert(r"c:\users\jin\report.txt", 11, 2, 0), 0);
        assert_eq!(i.len(), 1);
        i.remove_paths(&[r"C:\USERS\JIN".to_string()]);
        assert_eq!(i.len(), 0);
    }

    #[test]
    fn entry_is_forty_eight_bytes() {
        assert_eq!(size_of::<Entry>(), 48);
    }

    #[test]
    fn unicode_lowercase_keeps_offsets() {
        let mut s = String::new();
        push_lower_aligned(&mut s, "C:\\用户\\Документы\\ÉTÉ.txt");
        assert_eq!(
            s.chars().count(),
            "C:\\用户\\Документы\\ÉTÉ.txt".chars().count()
        );
        assert_eq!(s.len(), "C:\\用户\\Документы\\ÉTÉ.txt".len());
        assert!(s.contains("документы"));
        assert!(s.contains("été"));
    }

    #[test]
    fn merge_rebases_paths() {
        let mut a = Index::new();
        a.insert(r"C:\one\a.txt", 1, 10, 0);
        let mut b = Index::new();
        b.source = IndexSource::Mft;
        b.insert(r"D:\two", 0, 20, FLAG_DIR);
        b.insert(r"D:\two\b.txt", 2, 20, 0);
        a.merge(b);
        assert_eq!(a.len(), 3);
        assert_eq!(a.path(1), r"D:\two");
        assert_eq!(a.name(2), "b.txt");
        assert_eq!(a.source, IndexSource::Mixed);
        assert!(a.find(r"D:\two\b.txt").is_some());
        assert!(a.find(r"C:\one\a.txt").is_some());
    }

    #[test]
    fn build_walks_directory() {
        let dir = std::env::temp_dir().join(format!("fs-test-{}", std::process::id()));
        let sub = dir.join("Sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("hello.txt"), b"hi").unwrap();
        let (index, stats) = build(
            std::slice::from_ref(&dir),
            &BuildOptions::default(),
            &mut |_| {},
        );
        assert!(stats.scanned >= 2);
        assert!(index.iter().any(|(_, p)| p.ends_with("hello.txt")));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
