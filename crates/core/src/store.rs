//! Configuration and on-disk index snapshot (instant startup after the first scan).

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::index::{FLAG_DIR, Index, push_lower_aligned};
use fs_platform as platform;

const SNAPSHOT_MAGIC: &[u8; 8] = b"FIDX2\0\0\0";
const SNAPSHOT_VERSION: u32 = 6;

/// 搜索历史上限（最新在前、去重）。
pub const SEARCH_HISTORY_MAX: usize = 20;
/// 收藏查询上限（对应 `Ctrl+1..9` 快速恢复）。
pub const PINNED_QUERIES_MAX: usize = 9;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Directories/drives to index, e.g. `["C:\\", "D:\\work"]`.
    pub roots: Vec<String>,
    /// Prune OS caches (`WinSxS`, `servicing`, `Installer`, ...).
    pub skip_system_dirs: bool,
    /// Extra absolute path prefixes to prune.
    pub excludes: Vec<String>,
    /// Max results kept per query.
    pub limit: usize,
    pub fuzzy: bool,
    /// Remembered window size.
    pub window_size: Option<[f32; 2]>,
    /// Persist the index to disk for instant startups.
    pub use_cache: bool,
    /// Parse the NTFS MFT for whole-volume indexing (~1 s instead of ~10 s).
    /// Requires administrator rights; falls back to a directory walk.
    pub use_mft: bool,
    /// Whether the search result preview panel is shown.
    pub preview_visible: bool,
    /// Remembered preview panel width in px; `None` = default (320).
    pub preview_width: Option<f32>,
    /// Recent search queries (newest first, deduped, capped).
    pub search_history: Vec<String>,
    /// Pinned queries shown as favorites; the query text doubles as its name.
    pub pinned_queries: Vec<String>,
    /// UI theme: "dark" | "light" | "system" (resolve via registry at startup).
    pub theme: String,
    /// 结果行「大小」列显隐（面向不用预览面板的用户）。
    #[serde(default = "default_true")]
    pub show_size_col: bool,
    /// 结果行「修改时间」列显隐。
    #[serde(default = "default_true")]
    pub show_mtime_col: bool,
    /// 结果行父目录/内容列显隐（关闭后名称列撑满整行）。
    #[serde(default = "default_true")]
    pub show_path_col: bool,
    /// 全局热键描述（呼出/隐藏主窗口），如 "ctrl+alt+f"。
    #[serde(default = "default_hotkey")]
    pub hotkey: String,
    /// 开机自启（HKCU Run 键）。
    pub launch_on_startup: bool,
    /// 关闭按钮最小化到托盘（false = 直接退出；默认 true，托盘菜单始终可退出）。
    pub close_to_tray: bool,
}

/// serde 旧配置回落值：三列全部显示。
fn default_true() -> bool {
    true
}

/// serde 热键默认值。
fn default_hotkey() -> String {
    "ctrl+alt+f".to_string()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            roots: platform::fixed_drives()
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            skip_system_dirs: true,
            excludes: Vec::new(),
            limit: 500,
            fuzzy: false,
            window_size: None,
            use_cache: true,
            use_mft: true,
            preview_visible: false,
            preview_width: None,
            search_history: Vec::new(),
            pinned_queries: Vec::new(),
            theme: "dark".to_string(),
            show_size_col: true,
            show_mtime_col: true,
            show_path_col: true,
            hotkey: default_hotkey(),
            launch_on_startup: false,
            close_to_tray: true,
        }
    }
}

impl Config {
    pub fn root_paths(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = Vec::new();
        for r in &self.roots {
            let r = r.trim();
            if r.is_empty() {
                continue;
            }
            let p = PathBuf::from(r);
            if !roots.iter().any(|q| q == &p) {
                roots.push(p);
            }
        }
        roots
    }

    /// 记录一次搜索词到历史：最新在前、去重、trim 空串忽略、截断上限。
    pub fn record_search(&mut self, query: &str) {
        let q = query.trim();
        if q.is_empty() {
            return;
        }
        self.search_history.retain(|h| h != q);
        self.search_history.insert(0, q.to_string());
        self.search_history.truncate(SEARCH_HISTORY_MAX);
    }

    /// 钉住查询到收藏（查询词即名称；去重置顶、截断上限）。
    pub fn pin_query(&mut self, query: &str) {
        let q = query.trim();
        if q.is_empty() {
            return;
        }
        self.pinned_queries.retain(|p| p != q);
        self.pinned_queries.insert(0, q.to_string());
        self.pinned_queries.truncate(PINNED_QUERIES_MAX);
    }

    /// 取消钉住；不在收藏里时无操作。
    pub fn unpin_query(&mut self, query: &str) {
        self.pinned_queries.retain(|p| p != query);
    }

    pub fn build_options(&self) -> crate::index::BuildOptions {
        crate::index::BuildOptions {
            skip_system_dirs: self.skip_system_dirs,
            excludes: self.excludes.clone(),
        }
    }

    pub fn load() -> Self {
        let path = config_path();
        match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|err| {
                eprintln!(
                    "config parse error ({}), using defaults: {err}",
                    path.display()
                );
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> io::Result<()> {
        let path = config_path();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        fs::rename(&tmp, &path)
    }
}

fn appdata() -> PathBuf {
    std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

fn local_appdata() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

pub fn config_path() -> PathBuf {
    appdata().join("file-search").join("config.json")
}

pub fn cache_index_path() -> PathBuf {
    local_appdata().join("file-search").join("index.bin")
}

fn now_secs() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
        .unwrap_or(0)
}

/// zstd level: text-heavy path data compresses ~4-6x while staying fast.
const COMPRESSION_LEVEL: i32 = 3;

/// Identity for a new base snapshot. Non-zero and unique per save.
pub fn new_snapshot_id() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let id = nanos ^ ((std::process::id() as u64) << 40);
    if id == 0 { 1 } else { id }
}

/// Path of the append-only delta log that belongs to `base`.
pub fn delta_index_path(base: &Path) -> PathBuf {
    base.with_extension("delta")
}

/// Write the index to disk atomically (zstd-compressed base snapshot) and drop
/// the delta log: everything it contained is now part of the new base.
pub fn save_index(index: &Index, path: &Path, snapshot_id: u64) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("bin.tmp");
    {
        let file = File::create(&tmp)?;
        let writer = BufWriter::with_capacity(1 << 20, file);
        let mut encoder = zstd::stream::write::Encoder::new(writer, COMPRESSION_LEVEL)?;
        encoder.include_checksum(true)?;
        write_snapshot(&mut encoder, index, snapshot_id)?;
        let mut writer = encoder.finish()?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
    }
    fs::rename(&tmp, path)?;
    // Only after the new base is in place: a crash before this leaves a stale
    // delta that is ignored on load because its base id no longer matches.
    let _ = fs::remove_file(delta_index_path(path));
    Ok(())
}

fn write_snapshot<W: Write>(w: &mut W, index: &Index, snapshot_id: u64) -> io::Result<()> {
    w.write_all(SNAPSHOT_MAGIC)?;
    w.write_all(&SNAPSHOT_VERSION.to_le_bytes())?;
    w.write_all(&snapshot_id.to_le_bytes())?;
    w.write_all(&now_secs().to_le_bytes())?;
    w.write_all(&(index.roots.len() as u32).to_le_bytes())?;
    for root in &index.roots {
        write_str(w, &root.to_string_lossy())?;
    }
    w.write_all(&[match index.source {
        crate::index::IndexSource::Walker => 0,
        crate::index::IndexSource::Mft => 1,
        crate::index::IndexSource::Mixed => 2,
    }])?;
    w.write_all(&(index.journal.len() as u32).to_le_bytes())?;
    for mark in &index.journal {
        w.write_all(&[mark.volume as u8])?;
        w.write_all(&mark.journal_id.to_le_bytes())?;
        w.write_all(&mark.next_usn.to_le_bytes())?;
    }
    let entries = index.len();
    w.write_all(&(entries as u64).to_le_bytes())?;
    for (i, p) in index.iter() {
        let e = index.entry(i);
        write_str(w, p)?;
        w.write_all(&e.size.to_le_bytes())?;
        w.write_all(&e.frn.to_le_bytes())?;
        w.write_all(&e.mtime.to_le_bytes())?;
        w.write_all(&[e.flags & !crate::index::FLAG_DELETED])?;
    }
    Ok(())
}

fn write_str<W: Write>(w: &mut W, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    if bytes.len() > u32::MAX as usize {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "path too long"));
    }
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(bytes)
}

fn read_str<R: Read>(r: &mut R) -> io::Result<String> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > 1 << 20 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "corrupt path length",
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Load a compressed snapshot written by [`save_index`].
pub fn load_index(path: &Path) -> io::Result<Index> {
    let file = File::open(path)?;
    let reader = BufReader::with_capacity(1 << 20, file);
    let mut decoder = zstd::stream::read::Decoder::new(reader)?;
    read_snapshot(&mut decoder)
}

fn read_snapshot<R: Read>(r: &mut R) -> io::Result<Index> {
    let mut magic = [0u8; 8];
    r.read_exact(&mut magic)?;
    if &magic != SNAPSHOT_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not an index snapshot",
        ));
    }
    let mut buf4 = [0u8; 4];
    r.read_exact(&mut buf4)?;
    if u32::from_le_bytes(buf4) != SNAPSHOT_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "snapshot version mismatch",
        ));
    }
    let mut buf8 = [0u8; 8];
    r.read_exact(&mut buf8)?;
    let snapshot_id = u64::from_le_bytes(buf8);
    r.read_exact(&mut buf4)?;
    let built_at = UNIX_EPOCH + Duration::from_secs(u32::from_le_bytes(buf4) as u64);

    r.read_exact(&mut buf4)?;
    let root_count = u32::from_le_bytes(buf4) as usize;
    let mut roots = Vec::with_capacity(root_count);
    for _ in 0..root_count {
        roots.push(PathBuf::from(read_str(r)?));
    }

    let mut one = [0u8; 1];
    r.read_exact(&mut one)?;
    let source = match one[0] {
        1 => crate::index::IndexSource::Mft,
        2 => crate::index::IndexSource::Mixed,
        _ => crate::index::IndexSource::Walker,
    };
    r.read_exact(&mut buf4)?;
    let mark_count = u32::from_le_bytes(buf4) as usize;
    let mut journal = Vec::with_capacity(mark_count);
    for _ in 0..mark_count {
        r.read_exact(&mut one)?;
        let volume = one[0] as char;
        r.read_exact(&mut buf8)?;
        let journal_id = u64::from_le_bytes(buf8);
        r.read_exact(&mut buf8)?;
        let next_usn = i64::from_le_bytes(buf8);
        journal.push(crate::index::JournalMark {
            volume,
            journal_id,
            next_usn,
        });
    }

    r.read_exact(&mut buf8)?;
    let count = u64::from_le_bytes(buf8) as usize;
    let mut index = Index::with_capacity(count * 100, count);
    index.roots = roots;
    index.source = source;
    index.journal = journal;
    for _ in 0..count {
        let path = read_str(r)?;
        r.read_exact(&mut buf8)?;
        let size = u64::from_le_bytes(buf8);
        r.read_exact(&mut buf8)?;
        let frn = u64::from_le_bytes(buf8);
        r.read_exact(&mut buf4)?;
        let mtime = u32::from_le_bytes(buf4);
        let mut flag = [0u8; 1];
        r.read_exact(&mut flag)?;
        index.push_unchecked_frn(&path, size, mtime, flag[0], frn);
    }
    index.rebuild_lookup();
    index.built_at = built_at;
    index.snapshot_id = snapshot_id;
    Ok(index)
}

/// One change recorded in the delta log. Applying a block to the matching base
/// snapshot must reproduce the in-memory index exactly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeltaOp {
    Upsert {
        path: String,
        size: u64,
        mtime: u32,
        flags: u8,
        frn: u64,
    },
    /// Remove a path and everything below it (directory delete/rename).
    DeletePrefix { path: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeltaOutcome {
    /// The block was appended; the base snapshot is unchanged.
    Appended { bytes: u64 },
    /// The delta grew too large (or the index has no base): write a full snapshot.
    NeedsFullSave,
}

const DELTA_MAGIC: &[u8; 8] = b"FSDL\x01\0\0\0";
/// Refuse absurd blocks (also protects against a corrupted length field).
const MAX_DELTA_BLOCK: usize = 64 * 1024 * 1024;
/// Compact instead of appending once the log reaches this size ...
const MAX_DELTA_BYTES: u64 = 8 * 1024 * 1024;
/// ... or once a single replay produces this many operations.
const MAX_DELTA_OPS: usize = 50_000;

/// Append one delta block describing `ops` and the journal marks that follow
/// them. Cheap: proportional to the number of changes, not to the index size.
pub fn save_delta(index: &Index, ops: &[DeltaOp], base: &Path) -> io::Result<DeltaOutcome> {
    if index.snapshot_id == 0 || ops.len() > MAX_DELTA_OPS {
        return Ok(DeltaOutcome::NeedsFullSave);
    }
    let delta = delta_index_path(base);
    let existing = fs::metadata(&delta).map(|meta| meta.len()).unwrap_or(0);
    if existing > MAX_DELTA_BYTES {
        return Ok(DeltaOutcome::NeedsFullSave);
    }
    let body = encode_delta_block(index, ops);
    let compressed = zstd::bulk::compress(&body, COMPRESSION_LEVEL)?;
    if compressed.len() > MAX_DELTA_BLOCK {
        return Ok(DeltaOutcome::NeedsFullSave);
    }

    if let Some(dir) = delta.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&delta)?;
    if file.metadata()?.len() == 0 {
        file.write_all(DELTA_MAGIC)?;
    }
    file.write_all(&(compressed.len() as u32).to_le_bytes())?;
    file.write_all(&compressed)?;
    file.sync_data()?;
    Ok(DeltaOutcome::Appended {
        bytes: compressed.len() as u64 + 4,
    })
}

fn encode_delta_block(index: &Index, ops: &[DeltaOp]) -> Vec<u8> {
    let mut body = Vec::with_capacity(64 + ops.len() * 64);
    body.extend_from_slice(&index.snapshot_id.to_le_bytes());
    body.extend_from_slice(&now_secs().to_le_bytes());
    body.extend_from_slice(&(index.journal.len() as u32).to_le_bytes());
    for mark in &index.journal {
        body.push(mark.volume as u8);
        body.extend_from_slice(&mark.journal_id.to_le_bytes());
        body.extend_from_slice(&mark.next_usn.to_le_bytes());
    }
    body.extend_from_slice(&(ops.len() as u32).to_le_bytes());
    for op in ops {
        match op {
            DeltaOp::Upsert {
                path,
                size,
                mtime,
                flags,
                frn,
            } => {
                body.push(1);
                push_delta_str(&mut body, path);
                body.extend_from_slice(&size.to_le_bytes());
                body.extend_from_slice(&frn.to_le_bytes());
                body.extend_from_slice(&mtime.to_le_bytes());
                body.push(*flags & !crate::index::FLAG_DELETED);
            }
            DeltaOp::DeletePrefix { path } => {
                body.push(2);
                push_delta_str(&mut body, path);
            }
        }
    }
    body
}

fn push_delta_str(body: &mut Vec<u8>, text: &str) {
    let bytes = text.as_bytes();
    body.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    body.extend_from_slice(bytes);
}

struct DeltaBlock {
    snapshot_id: u64,
    timestamp: u32,
    marks: Vec<crate::index::JournalMark>,
    ops: Vec<DeltaOp>,
}

fn decode_delta_block(body: &[u8]) -> Option<DeltaBlock> {
    let mut at = 0usize;
    let snapshot_id = read_u64(body, &mut at)?;
    let timestamp = read_u32(body, &mut at)?;
    let mark_count = read_u32(body, &mut at)? as usize;
    if mark_count > 64 {
        return None;
    }
    let mut marks = Vec::with_capacity(mark_count);
    for _ in 0..mark_count {
        let volume = *body.get(at)? as char;
        at += 1;
        let journal_id = read_u64(body, &mut at)?;
        let next_usn = read_u64(body, &mut at)? as i64;
        marks.push(crate::index::JournalMark {
            volume,
            journal_id,
            next_usn,
        });
    }
    let op_count = read_u32(body, &mut at)? as usize;
    if op_count > MAX_DELTA_OPS * 2 {
        return None;
    }
    let mut ops = Vec::with_capacity(op_count);
    for _ in 0..op_count {
        match *body.get(at)? {
            1 => {
                at += 1;
                let path = read_delta_str(body, &mut at)?;
                let size = read_u64(body, &mut at)?;
                let frn = read_u64(body, &mut at)?;
                let mtime = read_u32(body, &mut at)?;
                let flags = *body.get(at)?;
                at += 1;
                ops.push(DeltaOp::Upsert {
                    path,
                    size,
                    mtime,
                    flags,
                    frn,
                });
            }
            2 => {
                at += 1;
                let path = read_delta_str(body, &mut at)?;
                ops.push(DeltaOp::DeletePrefix { path });
            }
            _ => return None,
        }
    }
    Some(DeltaBlock {
        snapshot_id,
        timestamp,
        marks,
        ops,
    })
}

fn read_u32(buf: &[u8], at: &mut usize) -> Option<u32> {
    let bytes = buf.get(*at..*at + 4)?;
    *at += 4;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn read_u64(buf: &[u8], at: &mut usize) -> Option<u64> {
    let bytes = buf.get(*at..*at + 8)?;
    *at += 8;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

fn read_delta_str(buf: &[u8], at: &mut usize) -> Option<String> {
    let len = read_u32(buf, at)? as usize;
    if len > 1 << 20 {
        return None;
    }
    let bytes = buf.get(*at..*at + len)?;
    *at += len;
    String::from_utf8(bytes.to_vec()).ok()
}

/// Load the base snapshot and replay its delta log onto it.
pub fn load_snapshot(path: &Path) -> io::Result<Index> {
    let mut index = load_index(path)?;
    apply_deltas(&mut index, path);
    Ok(index)
}

/// Apply every valid block in the delta log. A stale block (different base id),
/// a truncated tail or a corrupt frame stops the replay; the log is then
/// truncated to the last fully applied block so it can be appended to again.
fn apply_deltas(index: &mut Index, base: &Path) {
    let delta = delta_index_path(base);
    let Ok(mut file) = File::open(&delta) else {
        return;
    };
    let mut magic = [0u8; 8];
    if file.read_exact(&mut magic).is_err() || &magic != DELTA_MAGIC {
        return;
    }
    let mut applied_until = DELTA_MAGIC.len() as u64;
    loop {
        let mut len = [0u8; 4];
        if file.read_exact(&mut len).is_err() {
            break;
        }
        let len = u32::from_le_bytes(len) as usize;
        if len == 0 || len > MAX_DELTA_BLOCK {
            break;
        }
        let mut compressed = vec![0u8; len];
        if file.read_exact(&mut compressed).is_err() {
            break;
        }
        let Ok(body) = zstd::bulk::decompress(&compressed, 4 * MAX_DELTA_BLOCK) else {
            break;
        };
        let Some(block) = decode_delta_block(&body) else {
            break;
        };
        if block.snapshot_id != index.snapshot_id {
            break;
        }
        index.journal = block.marks;
        index.built_at = UNIX_EPOCH + Duration::from_secs(u64::from(block.timestamp));
        for op in block.ops {
            match op {
                DeltaOp::Upsert {
                    path,
                    size,
                    mtime,
                    flags,
                    frn,
                } => {
                    index.insert_with_frn(&path, size, mtime, flags, frn);
                }
                DeltaOp::DeletePrefix { path } => index.remove_paths(&[path]),
            }
        }
        applied_until += 4 + len as u64;
    }
    // Drop a partial or corrupt tail (best effort).
    if let Ok(meta) = fs::metadata(&delta)
        && meta.len() > applied_until
        && let Ok(file) = fs::OpenOptions::new().write(true).open(&delta)
    {
        let _ = file.set_len(applied_until);
    }
}

/// True if a cached index was built for the same set of roots.
pub fn snapshot_matches(index: &Index, roots: &[PathBuf]) -> bool {
    if index.roots.len() != roots.len() {
        return false;
    }
    index.roots.iter().all(|r| {
        roots.iter().any(|q| {
            let mut a = String::new();
            let mut b = String::new();
            push_lower_aligned(&mut a, &r.to_string_lossy());
            push_lower_aligned(&mut b, &q.to_string_lossy());
            a.trim_end_matches('\\') == b.trim_end_matches('\\')
        })
    })
}

/// Number of directory entries, cheaply tracked via flags.
pub fn count_dirs(index: &Index) -> usize {
    (0..index.entries_len())
        .filter(|&i| !index.entry(i).is_deleted() && index.entry(i).flags & FLAG_DIR != 0)
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn save(index: &mut Index, path: &std::path::Path) {
        let id = new_snapshot_id();
        index.set_snapshot_id(id);
        save_index(index, path, id).unwrap();
    }

    #[test]
    fn config_preview_fields_roundtrip() {
        // 旧配置文件缺 preview_* 字段：反序列化回落默认值（serde(default)）。
        let old: Config =
            serde_json::from_str(r#"{"roots": ["C:\\"], "limit": 500}"#).unwrap();
        assert!(!old.preview_visible);
        assert_eq!(old.preview_width, None);
        // 结果列显隐缺省回落：三列全部显示（default_true）。
        assert!(old.show_size_col);
        assert!(old.show_mtime_col);
        assert!(old.show_path_col);
        // 热键缺省回落 ctrl+alt+f，自启缺省关闭。
        assert_eq!(old.hotkey, "ctrl+alt+f");
        assert!(!old.launch_on_startup);
        // 关闭按钮最小化到托盘缺省开启（旧配置缺字段）。
        assert!(old.close_to_tray);
        // 写入后再读回，字段都保留。
        let mut c = Config::default();
        c.preview_visible = true;
        c.preview_width = Some(412.5);
        c.show_size_col = false;
        c.show_mtime_col = false;
        c.show_path_col = false;
        c.hotkey = "alt+space".to_string();
        c.launch_on_startup = true;
        c.close_to_tray = false;
        let back: Config = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert!(back.preview_visible);
        assert_eq!(back.preview_width, Some(412.5));
        assert!(!back.show_size_col);
        assert!(!back.show_mtime_col);
        assert!(!back.show_path_col);
        assert_eq!(back.hotkey, "alt+space");
        assert!(back.launch_on_startup);
        assert!(!back.close_to_tray);
    }

    #[test]
    fn config_search_history_and_pins() {
        let mut c = Config::default();
        // 旧配置文件缺新字段：反序列化回落空列表（serde(default)）。
        let old: Config = serde_json::from_str(r#"{"roots": ["C:\\"], "limit": 500}"#).unwrap();
        assert!(old.search_history.is_empty());
        assert!(old.pinned_queries.is_empty());

        // 记录历史：最新在前、去重置顶、空串忽略。
        c.record_search("a.txt");
        c.record_search("b");
        c.record_search("a.txt");
        assert_eq!(c.search_history, vec!["a.txt", "b"]);
        c.record_search("   ");
        assert_eq!(c.search_history.len(), 2);
        // trim：带空白的新词去重到已有项。
        c.record_search(" b ");
        assert_eq!(c.search_history, vec!["b", "a.txt"]);

        // 上限截断。
        for i in 0..(SEARCH_HISTORY_MAX as u32 + 5) {
            c.record_search(&format!("q{i}"));
        }
        assert_eq!(c.search_history.len(), SEARCH_HISTORY_MAX);

        // 钉住：新词置顶，已存在的词重新钉住时也置顶（最近使用优先）。
        c.pin_query("report ext:pdf");
        c.pin_query("in:D:\\work");
        assert_eq!(c.pinned_queries, vec!["in:D:\\work", "report ext:pdf"]);
        c.pin_query("report ext:pdf");
        assert_eq!(c.pinned_queries, vec!["report ext:pdf", "in:D:\\work"]);
        for i in 0..(PINNED_QUERIES_MAX as u32 + 3) {
            c.pin_query(&format!("pin{i}"));
        }
        assert_eq!(c.pinned_queries.len(), PINNED_QUERIES_MAX);
        // 取消钉住。
        let first = c.pinned_queries[0].clone();
        c.unpin_query(&first);
        assert!(!c.pinned_queries.contains(&first));
        c.unpin_query("不存在");
        assert_eq!(c.pinned_queries.len(), PINNED_QUERIES_MAX - 1);

        // 写入读回，历史与收藏都保留。
        let back: Config = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back.search_history.len(), SEARCH_HISTORY_MAX);
        assert_eq!(back.pinned_queries.len(), PINNED_QUERIES_MAX - 1);
    }

    #[test]
    fn roundtrip_snapshot() {
        let mut index = Index::new();
        index.roots = vec![PathBuf::from(r"C:\")];
        index.source = crate::index::IndexSource::Mft;
        index.journal.push(crate::index::JournalMark {
            volume: 'C',
            journal_id: 0x1234,
            next_usn: 987_654_321,
        });
        index.insert(r"C:\a\b.txt", 42, 7, 0);
        index.insert(r"C:\a\dir", 0, 7, FLAG_DIR);
        let dir = std::env::temp_dir().join(format!("fs-snap-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index.bin");
        save(&mut index, &path);
        let loaded = load_index(&path).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.path(0), r"C:\a\b.txt");
        assert_eq!(loaded.entry(0).size, 42);
        assert!(loaded.find(r"c:\a\dir").is_some());
        assert_eq!(loaded.source, crate::index::IndexSource::Mft);
        assert_eq!(loaded.journal.len(), 1);
        assert_eq!(loaded.journal[0].journal_id, 0x1234);
        assert_eq!(loaded.journal[0].next_usn, 987_654_321);
        assert!(snapshot_matches(&loaded, &[PathBuf::from(r"c:\")]));
        let bytes = fs::read(&path).unwrap();
        assert!(
            bytes.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]),
            "snapshot should be a zstd frame"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn snapshot_roundtrips_file_references() {
        let mut index = Index::new();
        index.roots = vec![PathBuf::from(r"C:\")];
        index.push_unchecked_frn(r"C:\a\b.txt", 42, 7, 0, 0x0001_0000_0000_0002);
        index.push_unchecked_frn(r"C:\a\c.txt", 1, 7, 0, 0);
        let dir = std::env::temp_dir().join(format!("fs-frn-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index.bin");
        save(&mut index, &path);
        let loaded = load_index(&path).unwrap();
        assert_eq!(loaded.frn(0), 0x0001_0000_0000_0002);
        assert_eq!(loaded.frn(1), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn temp_cache(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("fs-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index.bin");
        (dir, path)
    }

    #[test]
    fn delta_block_roundtrip_applies_to_base() {
        let (dir, path) = temp_cache("delta");
        let mut index = Index::new();
        index.roots = vec![PathBuf::from(r"C:\")];
        index.insert_with_frn(r"C:\a.txt", 1, 1, 0, 0x0001_0000_0000_0001);
        index.insert_with_frn(r"C:\old\x.txt", 2, 2, 0, 0x0001_0000_0000_0002);
        index.insert_with_frn(r"C:\keep.txt", 3, 3, 0, 0x0001_0000_0000_0003);
        save(&mut index, &path);

        // Simulate what a USN replay does to the live index.
        let ops = vec![
            DeltaOp::Upsert {
                path: r"C:\new.txt".to_string(),
                size: 9,
                mtime: 9,
                flags: 0,
                frn: 0x0001_0000_0000_0009,
            },
            DeltaOp::DeletePrefix {
                path: r"C:\old".to_string(),
            },
        ];
        index.insert_with_frn(r"C:\new.txt", 9, 9, 0, 0x0001_0000_0000_0009);
        index.remove_paths(&[r"C:\old".to_string()]);
        index.journal.push(crate::index::JournalMark {
            volume: 'C',
            journal_id: 7,
            next_usn: 99,
        });
        assert!(matches!(
            save_delta(&index, &ops, &path).unwrap(),
            DeltaOutcome::Appended { .. }
        ));

        let loaded = load_snapshot(&path).unwrap();
        assert_eq!(loaded.len(), 3);
        assert!(loaded.find(r"C:\a.txt").is_some());
        assert!(loaded.find(r"C:\keep.txt").is_some());
        assert!(loaded.find(r"C:\new.txt").is_some());
        assert!(loaded.find(r"C:\old\x.txt").is_none());
        assert_eq!(loaded.journal.len(), 1);
        assert_eq!(loaded.journal[0].next_usn, 99);
        assert_eq!(
            loaded.frn(loaded.find(r"C:\new.txt").unwrap() as usize),
            0x0001_0000_0000_0009
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn delta_blocks_chain() {
        let (dir, path) = temp_cache("delta-chain");
        let mut index = Index::new();
        index.roots = vec![PathBuf::from(r"C:\")];
        index.insert_with_frn(r"C:\a.txt", 1, 1, 0, 1);
        save(&mut index, &path);

        for step in 1..4 {
            let name = format!(r"C:\file{step}.txt");
            index.insert_with_frn(&name, step as u64, step as u32, 0, step as u64 + 10);
            let ops = vec![DeltaOp::Upsert {
                path: name,
                size: step as u64,
                mtime: step as u32,
                flags: 0,
                frn: step as u64 + 10,
            }];
            assert!(matches!(
                save_delta(&index, &ops, &path).unwrap(),
                DeltaOutcome::Appended { .. }
            ));
        }
        let loaded = load_snapshot(&path).unwrap();
        assert_eq!(loaded.len(), 4);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn delta_with_another_base_id_is_ignored() {
        let (dir, path) = temp_cache("delta-stale");
        let mut index = Index::new();
        index.roots = vec![PathBuf::from(r"C:\")];
        index.insert_with_frn(r"C:\a.txt", 1, 1, 0, 1);
        save(&mut index, &path);

        // Pretend the delta was written against a different base.
        index.set_snapshot_id(index.snapshot_id ^ 0xFFFF);
        let ops = vec![DeltaOp::Upsert {
            path: r"C:\ghost.txt".to_string(),
            size: 1,
            mtime: 1,
            flags: 0,
            frn: 2,
        }];
        assert!(matches!(
            save_delta(&index, &ops, &path).unwrap(),
            DeltaOutcome::Appended { .. }
        ));
        let loaded = load_snapshot(&path).unwrap();
        assert!(loaded.find(r"C:\ghost.txt").is_none());
        assert_eq!(loaded.len(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn truncated_delta_tail_is_dropped() {
        let (dir, path) = temp_cache("delta-trunc");
        let mut index = Index::new();
        index.roots = vec![PathBuf::from(r"C:\")];
        index.insert_with_frn(r"C:\a.txt", 1, 1, 0, 1);
        save(&mut index, &path);
        let ops = vec![DeltaOp::Upsert {
            path: r"C:\b.txt".to_string(),
            size: 2,
            mtime: 2,
            flags: 0,
            frn: 2,
        }];
        save_delta(&index, &ops, &path).unwrap();
        let delta = delta_index_path(&path);
        let len = fs::metadata(&delta).unwrap().len();
        fs::OpenOptions::new()
            .write(true)
            .open(&delta)
            .unwrap()
            .set_len(len - 3)
            .unwrap();
        // The valid prefix (magic only) loads the base; the tail is dropped.
        let loaded = load_snapshot(&path).unwrap();
        assert!(loaded.find(r"C:\b.txt").is_none());
        assert_eq!(loaded.len(), 1);
        // The corrupt tail was truncated away.
        assert_eq!(
            fs::metadata(&delta).unwrap().len(),
            DELTA_MAGIC.len() as u64
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn full_save_removes_the_delta_log() {
        let (dir, path) = temp_cache("delta-clear");
        let mut index = Index::new();
        index.roots = vec![PathBuf::from(r"C:\")];
        index.insert_with_frn(r"C:\a.txt", 1, 1, 0, 1);
        save(&mut index, &path);
        let ops = vec![DeltaOp::Upsert {
            path: r"C:\b.txt".to_string(),
            size: 1,
            mtime: 1,
            flags: 0,
            frn: 2,
        }];
        save_delta(&index, &ops, &path).unwrap();
        assert!(delta_index_path(&path).exists());
        let mut index = load_snapshot(&path).unwrap();
        save(&mut index, &path);
        assert!(!delta_index_path(&path).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn delta_needs_a_base_snapshot() {
        let (dir, path) = temp_cache("delta-nobase");
        let index = Index::new();
        let ops = vec![DeltaOp::Upsert {
            path: r"C:\a.txt".to_string(),
            size: 1,
            mtime: 1,
            flags: 0,
            frn: 1,
        }];
        assert!(matches!(
            save_delta(&index, &ops, &path).unwrap(),
            DeltaOutcome::NeedsFullSave
        ));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn snapshot_is_compressed() {
        let mut index = Index::new();
        index.roots = vec![PathBuf::from(r"C:\")];
        for i in 0..500 {
            index.push_unchecked(
                &format!(r"C:\Some\Long\Directory\Pathile-{i}.txt"),
                10,
                1,
                0,
            );
        }
        let dir = std::env::temp_dir().join(format!("fs-zstd-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index.bin");
        save(&mut index, &path);
        let size = fs::metadata(&path).unwrap().len();
        // 500 paths of ~50 bytes: uncompressed would be >25 KB.
        assert!(size < 8 * 1024, "snapshot did not compress: {size} bytes");
        assert_eq!(load_index(&path).unwrap().len(), 500);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_snapshot_is_rejected() {
        let dir = std::env::temp_dir().join(format!("fs-bad-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index.bin");
        fs::write(&path, b"not a zstd frame").unwrap();
        assert!(load_index(&path).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
