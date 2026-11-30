//! File-content matching for `content:` / `grep:` queries.
//!
//! Reads candidate files under hard budgets (per-file size, total bytes, wall
//! clock), decodes text (UTF-8, UTF-16 via BOM, GBK fallback), skips binaries
//! (NUL byte in the first 8 KiB) and returns the first matching line preview.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use encoding_rs::GBK;

use crate::query::find_ci;

/// 单文件读取上限；更大的文件直接跳过（metadata_pass 用索引里的 size 零 I/O 预筛）。
pub const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// 内容搜索候选文件数上限（排序后取前缀，防止纯 `content:` 全库查询失控）。
pub const MAX_CANDIDATES: usize = 50_000;
/// 总读取字节预算；超过后剩余候选跳过并标记截断。
pub const BYTE_BUDGET: u64 = 256 * 1024 * 1024;
/// 总耗时预算；超过后剩余候选跳过并标记截断。
pub const TIME_BUDGET: Duration = Duration::from_secs(5);
/// 二进制启发式：文件前 N 字节出现 NUL 即视为二进制，跳过。
const BINARY_SCAN: usize = 8 * 1024;
/// 预览行最大字符数（超出按命中位置取窗口并加 …）。
const PREVIEW_MAX: usize = 160;
/// 热文本缓存字节总量上限（约 64MB 内存，重复查询免重复读盘）。
const TEXT_CACHE_MAX_BYTES: usize = 64 * 1024 * 1024;
/// 热文本缓存条目数上限（双保险）。
const TEXT_CACHE_MAX_ENTRIES: usize = 256;

/// 一个文件内的首个内容命中：行号（1 起）与围绕命中位置的行文本预览。
#[derive(Debug, Clone)]
pub struct ContentMatch {
    pub line_no: u32,
    pub line: String,
}

/// 内容扫描的全局预算（字节 / 时间），跨 rayon 工作线程共享。
/// 计数是近似值（并行下允许小幅超支），只用于「及时止损」而非精确配额。
pub struct Budget {
    start: Instant,
    time_budget: Duration,
    bytes: AtomicU64,
    scanned: AtomicUsize,
    truncated: AtomicBool,
}

impl Budget {
    pub fn start() -> Self {
        Self::new(BYTE_BUDGET, TIME_BUDGET)
    }

    fn new(byte_budget: u64, time_budget: Duration) -> Self {
        Self {
            start: Instant::now(),
            time_budget,
            bytes: AtomicU64::new(byte_budget),
            scanned: AtomicUsize::new(0),
            truncated: AtomicBool::new(false),
        }
    }

    /// 剩余预算还够读 `size` 字节则扣减并计数，返回 true；否则置截断标记返回 false。
    fn try_reserve(&self, size: u64) -> bool {
        if self.truncated.load(AtomicOrdering::Relaxed)
            || self.start.elapsed() >= self.time_budget
        {
            self.truncated.store(true, AtomicOrdering::Relaxed);
            return false;
        }
        let prev = self.bytes.fetch_sub(size, AtomicOrdering::Relaxed);
        if prev < size {
            // fetch_sub 会回绕，恢复为 0 以免预算计数失真。
            self.bytes.store(0, AtomicOrdering::Relaxed);
            self.truncated.store(true, AtomicOrdering::Relaxed);
            return false;
        }
        self.scanned.fetch_add(1, AtomicOrdering::Relaxed);
        true
    }

    pub fn truncated(&self) -> bool {
        self.truncated.load(AtomicOrdering::Relaxed)
    }

    pub fn scanned(&self) -> usize {
        self.scanned.load(AtomicOrdering::Relaxed)
    }
}

/// 已解码前的原始字节缓存条目：`(mtime, size)` 与磁盘不一致即失效。
struct RawCacheEntry {
    mtime: Option<SystemTime>,
    size: u64,
    raw: Arc<Vec<u8>>,
}

/// 热文本缓存：键为路径，访问序驱逐（O(n) 驱逐，容量小，可接受）。
/// 文件被 USN/自身修改后 `(mtime, size)` 键变化 → 下次读取自然未命中并覆盖。
struct RawTextCache {
    map: HashMap<String, RawCacheEntry>,
    order: Vec<String>, // 尾部 = 最近使用
    total_bytes: usize,
}

impl RawTextCache {
    fn get(&mut self, path: &str, mtime: Option<SystemTime>, size: u64) -> Option<Arc<Vec<u8>>> {
        let e = self.map.get(path)?;
        if e.mtime != mtime || e.size != size {
            return None;
        }
        if let Some(pos) = self.order.iter().rposition(|p| p == path) {
            let p = self.order.remove(pos);
            self.order.push(p);
        }
        Some(e.raw.clone())
    }

    fn put(&mut self, path: String, mtime: Option<SystemTime>, size: u64, raw: Arc<Vec<u8>>) {
        if let Some(old) = self.map.remove(&path) {
            self.total_bytes -= old.raw.len();
            if let Some(pos) = self.order.iter().position(|p| p == &path) {
                self.order.remove(pos);
            }
        }
        self.total_bytes += raw.len();
        self.order.push(path.clone());
        self.map.insert(path, RawCacheEntry { mtime, size, raw });
        while self.total_bytes > TEXT_CACHE_MAX_BYTES
            || self.map.len() > TEXT_CACHE_MAX_ENTRIES
        {
            let Some(oldest) = self.order.first().cloned() else {
                break;
            };
            self.order.remove(0);
            if let Some(old) = self.map.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(old.raw.len());
            }
        }
    }
}

static RAW_CACHE: OnceLock<Mutex<RawTextCache>> = OnceLock::new();
static RAW_CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static RAW_CACHE_MISSES: AtomicU64 = AtomicU64::new(0);

fn raw_cache() -> &'static Mutex<RawTextCache> {
    RAW_CACHE.get_or_init(|| {
        Mutex::new(RawTextCache {
            map: HashMap::new(),
            order: Vec::new(),
            total_bytes: 0,
        })
    })
}

/// 缓存命中/未命中统计（测试与诊断用）。
pub fn raw_cache_stats() -> (u64, u64) {
    (
        RAW_CACHE_HITS.load(AtomicOrdering::Relaxed),
        RAW_CACHE_MISSES.load(AtomicOrdering::Relaxed),
    )
}

/// 读取单个文件并匹配全部内容词（AND）。
///
/// `size_hint` 来自索引（可能过期，读取时仍有上限兜底）；返回 None 表示
/// 不匹配或被跳过（超预算 / 超单文件上限 / 打开失败 / 二进制）。
pub fn find_in_file(
    path: &str,
    size_hint: u64,
    terms: &[String],
    budget: &Budget,
) -> Option<ContentMatch> {
    if terms.is_empty() || size_hint == 0 || size_hint > MAX_FILE_BYTES {
        return None;
    }
    if !budget.try_reserve(size_hint) {
        return None;
    }
    let raw = read_capped(path)?;
    let text = decode(&raw)?;
    // AND 语义：所有词都要命中；预览取最早出现的那一处。
    let mut earliest: Option<usize> = None;
    for term in terms {
        let pos = find_ci(&text, term)?;
        if earliest.is_none_or(|p| pos < p) {
            earliest = Some(pos);
        }
    }
    Some(extract_line(&text, earliest.unwrap()))
}

/// 读取文件头部文本供预览面板展示：最多 `max_bytes` 字节，解码规则与内容
/// 搜索一致（UTF-8 BOM → UTF-16 BOM → UTF-8 → GBK lossy），二进制或读取
/// 失败返回 None。截断处的 UTF-8 多字节序列会按 replacement char 处理。
pub fn read_text_preview(path: &str, max_bytes: u64) -> Option<String> {
    if max_bytes == 0 {
        return None;
    }
    let file = File::open(path).ok()?;
    let mut raw = Vec::with_capacity(64 * 1024);
    file.take(max_bytes).read_to_end(&mut raw).ok()?;
    decode(&raw).map(|t| t.into_owned())
}

/// 读取文件头部原始字节（带热文本缓存）：先 `metadata` 校验 `(mtime, size)`
/// 键，命中直接共享 `Arc` 免读盘；未命中读盘后插入缓存。文件被修改后键
/// 变化自然失效（USN 无需联动）。返回 `Arc<Vec<u8>>` 供并行扫描共享。
fn read_capped(path: &str) -> Option<Arc<Vec<u8>>> {
    let md = std::fs::metadata(path).ok()?;
    let size = md.len();
    if size > MAX_FILE_BYTES {
        return None;
    }
    let mtime = md.modified().ok();
    {
        let mut cache = raw_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(raw) = cache.get(path, mtime, size) {
            RAW_CACHE_HITS.fetch_add(1, AtomicOrdering::Relaxed);
            return Some(raw);
        }
        RAW_CACHE_MISSES.fetch_add(1, AtomicOrdering::Relaxed);
    }
    let file = File::open(path).ok()?;
    let mut bytes = Vec::with_capacity(64 * 1024);
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    let raw = Arc::new(bytes);
    {
        let mut cache = raw_cache().lock().unwrap_or_else(|p| p.into_inner());
        cache.put(path.to_string(), mtime, size, raw.clone());
    }
    Some(raw)
}

/// 将原始字节解码为文本；二进制（NUL 启发式）返回 None。
/// 顺序：UTF-8 BOM → UTF-16LE/BE BOM → 有效 UTF-8 → GBK 回退（lossy）。
/// UTF-16 不带 BOM 时会被 NUL 启发式当作二进制跳过（与 ripgrep 行为一致）。
fn decode(raw: &[u8]) -> Option<Cow<'_, str>> {
    if raw.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Some(String::from_utf8_lossy(&raw[3..]));
    }
    if raw.starts_with(&[0xFF, 0xFE]) {
        return Some(Cow::Owned(utf16_to_str(&raw[2..], false)));
    }
    if raw.starts_with(&[0xFE, 0xFF]) {
        return Some(Cow::Owned(utf16_to_str(&raw[2..], true)));
    }
    let head = &raw[..raw.len().min(BINARY_SCAN)];
    if head.contains(&0) {
        return None;
    }
    if let Ok(s) = std::str::from_utf8(raw) {
        return Some(Cow::Borrowed(s));
    }
    let (text, _, _) = GBK.decode(raw);
    Some(text)
}

fn utf16_to_str(bytes: &[u8], big_endian: bool) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|p| {
            if big_endian {
                u16::from_be_bytes([p[0], p[1]])
            } else {
                u16::from_le_bytes([p[0], p[1]])
            }
        })
        .collect();
    String::from_utf16_lossy(&units)
}

/// 从命中字节位置提取行号与预览文本。
///
/// `pos` 一定落在字符边界上：ASCII needle 的字节（<0x80）不可能匹配到
/// UTF-8 多字节序列内部（所有多字节字节均 ≥0x80），精确字节匹配本身也
/// 满足 UTF-8 自同步性质。
fn extract_line(text: &str, pos: usize) -> ContentMatch {
    let line_no = text.as_bytes()[..pos]
        .iter()
        .filter(|&&b| b == b'\n')
        .count() as u32
        + 1;
    let start = text[..pos].rfind('\n').map_or(0, |i| i + 1);
    let end = text[pos..].find('\n').map_or(text.len(), |i| pos + i);
    let line = text[start..end].trim();
    ContentMatch {
        line_no,
        line: window_around(line, pos - start),
    }
}

/// 长行预览：围绕命中位置取最多 `PREVIEW_MAX` 个字符的窗口，越界侧加 …。
fn window_around(line: &str, match_off: usize) -> String {
    let total = line.chars().count();
    if total <= PREVIEW_MAX {
        return line.to_string();
    }
    let match_char = line[..match_off].chars().count();
    let start_char = match_char.saturating_sub(PREVIEW_MAX / 3);
    let end_char = (start_char + PREVIEW_MAX).min(total);
    let body: String = line
        .chars()
        .skip(start_char)
        .take(end_char - start_char)
        .collect();
    let mut out = String::with_capacity(body.len() + 2);
    if start_char > 0 {
        out.push('…');
    }
    out.push_str(&body);
    if end_char < total {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    /// 每个测试独占的临时目录，drop 时清理（避免 TEMP 目录竞争）。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let base = std::env::temp_dir().join(format!(
                "fs-content-{}-{}-{}",
                tag,
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos())
                    .unwrap_or(0)
            ));
            let _ = fs::remove_dir_all(&base);
            fs::create_dir_all(&base).unwrap();
            Self(base)
        }

        fn write(&self, name: &str, bytes: &[u8]) -> String {
            let p = self.0.join(name);
            fs::write(&p, bytes).unwrap();
            p.to_str().unwrap().to_string()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn utf16_le(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect()
    }

    #[test]
    fn matches_utf8_with_line_number() {
        let dir = TempDir::new("utf8");
        let path = dir.write("a.txt", b"hello world\nsecond line\nneedle here\n");
        let m = find_in_file(&path, 100, &["needle".to_string()], &Budget::start()).unwrap();
        assert_eq!(m.line_no, 3);
        assert_eq!(m.line, "needle here");
    }

    #[test]
    fn matches_utf16_bom_and_cjk() {
        let dir = TempDir::new("utf16");
        let text = "第一行中文\n第二行目标内容\n";
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(utf16_le(text));
        let path = dir.write("b.txt", &bytes);
        let m = find_in_file(&path, 100, &["目标".to_string()], &Budget::start()).unwrap();
        assert_eq!(m.line_no, 2);
        assert_eq!(m.line, "第二行目标内容");
    }

    #[test]
    fn matches_gbk_fallback() {
        let dir = TempDir::new("gbk");
        // "中文abc\n季度目标" 的 GBK 编码字节。
        let bytes: &[u8] = &[0xD6, 0xD0, 0xCE, 0xC4, b'a', b'b', b'c', b'\n', 0xBC, 0xBE, 0xB6,
            0xC8, 0xC4, 0xBF, 0xB1, 0xEA];
        let path = dir.write("c.txt", bytes);
        let m = find_in_file(&path, 100, &["季度".to_string()], &Budget::start()).unwrap();
        assert_eq!(m.line_no, 2);
        assert_eq!(m.line, "季度目标");
    }

    #[test]
    fn skips_binary_and_requires_all_terms() {
        let dir = TempDir::new("bin");
        let path = dir.write("d.bin", b"abc\x00def needle\n");
        assert!(find_in_file(&path, 100, &["needle".to_string()], &Budget::start()).is_none());

        let path = dir.write("e.txt", b"alpha beta gamma\n");
        assert!(find_in_file(
            &path,
            100,
            &["alpha".to_string(), "beta".to_string()],
            &Budget::start()
        )
        .is_some());
        assert!(find_in_file(
            &path,
            100,
            &["alpha".to_string(), "delta".to_string()],
            &Budget::start()
        )
        .is_none());
    }

    #[test]
    fn utf8_bom_is_stripped() {
        let dir = TempDir::new("bom8");
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend("BOM文本".as_bytes());
        let path = dir.write("f.txt", &bytes);
        let m = find_in_file(&path, 100, &["文本".to_string()], &Budget::start()).unwrap();
        assert_eq!(m.line, "BOM文本");
    }

    #[test]
    fn long_line_preview_is_windowed() {
        let dir = TempDir::new("win");
        let mut text = String::from("x");
        text.push_str(&"y".repeat(500));
        text.push_str("NEEDLE-HERE");
        text.push_str(&"z".repeat(500));
        let path = dir.write("g.txt", text.as_bytes());
        let m = find_in_file(&path, 4000, &["needle".to_string()], &Budget::start()).unwrap();
        assert_eq!(m.line_no, 1);
        assert!(m.line.starts_with('…') && m.line.ends_with('…'));
        assert!(m.line.contains("NEEDLE-HERE"));
        assert!(m.line.chars().count() <= PREVIEW_MAX + 2);
    }

    #[test]
    fn budget_stops_scanning_and_flags_truncation() {
        let dir = TempDir::new("budget");
        let path = dir.write("h.txt", &vec![b'a'; 1000]);
        let budget = Budget::new(4, Duration::from_secs(5));
        assert!(find_in_file(&path, 1000, &["a".to_string()], &budget).is_none());
        assert!(budget.truncated());

        let budget = Budget::new(2000, Duration::from_secs(5));
        assert!(find_in_file(&path, 1000, &["a".to_string()], &budget).is_some());
        assert_eq!(budget.scanned(), 1);
        assert!(!budget.truncated());
    }

    #[test]
    fn time_budget_stops_scanning() {
        let dir = TempDir::new("time");
        let path = dir.write("i.txt", b"needle in file\n");
        let budget = Budget::new(1 << 30, Duration::from_secs(0));
        assert!(find_in_file(&path, 100, &["needle".to_string()], &budget).is_none());
        assert!(budget.truncated());
    }

    #[test]
    fn raw_cache_hits_and_invalidates() {
        let dir = TempDir::new("cache");
        let path = dir.write("cache.txt", b"needle one\n");
        assert!(find_in_file(&path, 100, &["needle".to_string()], &Budget::start()).is_some());
        let (h1, m1) = raw_cache_stats();
        // 第二次同文件读取：命中缓存（未命中数不再增长）。
        assert!(find_in_file(&path, 100, &["needle".to_string()], &Budget::start()).is_some());
        let (h2, m2) = raw_cache_stats();
        assert!(h2 > h1);
        assert_eq!(m2, m1);
        // 修改文件（内容变长 → size 变化）→ 键失效 → 新内容可匹配。
        std::fs::write(&path, b"needle one\nneedle two longer\n").unwrap();
        let m = find_in_file(&path, 100, &["two longer".to_string()], &Budget::start()).unwrap();
        assert_eq!(m.line_no, 2);
        let (_, m3) = raw_cache_stats();
        assert!(m3 > m2);
    }

    #[test]
    fn text_preview_decodes_common_encodings() {
        let dir = TempDir::new("preview");
        assert_eq!(
            read_text_preview(&dir.write("u8.txt", "hello 世界".as_bytes()), 4096).as_deref(),
            Some("hello 世界")
        );
        // UTF-16 需带 BOM（无 BOM 时按 NUL/GBK 启发式处理）。
        let mut u16b = vec![0xFF, 0xFE];
        u16b.extend(utf16_le("宽字符"));
        assert_eq!(
            read_text_preview(&dir.write("u16.txt", &u16b), 4096).as_deref(),
            Some("宽字符")
        );
        // GBK：中文两字节编码（lossy 回退）。
        let gbk: Vec<u8> = vec![0xD6, 0xD0, 0xCE, 0xC4]; // “中文”
        assert_eq!(
            read_text_preview(&dir.write("g.txt", &gbk), 4096).as_deref(),
            Some("中文")
        );
    }

    #[test]
    fn text_preview_rejects_binary_and_missing() {
        let dir = TempDir::new("preview-bin");
        let bin: Vec<u8> = std::iter::once(0u8).chain(b"PK\x03\x04".iter().copied()).collect();
        assert_eq!(read_text_preview(&dir.write("a.bin", &bin), 4096), None);
        assert_eq!(read_text_preview("Z:\\definitely\\missing.txt", 4096), None);
        assert_eq!(read_text_preview(&dir.write("empty.txt", b""), 4096).as_deref(), Some(""));
        assert_eq!(read_text_preview(&dir.write("b.txt", b"abc"), 0), None);
    }
}
