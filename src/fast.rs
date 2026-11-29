//! NTFS fast indexing by parsing the Master File Table.
//!
//! A directory walk must issue one `find`/`stat` per file. The MFT already stores
//! each file's name, parent, logical size and timestamps, so one sequential read
//! of `$MFT` (~1 GB for a million files) yields the whole tree: around one second
//! for a million entries. This is what makes "Everything-class" indexing possible.
//!
//! Requires an elevated process: `$MFT` and the volume handle are protected.
//! Everything here degrades to the regular walker when that is not available.

use std::io::{Read, Seek};
use std::path::PathBuf;
use std::time::Instant;

use mft::MftParser;
use mft::attribute::FileAttributeFlags;

use rayon::prelude::*;

use crate::index::{
    BuildOptions, FLAG_DIR, FLAG_HIDDEN, Index, IndexSource, JournalMark, WalkStats,
    push_lower_aligned,
};
use crate::store::DeltaOp;

/// Whether the MFT fast path can run in this process.
pub fn available() -> bool {
    cfg!(windows) && crate::platform::is_elevated()
}

pub struct FastBuild {
    pub index: Index,
    pub stats: WalkStats,
}

/// Build an index from the MFT of every volume that backs `roots`.
pub fn build(
    roots: &[PathBuf],
    opts: &BuildOptions,
    progress: &mut (dyn FnMut(usize) + Send),
) -> Result<FastBuild, String> {
    #[cfg(windows)]
    {
        build_windows(roots, opts, progress)
    }
    #[cfg(not(windows))]
    {
        let _ = (roots, opts, progress);
        Err("MFT 索引仅支持 Windows".to_string())
    }
}

/// [`build`] wrapped so a parser panic (corrupt MFT) degrades to the walker
/// instead of taking the process down.
pub fn build_guarded(
    roots: &[PathBuf],
    opts: &BuildOptions,
    progress: &mut (dyn FnMut(usize) + Send),
) -> Result<FastBuild, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        build(roots, opts, progress)
    })) {
        Ok(result) => result,
        Err(_) => Err("解析 MFT 时发生异常（记录损坏？）".to_string()),
    }
}

#[cfg(windows)]
fn build_windows(
    roots: &[PathBuf],
    opts: &BuildOptions,
    progress: &mut (dyn FnMut(usize) + Send),
) -> Result<FastBuild, String> {
    let groups = volume_prefixes(roots)?;

    let started = Instant::now();
    let scanned = std::sync::atomic::AtomicUsize::new(0);
    let progress = parking_lot::Mutex::new(progress);
    // Merge each volume as soon as it finishes so at most one extra volume
    // index is alive at a time (two 3M-entry volumes would otherwise triple
    // peak memory).
    let combined = parking_lot::Mutex::new(Index::new());
    let totals = parking_lot::Mutex::new(WalkStats::default());
    let marks = parking_lot::Mutex::new(Vec::<JournalMark>::new());
    let all_marked = std::sync::atomic::AtomicBool::new(true);

    // Volumes are independent: scan them in parallel.
    groups
        .into_par_iter()
        .map(|(volume, prefixes)| -> Result<(), String> {
            // Sample the journal *before* scanning. Any later change (including
            // during the scan) makes the mark stale, so the next start re-scans
            // instead of trusting a snapshot that may have missed it.
            let mark = query_mark(volume);
            // Size the index from the MFT length: one record per entry, ~100
            // bytes of path per arena. Avoids repeated reallocation of multi-
            // hundred-MB arenas while appending.
            let estimate = volume_geometry(volume)
                .map(|g| (g.mft_valid_len / g.record_size.max(1)) as usize)
                .unwrap_or(0);
            let mut index = if estimate > 0 {
                Index::with_capacity(estimate.saturating_mul(100), estimate)
            } else {
                Index::with_capacity(1 << 20, 8192)
            };
            let (mut parser, _info) = open_mft(volume)?;
            index.source = IndexSource::Mft;
            let mut stats = WalkStats::default();
            let mut local = 0usize;
            let mut report = |n: usize| {
                let delta = n.saturating_sub(local);
                local = n;
                if delta > 0 {
                    let total =
                        scanned.fetch_add(delta, std::sync::atomic::Ordering::Relaxed) + delta;
                    if let Some(mut report) = progress.try_lock() {
                        report(total);
                    }
                }
            };
            scan_parser(
                &mut parser,
                volume,
                &prefixes,
                opts,
                &mut index,
                &mut stats,
                &mut report,
            )?;

            match mark {
                Some(mark) => marks.lock().push(mark),
                // One unverifiable volume is enough: never skip a scan on
                // partial data.
                None => all_marked.store(false, std::sync::atomic::Ordering::Relaxed),
            }
            {
                let mut acc = combined.lock();
                acc.merge(index);
            }
            {
                let mut total = totals.lock();
                total.scanned += stats.scanned;
                total.dirs += stats.dirs;
                total.skipped += stats.skipped;
                total.errors += stats.errors;
            }
            Ok(())
        })
        .collect::<Result<Vec<()>, String>>()?;

    let mut index = combined.into_inner();
    let mut stats = totals.into_inner();
    let marks = marks.into_inner();
    let all_marked = all_marked.into_inner();
    progress.into_inner()(stats.scanned);

    if index.is_empty() {
        return Err("没有可索引的卷".to_string());
    }
    if all_marked {
        index.journal = marks;
    }
    index.roots = roots.to_vec();
    index.rebuild_lookup();
    index.shrink();
    index.build_time = started.elapsed();
    stats.elapsed = started.elapsed();
    Ok(FastBuild { index, stats })
}

/// Human-readable diagnostics for `fsearch --diag`: elevation, volumes, MFT and
/// journal access. Useful when MFT mode silently falls back to a walk.
pub fn diagnose() -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "管理员权限: {}",
        if available() { "是" } else { "否" }
    ));
    #[cfg(windows)]
    {
        for drive in crate::platform::fixed_drives() {
            let text = drive.to_string_lossy();
            let Some(volume) = text.chars().next() else {
                continue;
            };
            match volume_valid_data_len(volume) {
                Ok(len) => lines.push(format!(
                    "{volume}: NTFS 卷, MFT 有效长度 {:.1} MB",
                    len as f64 / 1.048_576e6
                )),
                Err(err) => {
                    lines.push(format!("{volume}: 无法读取卷信息: {err}"));
                    continue;
                }
            }
            match open_mft(volume) {
                Ok((parser, info)) => lines.push(format!(
                    "{volume}: $MFT 可读, 记录数 {}，{}",
                    parser.get_entry_count(),
                    info.describe()
                )),
                Err(err) => lines.push(format!("{volume}: {err}")),
            }
            match query_mark(volume) {
                Some(mark) => lines.push(format!(
                    "{volume}: USN Journal #{} @ {}",
                    mark.journal_id, mark.next_usn
                )),
                None => lines.push(format!("{volume}: USN Journal 不可用（未启用或无权限）")),
            }
        }
    }
    #[cfg(not(windows))]
    lines.push("非 Windows 平台".to_string());
    lines
}

fn query_mark(volume: char) -> Option<JournalMark> {
    let journal = crate::usn::Journal::open(volume).ok()?;
    let info = journal.info().ok()?;
    Some(JournalMark {
        volume,
        journal_id: info.id,
        next_usn: info.next_usn,
    })
}

/// Group roots by volume, as lowercase path prefixes (no trailing separator).
#[cfg(windows)]
fn volume_prefixes(
    roots: &[PathBuf],
) -> Result<std::collections::BTreeMap<char, Vec<String>>, String> {
    let mut groups: std::collections::BTreeMap<char, Vec<String>> =
        std::collections::BTreeMap::new();
    for root in roots {
        let volume = volume_of(root)
            .ok_or_else(|| format!("MFT 索引仅支持本地盘符路径: {}", root.display()))?;
        let mut prefix = String::new();
        push_lower_aligned(&mut prefix, &root.to_string_lossy());
        while prefix.len() > 3 && prefix.ends_with('\\') {
            prefix.pop();
        }
        groups.entry(volume).or_default().push(prefix);
    }
    Ok(groups)
}

/// USN records whose parent is one of our own cache/config directories are
/// caused by persisting the snapshot, not by user activity.
fn ignored_parent_records() -> Vec<u64> {
    let mut ignored = Vec::new();
    for path in [
        crate::store::cache_index_path(),
        crate::store::config_path(),
    ] {
        if let Some(parent) = path.parent()
            && let Some(id) = crate::usn::file_id(parent)
        {
            ignored.push(crate::usn::record_number(id));
        }
    }
    ignored
}

/// What a USN replay changed.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReplayStats {
    pub records: usize,
    pub added: usize,
    pub removed: usize,
    pub updated: usize,
    pub rebased: usize,
}

impl ReplayStats {
    pub fn is_empty(&self) -> bool {
        self.added == 0 && self.removed == 0 && self.updated == 0 && self.rebased == 0
    }
}

/// Result of a successful replay: what changed and the minimal operations
/// needed to reproduce it from the base snapshot (used for the delta log).
pub struct ReplayOutcome {
    pub stats: ReplayStats,
    pub ops: Vec<DeltaOp>,
}

/// Bring a cached MFT index up to date from the USN change journals.
///
/// * `Ok(None)` — nothing changed (or only our own cache writes).
/// * `Ok(Some(stats))` — the index was updated in place; its journal marks now
///   point past the applied records.
/// * `Err(reason)` — replay is not possible or not safe; the caller must do a
///   full scan. The index may have been partially modified and must be dropped.
///
/// The replay never trusts the journal alone: every touched record is re-read
/// from the MFT, so create/rename/delete/metadata changes all resolve to the
/// current on-disk state.
pub fn usn_sync(index: &mut Index, opts: &BuildOptions) -> Result<Option<ReplayOutcome>, String> {
    #[cfg(windows)]
    {
        sync_windows(index, opts)
    }
    #[cfg(not(windows))]
    {
        let _ = (index, opts);
        Ok(None)
    }
}

#[cfg(windows)]
struct MftReader<T: Read + Seek> {
    parser: MftParser<T>,
}

#[cfg(windows)]
struct CurrentEntry {
    relative: String,
    size: u64,
    mtime: u32,
    flags: u8,
    is_dir: bool,
    sequence: u16,
}

#[cfg(windows)]
impl MftReader<MftStream> {
    fn open(volume: char) -> Result<Self, String> {
        let (parser, _info) = open_mft(volume)?;
        Ok(Self { parser })
    }
}

#[cfg(windows)]
impl<T: Read + Seek> MftReader<T> {
    /// Current state of one MFT record, or `None` when it is gone.
    ///
    /// `Ok(None)` means "this file no longer exists" (record freed, no name, or
    /// its parent chain is broken). `Err` means the MFT itself could not be read,
    /// which must trigger a full rescan instead of dropping entries.
    fn current(&mut self, record_number: u64) -> Result<Option<CurrentEntry>, String> {
        let entry = self
            .parser
            .get_entry(record_number)
            .map_err(|err| format!("读取 MFT 记录 {record_number} 失败: {err}"))?;
        let sequence = entry.header.sequence;
        if !entry.is_allocated() {
            return Ok(None);
        }
        let Some(name) = entry.find_best_name_attribute() else {
            return Ok(None);
        };
        let is_dir = entry.is_dir();
        let relative = self
            .parser
            .get_full_path_for_entry(&entry)
            .map_err(|err| format!("解析 MFT 记录 {record_number} 路径失败: {err}"))?;
        let Some(relative) = relative else {
            return Ok(None);
        };
        let relative = relative.to_string_lossy();
        let relative = relative.trim_start_matches('\\');
        // The parser marks orphaned parents with bracketed placeholders.
        if relative.is_empty() || relative.split('\\').any(|part| part.starts_with('[')) {
            return Ok(None);
        }
        let mut flags = 0u8;
        if is_dir {
            flags |= FLAG_DIR;
        }
        if name
            .flags
            .contains(FileAttributeFlags::FILE_ATTRIBUTE_HIDDEN)
        {
            flags |= FLAG_HIDDEN;
        }
        Ok(Some(CurrentEntry {
            relative: relative.to_string(),
            size: if is_dir { 0 } else { name.logical_size },
            mtime: name.modified.as_second().clamp(0, u32::MAX as i64) as u32,
            flags,
            is_dir,
            sequence,
        }))
    }
}

#[cfg(windows)]
enum ChangeKind {
    Ignored,
    Added,
    Removed,
    Updated,
    Rebased,
}

/// Apply one journal-reported change to the index, after its current MFT state
/// has been read. Pure in-memory work so it is cheap and testable.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
fn apply_change(
    index: &mut Index,
    by_frn: &mut rustc_hash::FxHashMap<u64, u32>,
    ops: &mut Vec<DeltaOp>,
    volume: char,
    full_frn: u64,
    current: Option<CurrentEntry>,
    volume_roots: &[String],
    opts: &BuildOptions,
) -> ChangeKind {
    // Resolve the old entry at apply time: an earlier directory rename in the
    // same batch may already have rebased it.
    let old = by_frn.get(&full_frn).copied();
    let old_path = old.map(|i| index.path(i as usize).to_string());
    let old_is_dir = old.is_some_and(|i| index.entry(i as usize).is_dir());
    let Some(current) = current.filter(|c| u64::from(c.sequence) == (full_frn >> 48)) else {
        // Deleted, or the record number was reused by another file.
        let Some(old_path) = old_path else {
            return ChangeKind::Ignored;
        };
        // `remove_paths` also drops children when it was a directory.
        ops.push(DeltaOp::DeletePrefix {
            path: old_path.clone(),
        });
        index.remove_paths(&[old_path]);
        by_frn.remove(&full_frn);
        return ChangeKind::Removed;
    };

    let path = format!("{volume}:\\{}", current.relative);
    let mut lower = String::with_capacity(path.len());
    push_lower_aligned(&mut lower, &path);
    let keep = under_any(&lower, volume_roots) && !pruned(&lower, opts, current.is_dir);
    if !keep {
        let Some(old_path) = old_path else {
            return ChangeKind::Ignored;
        };
        ops.push(DeltaOp::DeletePrefix {
            path: old_path.clone(),
        });
        index.remove_paths(&[old_path]);
        by_frn.remove(&full_frn);
        return ChangeKind::Removed;
    }

    match old_path {
        Some(old_path) if old_path.eq_ignore_ascii_case(&path) => {
            if let Some(i) = old {
                index.set_meta(i as usize, current.size, current.mtime, current.flags);
                ops.push(DeltaOp::Upsert {
                    path: index.path(i as usize).to_string(),
                    size: current.size,
                    mtime: current.mtime,
                    flags: current.flags,
                    frn: full_frn,
                });
            }
            ChangeKind::Updated
        }
        // A directory rename changes the path of every child.
        Some(old_path) if old_is_dir => {
            let moved = index.rebase_prefix(&old_path, &path);
            ops.push(DeltaOp::DeletePrefix {
                path: old_path.clone(),
            });
            for (frn, i) in moved {
                by_frn.insert(frn, i);
                let entry = index.entry(i as usize);
                ops.push(DeltaOp::Upsert {
                    path: index.path(i as usize).to_string(),
                    size: entry.size,
                    mtime: entry.mtime,
                    flags: entry.flags,
                    frn,
                });
            }
            if let Some(i) = by_frn.get(&full_frn).copied() {
                index.set_meta(i as usize, current.size, current.mtime, current.flags);
            }
            ChangeKind::Rebased
        }
        Some(old_path) => {
            ops.push(DeltaOp::DeletePrefix {
                path: old_path.clone(),
            });
            index.remove_paths(&[old_path]);
            let i =
                index.insert_with_frn(&path, current.size, current.mtime, current.flags, full_frn);
            ops.push(DeltaOp::Upsert {
                path: path.clone(),
                size: current.size,
                mtime: current.mtime,
                flags: current.flags,
                frn: full_frn,
            });
            by_frn.insert(full_frn, i);
            ChangeKind::Updated
        }
        None => {
            let i =
                index.insert_with_frn(&path, current.size, current.mtime, current.flags, full_frn);
            ops.push(DeltaOp::Upsert {
                path: path.clone(),
                size: current.size,
                mtime: current.mtime,
                flags: current.flags,
                frn: full_frn,
            });
            by_frn.insert(full_frn, i);
            ChangeKind::Added
        }
    }
}

#[cfg(windows)]
fn sync_windows(index: &mut Index, opts: &BuildOptions) -> Result<Option<ReplayOutcome>, String> {
    use std::collections::BTreeMap;

    if index.source != IndexSource::Mft || index.journal.is_empty() {
        return Ok(None);
    }
    const MAX_RECORDS: usize = 100_000;

    struct VolumeWork {
        volume: char,
        sampled_next: i64,
        records: Vec<crate::usn::UsnRecord>,
    }

    // Sample every volume's journal *before* applying anything. A change that
    // happens later leaves the mark behind it, so the next start re-reads it
    // (idempotent) instead of missing it.
    let mut work: Vec<VolumeWork> = Vec::new();
    for mark in &index.journal {
        let journal = crate::usn::Journal::open(mark.volume)?;
        let info = journal.info()?;
        if info.id != mark.journal_id {
            return Err("USN Journal 已重建".to_string());
        }
        if info.next_usn == mark.next_usn {
            continue;
        }
        if info.next_usn < mark.next_usn || mark.next_usn < info.first_usn {
            return Err("USN 日志已被截断，无法增量回放".to_string());
        }
        let delta = journal.read_since(mark.next_usn, MAX_RECORDS)?;
        if delta.truncated {
            return Err(format!("USN 增量超过 {MAX_RECORDS} 条"));
        }
        if delta.unparsed {
            return Err("USN 记录无法解析".to_string());
        }
        work.push(VolumeWork {
            volume: mark.volume,
            sampled_next: info.next_usn,
            records: delta.records,
        });
    }

    let ignored = ignored_parent_records();
    for volume in &mut work {
        volume
            .records
            .retain(|record| !ignored.contains(&crate::usn::record_number(record.parent_frn)));
    }
    if work.iter().all(|volume| volume.records.is_empty()) {
        return Ok(None);
    }

    let prefixes = volume_prefixes(&index.roots)?;

    // Phase A — read every touched record from the MFT before modifying the
    // index, so an I/O or parse error leaves the cached index untouched and the
    // caller can safely fall back to a full scan.
    struct Change {
        full_frn: u64,
        current: Option<CurrentEntry>,
    }
    let mut changes: Vec<(char, Change)> = Vec::new();
    for volume in &work {
        if volume.records.is_empty() || !prefixes.contains_key(&volume.volume) {
            continue;
        }
        // One entry per record number; the last record wins for the sequence.
        let mut updates: BTreeMap<u64, u64> = BTreeMap::new();
        for record in &volume.records {
            let record_number = crate::usn::record_number(record.frn);
            if record_number == 0 {
                continue;
            }
            updates.insert(record_number, record.frn);
        }
        let mut reader = MftReader::open(volume.volume)?;
        for (record_number, full_frn) in updates {
            let current = reader.current(record_number)?;
            changes.push((volume.volume, Change { full_frn, current }));
        }
    }
    if changes.is_empty() {
        return Ok(None);
    }

    // Phase B — apply. Everything below is pure in-memory work.
    let mut by_frn: rustc_hash::FxHashMap<u64, u32> =
        rustc_hash::FxHashMap::with_capacity_and_hasher(index.len(), Default::default());
    for i in 0..index.entries_len() {
        if index.entry(i).is_deleted() {
            continue;
        }
        let frn = index.frn(i);
        if frn != 0 {
            by_frn.insert(frn, i as u32);
        }
    }

    let mut stats = ReplayStats::default();
    let mut ops: Vec<DeltaOp> = Vec::new();
    for (volume, change) in changes {
        let Some(volume_roots) = prefixes.get(&volume) else {
            continue;
        };
        stats.records += 1;
        match apply_change(
            index,
            &mut by_frn,
            &mut ops,
            volume,
            change.full_frn,
            change.current,
            volume_roots,
            opts,
        ) {
            ChangeKind::Ignored => {}
            ChangeKind::Added => stats.added += 1,
            ChangeKind::Removed => stats.removed += 1,
            ChangeKind::Updated => stats.updated += 1,
            ChangeKind::Rebased => stats.rebased += 1,
        }
    }

    for volume in &work {
        if volume.records.is_empty() {
            continue;
        }
        if let Some(mark) = index.journal.iter_mut().find(|m| m.volume == volume.volume) {
            mark.next_usn = volume.sampled_next;
        }
    }

    index.rebuild_lookup();
    index.built_at = std::time::SystemTime::now();
    if index.dead() > index.len().max(1) / 4 {
        // Compaction only drops dead arena entries; the recorded operations are
        // path-based, so the delta stays valid.
        index.compact();
    }
    Ok(Some(ReplayOutcome { stats, ops }))
}

/// Parse every record of `parser` into `index`, keeping only entries under
/// `prefixes` (lowercase, drive-letter form) and not pruned by options.
///
/// Generic over the MFT stream so it can be tested against a dumped MFT.
pub(crate) fn scan_parser<T: Read + Seek>(
    parser: &mut MftParser<T>,
    volume: char,
    prefixes: &[String],
    opts: &BuildOptions,
    index: &mut Index,
    stats: &mut WalkStats,
    progress: &mut dyn FnMut(usize),
) -> Result<(), String> {
    // Corrupt geometry can claim an absurd record count; cap the loop so a bad
    // volume fails fast instead of hanging.
    let total = parser.get_entry_count().min(512 * 1024 * 1024);
    for record in 0..total {
        let entry = match parser.get_entry(record) {
            Ok(entry) => entry,
            Err(_) => {
                stats.errors += 1;
                continue;
            }
        };
        if !entry.is_allocated() {
            continue;
        }
        let Some(name) = entry.find_best_name_attribute() else {
            // Records without a $FILE_NAME (e.g. extension records).
            continue;
        };
        let is_dir = entry.is_dir();
        // Directories go through the parser's caching resolver so their children
        // hit the path cache; files can reuse the $FILE_NAME we already parsed.
        let relative = if is_dir {
            match parser.get_full_path_for_entry(&entry) {
                Ok(Some(path)) => path,
                Ok(None) => continue,
                Err(_) => {
                    stats.errors += 1;
                    continue;
                }
            }
        } else {
            parser.get_full_path_for_name(&entry, &name)
        };
        let relative = relative.to_string_lossy();
        let relative = relative.trim_start_matches('\\');
        if relative.is_empty() || relative == "." {
            continue;
        }
        // Corrupt parent chains can produce absurd paths; skip them rather than
        // storing megabytes of separators.
        if relative.len() > 32_000 || relative.bytes().filter(|&b| b == b'\\').count() > 512 {
            stats.errors += 1;
            continue;
        }
        // The parser marks stale/orphaned parents with bracketed placeholders.
        if relative.split('\\').any(|part| part.starts_with('[')) {
            stats.skipped += 1;
            continue;
        }

        let mut full = String::with_capacity(relative.len() + 3);
        full.push(volume);
        full.push(':');
        full.push('\\');
        full.push_str(relative);
        let mut lower = String::with_capacity(full.len());
        push_lower_aligned(&mut lower, &full);
        if !under_any(&lower, prefixes) {
            continue;
        }
        if pruned(&lower, opts, is_dir) {
            stats.skipped += 1;
            continue;
        }

        let mut flags = 0u8;
        if is_dir {
            flags |= FLAG_DIR;
            stats.dirs += 1;
        }
        if name
            .flags
            .contains(FileAttributeFlags::FILE_ATTRIBUTE_HIDDEN)
        {
            flags |= FLAG_HIDDEN;
        }
        let mtime = name.modified.as_second().clamp(0, u32::MAX as i64) as u32;
        let size = if entry.is_dir() { 0 } else { name.logical_size };
        let frn = entry.header.record_number | (u64::from(entry.header.sequence) << 48);
        index.push_unchecked_frn(&full, size, mtime, flags, frn);
        stats.scanned += 1;
        if stats.scanned.is_multiple_of(8192) {
            progress(stats.scanned);
        }
    }
    progress(stats.scanned);
    // A volume whose records are mostly unreadable is not a usable MFT: fail so
    // the caller can fall back to the directory walker instead of shipping a
    // nearly empty "fast" index.
    if stats.scanned == 0 && stats.errors * 2 > total as usize {
        return Err(format!(
            "$MFT 中没有可解析的记录（{} 条读取失败），卷可能需要 chkdsk",
            stats.errors
        ));
    }
    Ok(())
}

fn under_any(path_lower: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|prefix| {
        path_lower.starts_with(prefix.as_str())
            && (path_lower.len() == prefix.len()
                || prefix.ends_with('\\')
                || path_lower.as_bytes()[prefix.len()] == b'\\')
    })
}

const PRUNED_COMPONENTS: &[&str] = &[
    "$recycle.bin",
    "system volume information",
    "$winreagent",
    "config.msi",
    "$windows.~bt",
    "$windows.~ws",
    "recovery",
];

const PRUNED_SYSTEM_PATHS: &[&str] = &[
    "\\windows\\winsxs",
    "\\windows\\servicing",
    "\\windows\\installer",
    "\\windows\\assembly",
    "\\windows\\softwaredistribution",
];

fn pruned(lower: &str, opts: &BuildOptions, is_dir: bool) -> bool {
    for component in lower.split('\\') {
        if is_dir && component.starts_with('$') && !component.is_empty() {
            return true;
        }
        if PRUNED_COMPONENTS.contains(&component) {
            return true;
        }
    }
    if !opts.excludes.is_empty() {
        for ex in &opts.excludes {
            let mut ex_lower = String::new();
            push_lower_aligned(&mut ex_lower, ex);
            let ex_lower = ex_lower.trim_end_matches('\\');
            if lower == ex_lower
                || (lower.starts_with(ex_lower)
                    && lower.as_bytes().get(ex_lower.len()) == Some(&b'\\'))
            {
                return true;
            }
        }
    }
    if opts.skip_system_dirs {
        for path in PRUNED_SYSTEM_PATHS {
            if lower.contains(path) {
                return true;
            }
        }
    }
    false
}

#[cfg(windows)]
fn volume_of(path: &std::path::Path) -> Option<char> {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        Some(bytes[0].to_ascii_uppercase() as char)
    } else {
        None
    }
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Elevated admin tokens carry `SeBackupPrivilege` disabled by default; enabling
/// it lets `C:\$MFT` be opened despite its restrictive ACL.
/// An extent of the `$MFT` stream: `len` bytes starting at logical offset
/// `start`, stored at cluster `lcn` (sparse when `lcn` is `None`).
#[derive(Clone, Copy, Debug)]
struct Extent {
    start: u64,
    len: u64,
    lcn: Option<u64>,
}

/// Convert `$DATA` data runs into byte extents of the MFT stream.
#[cfg(test)]
fn extents_from_runs(
    runs: &[mft::attribute::data_run::DataRun],
    cluster_size: u64,
) -> (Vec<Extent>, u64) {
    use mft::attribute::data_run::RunType;

    let mut extents = Vec::with_capacity(runs.len());
    let mut vcn = 0u64;
    for run in runs {
        let len = run.lcn_length.saturating_mul(cluster_size);
        let lcn = match run.run_type {
            RunType::Standard => Some(run.lcn_offset),
            RunType::Sparse => None,
        };
        if len > 0 {
            extents.push(Extent {
                start: vcn.saturating_mul(cluster_size),
                len,
                lcn,
            });
        }
        vcn = vcn.saturating_add(run.lcn_length);
    }
    (extents, vcn.saturating_mul(cluster_size))
}

/// A `Read + Seek` view of the `$MFT` stream backed by raw volume reads.
///
/// Windows refuses to open `C:\$MFT` by name even for administrators, so the
/// stream is reconstructed from the `$MFT` record's data runs and read directly
/// from the volume handle. Sequential iteration is served by a 1 MiB read-ahead
/// cache; the parser's random parent-record lookups get small direct reads
/// instead of refilling the whole cache.
struct MftStream {
    volume: std::fs::File,
    sector_size: u64,
    cluster_size: u64,
    extents: Vec<Extent>,
    len: u64,
    pos: u64,
    cache: Vec<u8>,
    cache_start: u64,
    cache_len: usize,
}

impl MftStream {
    /// Read from the logical MFT stream, following extents and sparse runs.
    fn read_logical(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        read_extents(
            &mut self.volume,
            self.sector_size,
            self.cluster_size,
            &self.extents,
            offset,
            buf,
        )
    }

    fn fill_cache(&mut self, offset: u64, want: usize) -> std::io::Result<()> {
        let n = want.min(self.len.saturating_sub(offset) as usize);
        if n == 0 {
            self.cache_len = 0;
            return Ok(());
        }
        let mut cache = std::mem::take(&mut self.cache);
        if cache.len() < n {
            cache.resize(n, 0);
        }
        let result = self.read_logical(offset, &mut cache[..n]);
        self.cache = cache;
        result?;
        self.cache_start = offset;
        self.cache_len = n;
        Ok(())
    }
}

impl std::io::Read for MftStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.len {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(self.len - self.pos) as usize;
        if want == 0 {
            return Ok(0);
        }

        if self.pos >= self.cache_start {
            let cache_end = self.cache_start + self.cache_len as u64;
            if self.pos < cache_end {
                let skip = (self.pos - self.cache_start) as usize;
                let n = want.min(self.cache_len - skip);
                buf[..n].copy_from_slice(&self.cache[skip..skip + n]);
                self.pos += n as u64;
                return Ok(n);
            }
            // Forward access: MFT iteration is mostly sequential, so read ahead.
            self.fill_cache(self.pos, 1 << 20)?;
            if self.cache_len > 0 {
                let n = want.min(self.cache_len);
                buf[..n].copy_from_slice(&self.cache[..n]);
                self.pos += n as u64;
                return Ok(n);
            }
            return Ok(0);
        }

        // Backward/random access (parent records): read only what was asked for.
        self.read_logical(self.pos, &mut buf[..want])?;
        self.pos += want as u64;
        Ok(want)
    }
}

impl std::io::Seek for MftStream {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        use std::io::SeekFrom;

        let new = match pos {
            SeekFrom::Start(n) => n as i128,
            SeekFrom::End(n) => self.len as i128 + n as i128,
            SeekFrom::Current(n) => self.pos as i128 + n as i128,
        };
        if new < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "negative MFT seek",
            ));
        }
        self.pos = new as u64;
        Ok(self.pos)
    }
}

/// Read from a logical stream described by `extents`: follow each extent and
/// zero-fill sparse ones. Shared by [`MftStream`] and by the attribute-list
/// reader, which needs to pull data before the stream exists.
fn read_extents(
    file: &mut std::fs::File,
    sector_size: u64,
    cluster_size: u64,
    extents: &[Extent],
    offset: u64,
    buf: &mut [u8],
) -> std::io::Result<()> {
    if extents.is_empty() && !buf.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "MFT 数据运行为空",
        ));
    }
    let mut done = 0usize;
    while done < buf.len() {
        let at = offset.saturating_add(done as u64);
        let index = extents.partition_point(|e| e.start <= at);
        if index == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "MFT 偏移不在任何数据运行内",
            ));
        }
        let extent = extents[index - 1];
        let within = at - extent.start;
        if within >= extent.len {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "MFT 数据运行存在缺口",
            ));
        }
        let take = (buf.len() - done).min((extent.len - within) as usize);
        match extent.lcn {
            Some(lcn) => {
                let volume_offset = lcn.saturating_mul(cluster_size).saturating_add(within);
                read_volume_aligned(
                    file,
                    sector_size,
                    volume_offset,
                    &mut buf[done..done + take],
                )?;
            }
            None => buf[done..done + take].fill(0),
        }
        done += take;
    }
    Ok(())
}

/// One piece of the `$MFT` runlist. A huge `$MFT` can have its unnamed `$DATA`
/// split across extension records via `$ATTRIBUTE_LIST`; every piece's runlist
/// is relative to its own `start_vcn`.
#[derive(Clone, Debug)]
struct RunSegment {
    start_vcn: u64,
    runs: Vec<mft::attribute::data_run::DataRun>,
}

impl RunSegment {
    /// First VCN after this segment.
    fn end_vcn(&self) -> u64 {
        self.runs.iter().fold(self.start_vcn, |vcn, run| {
            vcn.saturating_add(run.lcn_length)
        })
    }
}

/// What [`open_mft`] had to do to obtain a usable stream; shown by `--diag`.
#[derive(Clone, Debug, Default)]
pub struct MftInfo {
    /// Runlist segments merged (1 means a contiguous `$MFT`).
    pub segments: usize,
    /// `$MFT`'s `$DATA` was split via `$ATTRIBUTE_LIST`.
    pub used_attribute_list: bool,
    /// Record 0 came from `$MFTMirr` because the primary copy was unreadable.
    pub used_mirror: bool,
    /// Bytes dropped because `MftValidDataLength` was not record aligned.
    pub truncated_tail: u64,
    /// `$ATTRIBUTE_LIST` entries whose extension record could not be read.
    pub unread_segments: usize,
}

impl MftInfo {
    fn describe(&self) -> String {
        let mut parts = Vec::new();
        if self.segments > 1 {
            parts.push(format!("{} 段数据运行", self.segments));
        }
        if self.used_attribute_list {
            parts.push("$ATTRIBUTE_LIST 拆分".to_string());
        }
        if self.used_mirror {
            parts.push("记录 0 来自 $MFTMirr".to_string());
        }
        if self.truncated_tail > 0 {
            parts.push(format!("尾部截断 {} 字节", self.truncated_tail));
        }
        if self.unread_segments > 0 {
            parts.push(format!("{} 段无法读取", self.unread_segments));
        }
        if parts.is_empty() {
            "连续".to_string()
        } else {
            parts.join("，")
        }
    }
}

/// Unnamed `$DATA` segments of an MFT record (record 0 or an extension record).
fn data_segments(entry: &mft::MftEntry) -> Vec<RunSegment> {
    let mut out = Vec::new();
    for attr in entry.iter_attributes() {
        let Ok(attr) = attr else { continue };
        if attr.header.type_code != mft::attribute::MftAttributeType::DATA
            || attr.header.name_size != 0
        {
            continue;
        }
        // Only the first record of an attribute has the sizes; continuations are
        // identified by a non-zero lowest VCN.
        let start_vcn = match &attr.header.residential_header {
            mft::attribute::header::ResidentialHeader::NonResident(nr) => nr.vnc_first,
            _ => 0,
        };
        if let Some(data) = attr.data.as_data_runs()
            && !data.data_runs.is_empty()
        {
            out.push(RunSegment {
                start_vcn,
                runs: data.data_runs.clone(),
            });
        }
    }
    out
}

/// Highest byte offset covered by the known segments.
fn covered_bytes(segments: &[RunSegment], cluster_size: u64) -> u64 {
    segments
        .iter()
        .map(RunSegment::end_vcn)
        .max()
        .unwrap_or(0)
        .saturating_mul(cluster_size)
}

/// Permissive conversion used while the runlist is still being assembled: sort
/// by VCN and skip overlapping runs instead of failing.
fn segments_to_extents(segments: &[RunSegment], cluster_size: u64) -> Vec<Extent> {
    use mft::attribute::data_run::RunType;

    let mut ordered: Vec<&RunSegment> = segments.iter().collect();
    ordered.sort_by_key(|segment| segment.start_vcn);
    let mut extents = Vec::new();
    for segment in ordered {
        let mut vcn = segment.start_vcn;
        for run in &segment.runs {
            let len = run.lcn_length.saturating_mul(cluster_size);
            if len > 0 {
                extents.push(Extent {
                    start: vcn.saturating_mul(cluster_size),
                    len,
                    lcn: match run.run_type {
                        RunType::Standard => Some(run.lcn_offset),
                        RunType::Sparse => None,
                    },
                });
            }
            vcn = vcn.saturating_add(run.lcn_length);
        }
    }
    extents.sort_by_key(|extent| extent.start);
    extents
}

/// Strict validation: contiguous from VCN 0, no gaps, no overlaps, and enough
/// bytes to cover the declared `$MFT` length.
fn validate_segments(
    segments: &[RunSegment],
    cluster_size: u64,
    expected_len: u64,
    record_size: u64,
) -> Result<(Vec<Extent>, u64), String> {
    use mft::attribute::data_run::RunType;

    if segments.is_empty() {
        return Err("$MFT 没有可用的 $DATA 数据运行".to_string());
    }
    let mut ordered: Vec<&RunSegment> = segments.iter().collect();
    ordered.sort_by_key(|segment| segment.start_vcn);
    if ordered[0].start_vcn != 0 {
        return Err(format!(
            "$MFT 数据运行不是从 VCN 0 开始（起点 VCN {}）",
            ordered[0].start_vcn
        ));
    }

    let mut extents: Vec<Extent> = Vec::new();
    let mut vcn = 0u64;
    for segment in ordered {
        if segment.start_vcn < vcn {
            if segment.end_vcn() <= vcn {
                continue; // duplicate piece, nothing new
            }
            return Err(format!(
                "$MFT 数据运行重叠（VCN {} 小于已覆盖的 {}）",
                segment.start_vcn, vcn
            ));
        }
        if segment.start_vcn > vcn {
            return Err(format!(
                "$MFT 数据运行存在缺口（VCN {}..{}）",
                vcn, segment.start_vcn
            ));
        }
        for run in &segment.runs {
            let len = run.lcn_length.saturating_mul(cluster_size);
            if len == 0 {
                continue;
            }
            if let RunType::Standard = run.run_type {
                run.lcn_offset
                    .checked_mul(cluster_size)
                    .and_then(|offset| offset.checked_add(len))
                    .ok_or_else(|| "$MFT 数据运行的磁盘偏移溢出".to_string())?;
            }
            extents.push(Extent {
                start: vcn.saturating_mul(cluster_size),
                len,
                lcn: match run.run_type {
                    RunType::Standard => Some(run.lcn_offset),
                    RunType::Sparse => None,
                },
            });
            vcn = vcn.saturating_add(run.lcn_length);
        }
    }
    let covered = vcn.saturating_mul(cluster_size);
    // `MftValidDataLength` can be a little ahead of the runlist on a dirty
    // volume; a shortfall of less than one record is harmless (the stream is
    // clamped to what the runs actually cover).
    if covered + record_size <= expected_len {
        return Err(format!(
            "$MFT 数据运行不完整：覆盖 {:.1} MB，需要 {:.1} MB",
            covered as f64 / 1_048_576.0,
            expected_len as f64 / 1_048_576.0
        ));
    }
    Ok((extents, covered))
}

/// Read `len` bytes described by a raw runlist (used for a non-resident
/// `$ATTRIBUTE_LIST`, which lives outside the MFT).
#[cfg(windows)]
fn read_via_runs(
    file: &mut std::fs::File,
    geometry: &VolumeGeometry,
    runs: &[mft::attribute::data_run::DataRun],
    len: u64,
) -> std::io::Result<Vec<u8>> {
    let segment = RunSegment {
        start_vcn: 0,
        runs: runs.to_vec(),
    };
    let extents = segments_to_extents(&[segment], geometry.cluster_size);
    let mut bytes = vec![0u8; len as usize];
    read_extents(
        file,
        geometry.sector_size,
        geometry.cluster_size,
        &extents,
        0,
        &mut bytes,
    )?;
    Ok(bytes)
}

/// `(lowest_vcn, record_number)` pairs for the unnamed `$DATA` from an
/// `$ATTRIBUTE_LIST`. Handles both resident lists (inline) and non-resident
/// ones (clusters outside the MFT).
#[cfg(windows)]
fn attribute_list_entries(
    file: &mut std::fs::File,
    geometry: &VolumeGeometry,
    entry: &mft::MftEntry,
) -> Result<Vec<(u64, u64)>, String> {
    use mft::attribute::header::ResidentialHeader;
    use mft::attribute::x20::AttributeListAttr;

    let mut out: Vec<(u64, u64)> = Vec::new();
    for attr in entry.iter_attributes() {
        let Ok(attr) = attr else { continue };
        if attr.header.type_code != mft::attribute::MftAttributeType::AttributeList {
            continue;
        }
        match &attr.header.residential_header {
            ResidentialHeader::Resident(_) => {
                let Some(list) = attr.data.as_attribute_list() else {
                    continue;
                };
                for item in &list.entries {
                    if item.attribute_type == 0x80 && item.name_length == 0 {
                        out.push((item.lowest_vcn, item.segment_reference.entry));
                    }
                }
            }
            ResidentialHeader::NonResident(nr) => {
                let len = nr.valid_data_length.min(nr.file_size);
                if len == 0 || len > 64 * 1024 * 1024 {
                    continue;
                }
                let Some(runs) = attr.data.as_data_runs() else {
                    continue;
                };
                let bytes = read_via_runs(file, geometry, &runs.data_runs, len)
                    .map_err(|err| format!("读取 $ATTRIBUTE_LIST 失败: {err}"))?;
                if let Ok(list) = AttributeListAttr::from_slice(&bytes) {
                    for item in &list.entries {
                        if item.attribute_type == 0x80 && item.name_length == 0 {
                            out.push((item.lowest_vcn, item.segment_reference.entry));
                        }
                    }
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// Assemble the `$MFT` runlist from record 0 and, when the `$DATA` attribute is
/// split, from the extension records named by its `$ATTRIBUTE_LIST`.
#[cfg(windows)]
fn mft_segments(
    file: &mut std::fs::File,
    geometry: &VolumeGeometry,
    record_zero: &[u8],
) -> Result<(Vec<RunSegment>, MftInfo), String> {
    use std::collections::HashSet;

    let entry = mft::MftEntry::from_buffer(record_zero.to_vec(), 0)
        .map_err(|err| format!("解析 $MFT 记录失败: {err}"))?;
    let mut segments = data_segments(&entry);
    if segments.is_empty() {
        return Err("$MFT 记录缺少未命名 $DATA 属性".to_string());
    }
    let mut info = MftInfo::default();
    if covered_bytes(&segments, geometry.cluster_size) >= geometry.mft_valid_len {
        info.segments = segments.len();
        return Ok((segments, info));
    }

    let mut pending = attribute_list_entries(file, geometry, &entry)?;
    if pending.is_empty() {
        return Err(format!(
            "$MFT 数据运行不完整（覆盖 {:.1} MB，需要 {:.1} MB），且没有可用的 $ATTRIBUTE_LIST",
            covered_bytes(&segments, geometry.cluster_size) as f64 / 1_048_576.0,
            geometry.mft_valid_len as f64 / 1_048_576.0
        ));
    }
    info.used_attribute_list = true;

    let mut tried: HashSet<u64> = HashSet::new();
    let mut failed = 0usize;
    // Each pass can read records that only became reachable after the previous
    // pass extended the runlist. A handful of passes is plenty (real splits use
    // one or two extension records).
    for _pass in 0..8 {
        let extents = segments_to_extents(&segments, geometry.cluster_size);
        let covered = covered_bytes(&segments, geometry.cluster_size);
        let mut retry = Vec::new();
        let mut progressed = false;
        for (lowest_vcn, record) in pending {
            if record == 0 || tried.contains(&record) {
                continue;
            }
            let offset = record.saturating_mul(geometry.record_size);
            if offset.saturating_add(geometry.record_size) > covered {
                retry.push((lowest_vcn, record));
                continue;
            }
            tried.insert(record);
            let mut buffer = vec![0u8; geometry.record_size as usize];
            let read = read_extents(
                file,
                geometry.sector_size,
                geometry.cluster_size,
                &extents,
                offset,
                &mut buffer,
            );
            if read.is_err() {
                failed += 1;
                continue;
            }
            let Ok(extension) = mft::MftEntry::from_buffer(buffer, record) else {
                failed += 1;
                continue;
            };
            let mut added = false;
            for segment in data_segments(&extension) {
                if segments
                    .iter()
                    .any(|known| known.start_vcn == segment.start_vcn)
                {
                    continue;
                }
                segments.push(segment);
                added = true;
            }
            if added {
                progressed = true;
            }
        }
        pending = retry;
        if pending.is_empty() || !progressed {
            break;
        }
    }
    info.segments = segments.len();
    info.unread_segments = pending.len() + failed;
    Ok((segments, info))
}

#[cfg(windows)]
struct VolumeGeometry {
    sector_size: u64,
    cluster_size: u64,
    record_size: u64,
    mft_lcn: u64,
    /// `$MFTMirr` start; `None` when the volume reports an implausible value.
    mft_mirror_lcn: Option<u64>,
    mft_valid_len: u64,
    volume_bytes: u64,
    /// Bytes dropped because `MftValidDataLength` was not record aligned.
    truncated_tail: u64,
}

fn is_power_of_two(value: u64) -> bool {
    value != 0 && value.is_power_of_two()
}

#[cfg(windows)]
fn volume_geometry(volume: char) -> Result<VolumeGeometry, String> {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{FSCTL_GET_NTFS_VOLUME_DATA, NTFS_VOLUME_DATA_BUFFER};

    let handle = win_volume::open_volume(volume)?;
    let mut buf = [0u64; 32];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_GET_NTFS_VOLUME_DATA,
            std::ptr::null(),
            0,
            buf.as_mut_ptr() as *mut c_void,
            size_of_val(&buf) as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    let err = std::io::Error::last_os_error();
    unsafe { CloseHandle(handle) };
    if ok == 0 || returned < size_of::<NTFS_VOLUME_DATA_BUFFER>() as u32 {
        return Err(format!(
            "读取 NTFS 卷信息失败（不是 NTFS 卷或以管理员权限运行）: {err}"
        ));
    }
    let data = unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const NTFS_VOLUME_DATA_BUFFER) };

    // Bad/corrupt volume headers must fail here, not produce a giant bogus stream.
    let sector_size = data.BytesPerSector as u64;
    if !(512..=4096).contains(&sector_size) || !is_power_of_two(sector_size) {
        return Err(format!("NTFS 卷扇区大小异常: {sector_size}"));
    }
    let cluster_size = data.BytesPerCluster as u64;
    if !(sector_size..=8 * 1024 * 1024).contains(&cluster_size) || !is_power_of_two(cluster_size) {
        return Err(format!("NTFS 卷簇大小异常: {cluster_size}"));
    }
    let record_size = if data.BytesPerFileRecordSegment == 0 {
        1024
    } else {
        data.BytesPerFileRecordSegment as u64
    };
    if !(512..=65536).contains(&record_size) || !is_power_of_two(record_size) {
        return Err(format!("NTFS MFT 记录大小异常: {record_size}"));
    }
    let volume_bytes = (data.NumberSectors.max(0) as u64).saturating_mul(sector_size);
    if volume_bytes == 0 {
        return Err("NTFS 卷扇区数为 0".to_string());
    }
    if data.MftStartLcn <= 0 {
        return Err(format!("NTFS $MFT 起始簇异常: {}", data.MftStartLcn));
    }
    let mft_lcn = data.MftStartLcn as u64;
    let mft_offset = mft_lcn
        .checked_mul(cluster_size)
        .ok_or_else(|| "NTFS $MFT 偏移溢出".to_string())?;
    if mft_offset.saturating_add(record_size) > volume_bytes {
        return Err("NTFS $MFT 起始位置超出卷范围".to_string());
    }
    let raw_len = data.MftValidDataLength.max(0) as u64;
    if raw_len == 0 || raw_len > volume_bytes {
        return Err(format!(
            "NTFS MFT 有效长度异常: {:.1} MB（卷 {:.1} MB）",
            raw_len as f64 / 1_048_576.0,
            volume_bytes as f64 / 1_048_576.0
        ));
    }
    let truncated_tail = raw_len % record_size;
    let mft_valid_len = raw_len - truncated_tail;
    if mft_valid_len == 0 {
        return Err("NTFS MFT 有效长度为 0".to_string());
    }
    let mft_mirror_lcn = (data.Mft2StartLcn > 0)
        .then_some(data.Mft2StartLcn as u64)
        .filter(|&lcn| {
            lcn.saturating_mul(cluster_size).saturating_add(record_size) <= volume_bytes
        });

    Ok(VolumeGeometry {
        sector_size,
        cluster_size,
        record_size,
        mft_lcn,
        mft_mirror_lcn,
        mft_valid_len,
        volume_bytes,
        truncated_tail,
    })
}

#[cfg(windows)]
pub fn volume_valid_data_len(volume: char) -> Result<u64, String> {
    volume_geometry(volume).map(|geometry| geometry.mft_valid_len)
}

fn read_volume_aligned(
    file: &mut std::fs::File,
    sector: u64,
    offset: u64,
    buf: &mut [u8],
) -> std::io::Result<()> {
    use std::io::{Read as _, Seek as _, SeekFrom};

    let sector = sector.max(1);
    let start = offset / sector * sector;
    let end = offset
        .saturating_add(buf.len() as u64)
        .div_ceil(sector)
        .saturating_mul(sector);
    let mut tmp = vec![0u8; (end - start) as usize];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut tmp)?;
    let skip = (offset - start) as usize;
    buf.copy_from_slice(&tmp[skip..skip + buf.len()]);
    Ok(())
}

/// Read record 0 from `offset`, accepting only a plausible `FILE` record.
#[cfg(windows)]
fn read_record_zero(
    file: &mut std::fs::File,
    geometry: &VolumeGeometry,
    offset: u64,
) -> std::io::Result<Vec<u8>> {
    if offset == 0 || offset.saturating_add(geometry.record_size) > geometry.volume_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "记录 0 位置超出卷范围",
        ));
    }
    let mut buffer = vec![0u8; geometry.record_size as usize];
    read_volume_aligned(file, geometry.sector_size, offset, &mut buffer)?;
    if &buffer[..4] != b"FILE" {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("记录 0 签名异常: {:02x?}", &buffer[..4]),
        ));
    }
    Ok(buffer)
}

#[cfg(windows)]
fn open_mft(volume: char) -> Result<(MftParser<MftStream>, MftInfo), String> {
    use std::os::windows::io::FromRawHandle;

    let geometry = volume_geometry(volume)?;
    let handle = win_volume::open_volume(volume)?;
    // SAFETY: the handle is valid and owned by the File from here on.
    let mut volume_file = unsafe { std::fs::File::from_raw_handle(handle) };

    // The primary record 0 can be unreadable on a dirty volume; $MFTMirr holds
    // a copy of the first few MFT records, including record 0.
    let primary_offset = geometry.mft_lcn.saturating_mul(geometry.cluster_size);
    let mut info = MftInfo {
        truncated_tail: geometry.truncated_tail,
        ..MftInfo::default()
    };
    let record_zero = match read_record_zero(&mut volume_file, &geometry, primary_offset) {
        Ok(record) => record,
        Err(primary_error) => {
            let mirror_offset = geometry
                .mft_mirror_lcn
                .map(|lcn| lcn.saturating_mul(geometry.cluster_size));
            match mirror_offset.map(|offset| read_record_zero(&mut volume_file, &geometry, offset))
            {
                Some(Ok(record)) => {
                    info.used_mirror = true;
                    record
                }
                Some(Err(mirror_error)) => {
                    return Err(format!(
                        "读取 $MFT 记录失败: {primary_error}；$MFTMirr 也失败: {mirror_error}"
                    ));
                }
                None => return Err(format!("读取 $MFT 记录失败: {primary_error}")),
            }
        }
    };

    let (segments, merged) = mft_segments(&mut volume_file, &geometry, &record_zero)?;
    info.segments = merged.segments;
    info.used_attribute_list = merged.used_attribute_list;
    info.unread_segments = merged.unread_segments;

    let (extents, covered) = validate_segments(
        &segments,
        geometry.cluster_size,
        geometry.mft_valid_len,
        geometry.record_size,
    )?;
    let stream = MftStream {
        volume: volume_file,
        sector_size: geometry.sector_size,
        cluster_size: geometry.cluster_size,
        extents,
        len: geometry.mft_valid_len.min(covered),
        pos: 0,
        cache: Vec::new(),
        cache_start: 0,
        cache_len: 0,
    };
    let parser = MftParser::from_read_seek(stream, Some(geometry.mft_valid_len))
        .map_err(|err| format!("解析 $MFT 失败: {err}"))?;
    Ok((parser, info))
}
#[cfg(windows)]
mod win_volume {
    use windows_sys::Win32::Foundation::{
        GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };

    pub(super) fn open_volume(volume: char) -> Result<HANDLE, String> {
        let path = format!("\\\\.\\{}:", volume);
        let wide = super::wide(&path);
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                share,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            return Ok(handle);
        }
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                share,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(format!(
                "无法打开卷 {path}（需要管理员权限）: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(handle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::normalize_path_str;

    fn fixture() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ntfs1-gen2.MFT")
    }

    use std::path::Path;

    fn scan() -> Index {
        let mut parser = MftParser::from_path(fixture()).unwrap();
        let mut index = Index::new();
        let mut stats = WalkStats::default();
        scan_parser(
            &mut parser,
            'C',
            &["c:\\".to_string()],
            &BuildOptions::default(),
            &mut index,
            &mut stats,
            &mut |_| {},
        )
        .unwrap();
        index.rebuild_lookup();
        index
    }

    /// Serve the fixture's MFT bytes through a synthetic volume with the given
    /// extents, exercising `MftStream` + the parser + `scan_parser` end to end.
    fn scan_through_stream(extents: Vec<Extent>, cluster: u64) -> Vec<String> {
        use std::io::Write as _;

        let bytes = std::fs::read(fixture()).unwrap();
        let volume_len = extents
            .iter()
            .filter_map(|e| e.lcn.map(|lcn| lcn * cluster + e.len))
            .max()
            .unwrap_or(0)
            .max(bytes.len() as u64);
        let mut volume = vec![0u8; volume_len as usize];
        for extent in &extents {
            let start = extent.start as usize;
            let end = (extent.start + extent.len) as usize;
            if let Some(lcn) = extent.lcn {
                let at = (lcn * cluster) as usize;
                volume[at..at + (end - start)].copy_from_slice(&bytes[start..end]);
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "fs-mft-volume-{}-{}",
            std::process::id(),
            extents.len()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("volume.bin");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(&volume).unwrap();
        file.sync_all().unwrap();
        drop(file);

        let stream = MftStream {
            volume: std::fs::File::open(&path).unwrap(),
            sector_size: 512,
            cluster_size: cluster,
            extents,
            len: bytes.len() as u64,
            pos: 0,
            cache: Vec::new(),
            cache_start: 0,
            cache_len: 0,
        };
        let mut parser = MftParser::from_read_seek(stream, Some(bytes.len() as u64)).unwrap();
        let mut index = Index::new();
        let mut stats = WalkStats::default();
        scan_parser(
            &mut parser,
            'C',
            &["c:\\".to_string()],
            &BuildOptions::default(),
            &mut index,
            &mut stats,
            &mut |_| {},
        )
        .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();

        let mut paths: Vec<String> = index.iter().map(|(_, p)| p.to_ascii_lowercase()).collect();
        paths.sort();
        paths
    }

    fn fixture_paths() -> Vec<String> {
        let index = scan();
        let mut paths: Vec<String> = index.iter().map(|(_, p)| p.to_ascii_lowercase()).collect();
        paths.sort();
        paths
    }

    #[test]
    fn parses_fixture_through_contiguous_stream() {
        let bytes_len = std::fs::metadata(fixture()).unwrap().len();
        let extents = vec![Extent {
            start: 0,
            len: bytes_len,
            lcn: Some(0),
        }];
        assert_eq!(scan_through_stream(extents, 4096), fixture_paths());
    }

    #[test]
    fn parses_fixture_through_fragmented_stream() {
        let bytes_len = std::fs::metadata(fixture()).unwrap().len();
        let split = 5 * 4096;
        let extents = vec![
            Extent {
                start: 0,
                len: split,
                lcn: Some(1),
            },
            Extent {
                start: split,
                len: bytes_len - split,
                lcn: Some(20),
            },
        ];
        assert_eq!(scan_through_stream(extents, 4096), fixture_paths());
    }

    #[test]
    fn parses_record_zero_data_runs_from_fixture() {
        let mut data = std::fs::read(fixture()).unwrap();
        data.truncate(1024);
        let entry = mft::MftEntry::from_buffer(data, 0).unwrap();
        let segments = data_segments(&entry);
        assert_eq!(segments.len(), 1, "fixture $MFT is a single runlist");
        let runs = &segments[0].runs;
        assert!(!runs.is_empty());
        let (extents, covered) = extents_from_runs(runs, 4096);
        assert!(!extents.is_empty());
        assert!(covered > 0);
        // Extents must be contiguous in VCN order.
        let mut expected = 0u64;
        for extent in &extents {
            assert_eq!(extent.start, expected);
            expected += extent.len;
        }
        assert_eq!(expected, covered);
    }

    #[test]
    fn data_runs_become_extents() {
        use mft::attribute::data_run::{DataRun, RunType};

        let runs = vec![
            DataRun {
                lcn_offset: 100,
                lcn_length: 2,
                run_type: RunType::Standard,
            },
            DataRun {
                lcn_offset: 0,
                lcn_length: 1,
                run_type: RunType::Sparse,
            },
            DataRun {
                lcn_offset: 105,
                lcn_length: 3,
                run_type: RunType::Standard,
            },
        ];
        let (extents, covered) = extents_from_runs(&runs, 4096);
        assert_eq!(covered, 6 * 4096);
        assert_eq!(extents.len(), 3);
        assert_eq!(extents[0].lcn, Some(100));
        assert_eq!(extents[1].lcn, None);
        assert_eq!(extents[1].start, 2 * 4096);
        assert_eq!(extents[2].start, 3 * 4096);
        assert_eq!(extents[2].lcn, Some(105));
    }

    #[test]
    fn mft_stream_reads_fragmented_extents() {
        use std::io::{Read, Seek, SeekFrom};

        let dir = std::env::temp_dir().join(format!("fs-mft-stream-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("volume.bin");
        let mut data = vec![0u8; 512 * 8];
        data[512..1536].fill(b'A');
        data[2048..2560].fill(b'B');
        std::fs::write(&path, &data).unwrap();

        let extents = vec![
            Extent {
                start: 0,
                len: 1024,
                lcn: Some(1),
            },
            Extent {
                start: 1024,
                len: 512,
                lcn: Some(4),
            },
            Extent {
                start: 1536,
                len: 512,
                lcn: None,
            },
        ];
        let mut stream = MftStream {
            volume: std::fs::File::open(&path).unwrap(),
            sector_size: 512,
            cluster_size: 512,
            extents,
            len: 2048,
            pos: 0,
            cache: Vec::new(),
            cache_start: 0,
            cache_len: 0,
        };

        let mut out = vec![0u8; 2048];
        stream.read_exact(&mut out).unwrap();
        assert!(out[..1024].iter().all(|&b| b == b'A'));
        assert!(out[1024..1536].iter().all(|&b| b == b'B'));
        assert!(out[1536..].iter().all(|&b| b == 0));

        // Unaligned read that stays inside the first extent.
        stream.seek(SeekFrom::Start(1000)).unwrap();
        let mut small = [0u8; 20];
        stream.read_exact(&mut small).unwrap();
        assert!(small.iter().all(|&b| b == b'A'));

        // A read that crosses into the second extent gets 'B' after 24 bytes.
        stream.seek(SeekFrom::Start(1000)).unwrap();
        let mut crossing = [0u8; 40];
        stream.read_exact(&mut crossing).unwrap();
        assert!(crossing[..24].iter().all(|&b| b == b'A'));
        assert!(crossing[24..].iter().all(|&b| b == b'B'));

        stream.seek(SeekFrom::End(-1)).unwrap();
        let mut last = [1u8; 1];
        stream.read_exact(&mut last).unwrap();
        assert_eq!(last[0], 0);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn run(lengths: &[(u64, u64)]) -> Vec<mft::attribute::data_run::DataRun> {
        use mft::attribute::data_run::{DataRun, RunType};
        lengths
            .iter()
            .map(|&(lcn, clusters)| DataRun {
                lcn_offset: lcn,
                lcn_length: clusters,
                run_type: RunType::Standard,
            })
            .collect()
    }

    fn segment(start_vcn: u64, runs: Vec<mft::attribute::data_run::DataRun>) -> RunSegment {
        RunSegment { start_vcn, runs }
    }

    #[test]
    fn segments_merge_into_extents() {
        // Two pieces: VCN 0..2 at LCN 10, VCN 2..5 at LCN 40.
        let segments = vec![segment(2, run(&[(40, 3)])), segment(0, run(&[(10, 2)]))];
        let (extents, covered) = validate_segments(&segments, 1024, 5 * 1024, 1024).unwrap();
        assert_eq!(covered, 5 * 1024);
        assert_eq!(extents.len(), 2);
        assert_eq!(extents[0].start, 0);
        assert_eq!(extents[0].lcn, Some(10));
        assert_eq!(extents[1].start, 2 * 1024);
        assert_eq!(extents[1].lcn, Some(40));
    }

    #[test]
    fn segments_reject_gaps_overlaps_and_short_coverage() {
        // A gap between VCN 1 and 2.
        let gapped = vec![segment(0, run(&[(10, 1)])), segment(2, run(&[(30, 1)]))];
        let err = validate_segments(&gapped, 1024, 3 * 1024, 1024).unwrap_err();
        assert!(err.contains("缺口"), "{err}");

        // Overlapping pieces.
        let overlap = vec![segment(0, run(&[(10, 2)])), segment(1, run(&[(30, 2)]))];
        let err = validate_segments(&overlap, 1024, 3 * 1024, 1024).unwrap_err();
        assert!(err.contains("重叠"), "{err}");

        // Valid runs that do not reach the declared length.
        let short = vec![segment(0, run(&[(10, 1)]))];
        let err = validate_segments(&short, 1024, 2 * 1024, 1024).unwrap_err();
        assert!(err.contains("不完整"), "{err}");

        // Not starting at VCN 0.
        let late = vec![segment(1, run(&[(10, 1)]))];
        let err = validate_segments(&late, 1024, 1024, 1024).unwrap_err();
        assert!(err.contains("VCN 0"), "{err}");
    }

    #[test]
    fn sparse_runs_are_zero_filled() {
        use mft::attribute::data_run::{DataRun, RunType};
        let segments = vec![
            segment(0, run(&[(10, 1)])),
            segment(
                1,
                vec![DataRun {
                    lcn_offset: 0,
                    lcn_length: 2,
                    run_type: RunType::Sparse,
                }],
            ),
        ];
        let (extents, covered) = validate_segments(&segments, 1024, 3 * 1024, 1024).unwrap();
        assert_eq!(covered, 3 * 1024);
        assert_eq!(extents[1].lcn, None);
    }

    /// Synthetic MFT whose unnamed `$DATA` is split by an `$ATTRIBUTE_LIST`:
    /// record 0 describes VCN 0..1, extension record 1 describes VCN 1..4.
    #[test]
    fn attribute_list_extends_a_split_mft() {
        use std::io::{Read as _, Seek as _};

        const SECTOR: u64 = 512;
        const CLUSTER: u64 = 1024;
        const RECORD: usize = 1024;

        // Logical stream: 4 records.
        let mut record0 = mft_record_bytes(&[
            resident_attr(0x20, &attr_list_entry(2, 1)),
            nonresident_attr(0x80, 0, 1, &encode_runs(&[(2, Some(100))]), 4 * 1024),
        ]);
        let record1 = mft_record_bytes(&[nonresident_attr(
            0x80,
            2,
            3,
            &encode_runs(&[(2, Some(300))]),
            4 * 1024,
        )]);
        let record2 = mft_record_bytes(&[]);
        let record3 = mft_record_bytes(&[]);
        // Fixups must match the bytes already in each sector.
        finalize_fixups(&mut record0);
        let mut record1 = record1;
        finalize_fixups(&mut record1);
        let mut record2 = record2;
        finalize_fixups(&mut record2);
        let mut record3 = record3;
        finalize_fixups(&mut record3);
        assert_eq!(record0.len(), RECORD);

        let mut volume = vec![0u8; 304 * CLUSTER as usize];
        let put = |volume: &mut Vec<u8>, lcn: u64, bytes: &[u8]| {
            let at = (lcn * CLUSTER) as usize;
            volume[at..at + bytes.len()].copy_from_slice(bytes);
        };
        put(&mut volume, 100, &record0);
        put(&mut volume, 101, &record1);
        put(&mut volume, 300, &record2);
        put(&mut volume, 301, &record3);

        let dir = std::env::temp_dir().join(format!("fs-attrlist-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("volume.bin");
        std::fs::write(&path, &volume).unwrap();
        let mut file = std::fs::File::open(&path).unwrap();

        let geometry = VolumeGeometry {
            sector_size: SECTOR,
            cluster_size: CLUSTER,
            record_size: RECORD as u64,
            mft_lcn: 100,
            mft_mirror_lcn: None,
            mft_valid_len: 4 * RECORD as u64,
            volume_bytes: volume.len() as u64,
            truncated_tail: 0,
        };
        let (segments, info) = mft_segments(&mut file, &geometry, &record0).unwrap();
        assert!(info.used_attribute_list);
        assert_eq!(segments.len(), 2);

        let (extents, covered) =
            validate_segments(&segments, CLUSTER, geometry.mft_valid_len, 1024).unwrap();
        assert_eq!(covered, 4 * RECORD as u64);

        let mut stream = MftStream {
            volume: std::fs::File::open(&path).unwrap(),
            sector_size: SECTOR,
            cluster_size: CLUSTER,
            extents,
            len: geometry.mft_valid_len,
            pos: 0,
            cache: Vec::new(),
            cache_start: 0,
            cache_len: 0,
        };
        let mut out = vec![0u8; 4 * RECORD];
        stream.read_exact(&mut out).unwrap();
        assert_eq!(&out[..RECORD], record0.as_slice());
        assert_eq!(&out[RECORD..2 * RECORD], record1.as_slice());
        assert_eq!(&out[2 * RECORD..3 * RECORD], record2.as_slice());

        // The merged stream is accepted by the real parser.
        stream.seek(std::io::SeekFrom::Start(0)).unwrap();
        let parser = mft::MftParser::from_read_seek(stream, Some(geometry.mft_valid_len)).unwrap();
        assert_eq!(parser.get_entry_count(), 4);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn mft_record_bytes(attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut record = vec![0u8; 1024];
        record[0..4].copy_from_slice(b"FILE");
        record[4..6].copy_from_slice(&0x30u16.to_le_bytes());
        record[6..8].copy_from_slice(&3u16.to_le_bytes());
        record[16..18].copy_from_slice(&1u16.to_le_bytes());
        record[18..20].copy_from_slice(&1u16.to_le_bytes());
        record[20..22].copy_from_slice(&0x38u16.to_le_bytes());
        record[22..24].copy_from_slice(&1u16.to_le_bytes());
        record[28..32].copy_from_slice(&1024u32.to_le_bytes());
        let mut offset = 0x38usize;
        for attr in attrs {
            record[offset..offset + attr.len()].copy_from_slice(attr);
            offset += attr.len();
        }
        record[offset..offset + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        offset += 4;
        record[24..28].copy_from_slice(&(offset as u32).to_le_bytes());
        record
    }

    fn finalize_fixups(record: &mut [u8]) {
        let at = 0x30usize;
        let first = u16::from_le_bytes([record[510], record[511]]);
        let second = u16::from_le_bytes([record[1022], record[1023]]);
        record[at..at + 2].copy_from_slice(&1u16.to_le_bytes());
        record[at + 2..at + 4].copy_from_slice(&first.to_le_bytes());
        record[at + 4..at + 6].copy_from_slice(&second.to_le_bytes());
    }

    fn resident_attr(type_code: u32, value: &[u8]) -> Vec<u8> {
        let header = 24usize;
        let len = (header + value.len() + 7) & !7;
        let mut attr = vec![0u8; len];
        attr[0..4].copy_from_slice(&type_code.to_le_bytes());
        attr[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        attr[8] = 0;
        attr[14..16].copy_from_slice(&1u16.to_le_bytes());
        attr[16..20].copy_from_slice(&(value.len() as u32).to_le_bytes());
        attr[20..22].copy_from_slice(&(header as u16).to_le_bytes());
        attr[header..header + value.len()].copy_from_slice(value);
        attr
    }

    fn nonresident_attr(
        type_code: u32,
        start_vcn: u64,
        end_vcn: u64,
        runs: &[u8],
        file_size: u64,
    ) -> Vec<u8> {
        let header = 0x40usize;
        let len = (header + runs.len() + 8 + 7) & !7;
        let mut attr = vec![0u8; len];
        attr[0..4].copy_from_slice(&type_code.to_le_bytes());
        attr[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        attr[8] = 1;
        attr[14..16].copy_from_slice(&1u16.to_le_bytes());
        attr[16..24].copy_from_slice(&start_vcn.to_le_bytes());
        attr[24..32].copy_from_slice(&end_vcn.to_le_bytes());
        attr[32..34].copy_from_slice(&(header as u16).to_le_bytes());
        attr[40..48].copy_from_slice(&(file_size).to_le_bytes());
        attr[48..56].copy_from_slice(&file_size.to_le_bytes());
        attr[56..64].copy_from_slice(&file_size.to_le_bytes());
        attr[header..header + runs.len()].copy_from_slice(runs);
        attr
    }

    fn attr_list_entry(lowest_vcn: u64, record: u64) -> Vec<u8> {
        let mut entry = vec![0u8; 32];
        entry[0..4].copy_from_slice(&0x80u32.to_le_bytes());
        entry[4..6].copy_from_slice(&32u16.to_le_bytes());
        entry[6] = 0;
        entry[7] = 26;
        entry[8..16].copy_from_slice(&lowest_vcn.to_le_bytes());
        entry[16..24].copy_from_slice(&(record | (1u64 << 48)).to_le_bytes());
        entry
    }

    /// NTFS runlist encoding: `(clusters, Some(lcn))` or `(clusters, None)` sparse.
    fn encode_runs(runs: &[(u64, Option<u64>)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut previous: i64 = 0;
        for &(clusters, lcn) in runs {
            let length = unsigned_bytes(clusters);
            let (offset, offset_len) = match lcn {
                Some(lcn) => {
                    let delta = lcn as i64 - previous;
                    previous = lcn as i64;
                    let bytes = signed_bytes(delta);
                    let len = bytes.len();
                    (bytes, len)
                }
                None => (Vec::new(), 0),
            };
            out.push(((offset_len as u8) << 4) | length.len() as u8);
            out.extend_from_slice(&length);
            out.extend_from_slice(&offset);
        }
        out.push(0);
        out
    }

    fn unsigned_bytes(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            out.push(value as u8);
            value >>= 8;
            if value == 0 {
                break;
            }
        }
        out
    }

    fn signed_bytes(mut value: i64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            out.push(value as u8);
            value >>= 8;
            let negative = out.last().is_some_and(|byte| byte & 0x80 != 0);
            if (value == 0 && !negative) || (value == -1 && negative) {
                break;
            }
        }
        out
    }

    #[test]
    fn scan_parser_rejects_a_dead_volume() {
        // One valid record (so the entry size can be guessed) followed by records
        // with a corrupt signature: nothing is scannable, so the scan must fail.
        let mut data = mft_record_bytes(&[]);
        for _ in 0..3 {
            let mut bad = vec![0u8; 1024];
            bad[..4].copy_from_slice(b"XXXX");
            data.extend_from_slice(&bad);
        }
        let dir = std::env::temp_dir().join(format!("fs-badmft-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mft.bin");
        std::fs::write(&path, &data).unwrap();
        let mut parser = mft::MftParser::from_path(&path).unwrap();
        let mut index = Index::new();
        let mut stats = WalkStats::default();
        let err = scan_parser(
            &mut parser,
            'C',
            &["c:\\".to_string()],
            &BuildOptions::default(),
            &mut index,
            &mut stats,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(err.contains("chkdsk"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_fixture_paths() {
        let index = scan();
        assert!(index.len() > 20, "got {} entries", index.len());
        let paths: Vec<String> = index.iter().map(|(_, p)| normalize_path_str(p)).collect();
        assert!(
            paths
                .iter()
                .any(|p| p.eq_ignore_ascii_case("c:\\compressed\\nist_logo.jpg")),
            "paths: {paths:?}"
        );
        assert!(paths.iter().all(|p| !p.contains("[Orphaned]")));
        assert!(paths.iter().all(|p| p != "c:\\."));
    }

    #[test]
    fn root_prefixes_respect_boundaries() {
        let prefix = vec![r"c:\work".to_string()];
        assert!(under_any(r"c:\work", &prefix));
        assert!(under_any(r"c:\work\a.txt", &prefix));
        assert!(!under_any(r"c:\workshop\a.txt", &prefix));
        assert!(under_any(r"c:\anything", &[r"c:\".to_string()]));
    }

    #[test]
    fn exclusion_options_apply() {
        use crate::index::BuildOptions;
        let opts = BuildOptions {
            skip_system_dirs: true,
            excludes: vec![r"D:\cache".to_string()],
        };
        assert!(pruned(r"d:\cache\x.txt", &opts, false));
        assert!(!pruned(r"d:\cache2\x.txt", &opts, false));
        assert!(pruned(r"c:\windows\winsxs\x.dll", &opts, false));
        assert!(!pruned(r"c:\$mft", &opts, false));
        assert!(pruned(r"c:\$recycle.bin\x", &opts, false));
        let no_system = BuildOptions {
            skip_system_dirs: false,
            excludes: vec![],
        };
        assert!(!pruned(r"c:\windows\winsxs\x.dll", &no_system, false));
    }

    #[cfg(windows)]
    fn replay_index() -> (Index, rustc_hash::FxHashMap<u64, u32>) {
        let mut index = Index::new();
        index.roots = vec![PathBuf::from(r"C:\\")];
        index.source = IndexSource::Mft;
        let frn_dir = 5u64 | (1 << 48);
        let frn_file = 6u64 | (1 << 48);
        index.insert_with_frn(r"C:\work", 0, 0, FLAG_DIR, frn_dir);
        index.insert_with_frn(r"C:\work\a.txt", 10, 100, 0, frn_file);
        index.insert_with_frn(r"C:\work\sub", 0, 0, FLAG_DIR, 7u64 | (1 << 48));
        index.insert_with_frn(r"C:\work\sub\b.txt", 20, 100, 0, 8u64 | (1 << 48));
        let mut map = rustc_hash::FxHashMap::default();
        for (i, _) in index.iter() {
            map.insert(index.frn(i), i as u32);
        }
        (index, map)
    }

    #[cfg(windows)]
    fn current(relative: &str, size: u64, mtime: u32, is_dir: bool, sequence: u16) -> CurrentEntry {
        CurrentEntry {
            relative: relative.to_string(),
            size,
            mtime,
            flags: if is_dir { FLAG_DIR } else { 0 },
            is_dir,
            sequence,
        }
    }

    #[cfg(windows)]
    fn roots() -> Vec<String> {
        vec![r"c:".to_string()]
    }

    #[cfg(windows)]
    #[test]
    fn replay_adds_renames_and_deletes() {
        let (mut index, mut map) = replay_index();
        let frn_file = 6u64 | (1 << 48);
        let opts = BuildOptions::default();
        let mut ops = Vec::new();

        // New file.
        let kind = apply_change(
            &mut index,
            &mut map,
            &mut ops,
            'C',
            9u64 | (1 << 48),
            Some(current(r"work\new.txt", 30, 200, false, 1)),
            &roots(),
            &opts,
        );
        assert!(matches!(kind, ChangeKind::Added));
        assert!(index.find(r"c:\work\new.txt").is_some());

        // Rename a file: old path disappears, FRN is kept.
        let kind = apply_change(
            &mut index,
            &mut map,
            &mut ops,
            'C',
            frn_file,
            Some(current(r"work\renamed.txt", 10, 100, false, 1)),
            &roots(),
            &opts,
        );
        assert!(matches!(kind, ChangeKind::Updated));
        assert!(index.find(r"C:\work\a.txt").is_none());
        let moved = index.find(r"C:\work\renamed.txt").unwrap();
        assert_eq!(index.frn(moved as usize), frn_file);

        // Metadata only.
        let kind = apply_change(
            &mut index,
            &mut map,
            &mut ops,
            'C',
            frn_file,
            Some(current(r"work\renamed.txt", 99, 300, false, 1)),
            &roots(),
            &opts,
        );
        assert!(matches!(kind, ChangeKind::Updated));
        let entry = index.entry(moved as usize);
        assert_eq!(entry.size, 99);
        assert_eq!(entry.mtime, 300);

        // Delete a file.
        let kind = apply_change(
            &mut index,
            &mut map,
            &mut ops,
            'C',
            frn_file,
            None,
            &roots(),
            &opts,
        );
        assert!(matches!(kind, ChangeKind::Removed));
        assert!(index.find(r"C:\work\renamed.txt").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn replay_rebases_a_renamed_directory() {
        let (mut index, mut map) = replay_index();
        let opts = BuildOptions::default();
        let frn_dir = 5u64 | (1 << 48);
        let mut ops = Vec::new();

        let kind = apply_change(
            &mut index,
            &mut map,
            &mut ops,
            'C',
            frn_dir,
            Some(current(r"renamed", 0, 0, true, 1)),
            &roots(),
            &opts,
        );
        assert!(matches!(kind, ChangeKind::Rebased));
        assert!(index.find(r"C:\renamed").is_some());
        assert!(index.find(r"C:\renamed\a.txt").is_some());
        assert!(index.find(r"C:\renamed\sub\b.txt").is_some());
        assert!(index.find(r"C:\work\a.txt").is_none());
        // The child's FRN still resolves to its new entry.
        let child = index.find(r"C:\renamed\a.txt").unwrap();
        assert_eq!(map.get(&(6u64 | (1 << 48))), Some(&child));
    }

    #[cfg(windows)]
    #[test]
    fn replay_removes_a_deleted_directory_with_children() {
        let (mut index, mut map) = replay_index();
        let opts = BuildOptions::default();
        let mut ops = Vec::new();
        let kind = apply_change(
            &mut index,
            &mut map,
            &mut ops,
            'C',
            5u64 | (1 << 48),
            None,
            &roots(),
            &opts,
        );
        assert!(matches!(kind, ChangeKind::Removed));
        assert!(index.find(r"C:\work").is_none());
        assert!(index.find(r"C:\work\a.txt").is_none());
        assert!(index.find(r"C:\work\sub\b.txt").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn replay_ignores_paths_outside_the_roots() {
        let (mut index, mut map) = replay_index();
        let opts = BuildOptions::default();
        let mut ops = Vec::new();
        let kind = apply_change(
            &mut index,
            &mut map,
            &mut ops,
            'D',
            9u64 | (1 << 48),
            Some(current(r"elsewhere\x.txt", 1, 1, false, 1)),
            &roots(),
            &opts,
        );
        assert!(matches!(kind, ChangeKind::Ignored));
        assert!(index.find(r"D:\elsewhere\x.txt").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn replay_drops_a_record_reused_by_another_file() {
        let (mut index, mut map) = replay_index();
        let opts = BuildOptions::default();
        let mut ops = Vec::new();
        // Same record number, different sequence: the old file is gone.
        let kind = apply_change(
            &mut index,
            &mut map,
            &mut ops,
            'C',
            6u64 | (1 << 48),
            Some(current(r"work\other.txt", 1, 1, false, 3)),
            &roots(),
            &opts,
        );
        assert!(matches!(kind, ChangeKind::Removed));
        assert!(index.find(r"C:\work\a.txt").is_none());
    }

    #[cfg(windows)]
    #[test]
    fn reader_resolves_a_fixture_record() {
        let mut parser = mft::MftParser::from_path(fixture()).unwrap();
        let total = parser.get_entry_count();
        let mut found = None;
        for number in 0..total.min(2000) {
            let Ok(entry) = parser.get_entry(number) else {
                continue;
            };
            if !entry.is_allocated() {
                continue;
            }
            let Ok(Some(path)) = parser.get_full_path_for_entry(&entry) else {
                continue;
            };
            let relative = path.to_string_lossy().trim_start_matches('\\').to_string();
            if relative.is_empty() || relative.split('\\').any(|part| part.starts_with('[')) {
                continue;
            }
            found = Some((number, relative, entry.is_dir()));
            break;
        }
        let (number, relative, is_dir) = found.expect("fixture should have a live record");
        let mut reader = MftReader { parser };
        let current = reader
            .current(number)
            .unwrap()
            .expect("record should be live");
        assert_eq!(current.relative, relative);
        assert_eq!(current.is_dir, is_dir);
        if is_dir {
            assert_eq!(current.size, 0);
            assert_eq!(current.flags & FLAG_DIR, FLAG_DIR);
        }
        // A record past the end of the stream is a hard error, not a deletion.
        assert!(reader.current(total + 10).is_err());
    }

    #[test]
    fn replay_is_disabled_without_an_mft_index() {
        // Walker indexes have no FRNs or journal marks, so nothing to replay.
        let mut index = Index::new();
        index.insert(r"C:.txt", 1, 1, 0);
        assert!(matches!(
            usn_sync(&mut index, &BuildOptions::default()),
            Ok(None)
        ));
    }

    #[test]
    fn replay_never_skips_without_admin() {
        let mut index = Index::new();
        index.source = IndexSource::Mft;
        index.journal.push(JournalMark {
            volume: 'C',
            journal_id: 1,
            next_usn: 2,
        });
        if !available() {
            // Opening the journal fails, so the caller must rescan.
            assert!(usn_sync(&mut index, &BuildOptions::default()).is_err());
        }
    }

    #[test]
    fn prunes_system_directories_and_roots() {
        let index = scan();
        let all = || index.iter().map(|(_, p)| p.to_ascii_lowercase());
        assert!(!all().any(|p| p.contains("system volume information")));
        assert!(!all().any(|p| p.contains("$recycle.bin")));

        let mut parser = MftParser::from_path(fixture()).unwrap();
        let mut sub = Index::new();
        let mut stats = WalkStats::default();
        scan_parser(
            &mut parser,
            'C',
            &["c:\\compressed".to_string()],
            &BuildOptions::default(),
            &mut sub,
            &mut stats,
            &mut |_| {},
        )
        .unwrap();
        assert!(!sub.is_empty());
        assert!(
            sub.iter()
                .all(|(_, p)| p.to_ascii_lowercase().starts_with("c:\\compressed"))
        );
        assert!(
            sub.iter()
                .any(|(_, p)| p.eq_ignore_ascii_case("c:\\compressed"))
        );
    }
}
