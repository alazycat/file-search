//! Query parsing, matching and ranking.
//!
//! Search is a parallel full scan of the in-memory index. On a 1M-entry index a
//! query takes a few milliseconds; no index warm-up or tokenization required.

use std::cmp::Ordering;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use memchr::{memchr2, memmem};
use rayon::prelude::*;
use regex::{Regex, RegexBuilder};

use crate::index::{Index, push_lower_aligned};
use fs_util as util;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    #[default]
    Any,
    File,
    Dir,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Substr,
    Glob,
    Fuzzy,
    /// 拼音首字母匹配：查询词在条目的 `pinyin_initials` 里做 substring。
    Pinyin,
    /// 正则匹配（`re:` 前缀），编译为大小写不敏感的 `regex::Regex`。
    Regex,
}

#[derive(Debug, Clone)]
pub struct Term {
    /// Lowercased pattern.
    pub text: String,
    pub mode: Mode,
    /// Char-level pattern, used by glob/fuzzy matchers.
    pub chars: Vec<char>,
    /// 编译好的正则（大小写不敏感），仅 `Mode::Regex` 有值。
    pub regex: Option<Regex>,
}

/// 拼音首字母匹配在本次查询中的参与方式，`parse` 时自动推断，供 UI 提示。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PinyinMode {
    /// 不参与（无纯字母词、无 `py:` 前缀）。
    #[default]
    Off,
    /// 纯 ASCII 字母词触发自动拼音加分（Substr 通道内的额外命中路径）。
    Auto,
    /// `py:` 前缀强制拼音匹配（该词仅走拼音，不命中原文）。
    Forced,
}

/// 结果排序键。自然方向：score/size/mtime 降序、name 升序，`-` 前缀反向。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortKey {
    #[default]
    Score,
    Name,
    Size,
    Mtime,
}

/// 结果排序方式。默认 `Score` + 不反向 = 原有「按相关度」行为。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SortSpec {
    pub key: SortKey,
    pub reverse: bool,
}

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub raw: String,
    pub terms: Vec<Term>,
    pub excludes: Vec<String>,
    /// Lowercase extensions without the dot.
    pub exts: Vec<String>,
    pub kind: Kind,
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// Lowercase path prefix, `\`-separated.
    /// 多目录过滤（OR）：任一 `in:` 词命中即通过；空 = 不过滤。
    pub unders: Vec<String>,
    /// 内容搜索词（`content:` / `grep:` 前缀），小写；多个词之间 AND。
    pub content: Vec<String>,
    /// 修改时间过滤（`mtime:` 前缀），Unix 秒，含端点。
    pub min_mtime: Option<u32>,
    pub max_mtime: Option<u32>,
    /// 结果排序方式（默认按相关度分数）。
    pub sort: SortSpec,
    /// 编译失败被丢弃的 `re:` 模式（模式 + 错误信息），供 UI 提示。
    pub regex_errors: Vec<String>,
    pub fuzzy: bool,
    pub limit: usize,
    /// 拼音首字母匹配的参与方式（任一词条激活即取更高优先级：Forced > Auto）。
    pub pinyin_mode: PinyinMode,
}

impl Default for SearchQuery {
    fn default() -> Self {
        Self {
            raw: String::new(),
            terms: Vec::new(),
            excludes: Vec::new(),
            exts: Vec::new(),
            kind: Kind::Any,
            min_size: None,
            max_size: None,
            unders: Vec::new(),
            content: Vec::new(),
            min_mtime: None,
            max_mtime: None,
            sort: SortSpec::default(),
            regex_errors: Vec::new(),
            fuzzy: false,
            limit: 500,
            pinyin_mode: PinyinMode::Off,
        }
    }
}

impl SearchQuery {
    /// True when the query cannot match anything meaningful (nothing typed).
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
            && self.excludes.is_empty()
            && self.exts.is_empty()
            && self.kind == Kind::Any
            && self.min_size.is_none()
            && self.max_size.is_none()
            && self.min_mtime.is_none()
            && self.max_mtime.is_none()
            && self.sort == SortSpec::default()
            && self.unders.is_empty()
            && self.content.is_empty()
    }

    pub fn has_text_terms(&self) -> bool {
        !self.terms.is_empty()
    }

    /// Whether the query searches inside file contents.
    pub fn has_content(&self) -> bool {
        !self.content.is_empty()
    }
}

fn lower(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    push_lower_aligned(&mut out, s);
    out
}

fn normalize_seps(s: &str) -> String {
    s.replace('/', "\\")
}

/// 按空白切分查询词，双引号内的空白不切分。
///
/// Windows 文件名不允许包含 `"`，引号只用于把含空格的路径/短语黏成一个词
/// （如 `in:"D:\My Files"`、`content:"hello world"`）；词两端的引号由解析侧
/// `trim_matches` 剥掉。引号不配对时剩余部分整体作为一个词。GUI 的拖入
/// 处理也用它拆分现有查询词（避免破坏带引号的 token）。
pub fn split_tokens(raw: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut in_quote = false;
    for (i, ch) in raw.char_indices() {
        match ch {
            '"' => in_quote = !in_quote,
            ' ' | '\t' if !in_quote => {
                if let Some(s) = start.take() {
                    out.push(&raw[s..i]);
                }
            }
            _ => {
                if start.is_none() {
                    start = Some(i);
                }
            }
        }
    }
    if let Some(s) = start {
        out.push(&raw[s..]);
    }
    out
}

/// Parse a user query string.
///
/// Supported filters:
/// `ext:rs,py`, `type:file`, `type:dir`, `size:>10mb`, `size:<1kb`, `size:1mb..2gb`,
/// `mtime:>7d`, `mtime:<2024-01-01`, `mtime:2024-01..2024-06`, `mtime:today`,
/// `in:D:\work`, `path:D:\work`, `content:词` / `grep:词`, and `!term` to exclude.
///
/// 词条通道：`re:pattern`（大小写不敏感正则，编译失败丢弃并记入 `regex_errors`）、
/// `*.rs` glob、`py:xm` 强制拼音，其余为子串/模糊。
/// 排序：`sort:score|name|size|mtime`，`-` 前缀反向（如 `sort:-mtime`）。
///
/// 拼音首字母匹配：`py:xm` 前缀强制仅拼音；纯 ASCII 字母词（非 glob/模糊）
/// 自动附加拼音首字母加分。推断结果写入 `SearchQuery::pinyin_mode`。
pub fn parse(raw: &str, fuzzy: bool) -> SearchQuery {
    let mut q = SearchQuery {
        raw: raw.to_string(),
        fuzzy,
        ..Default::default()
    };

    for raw_tok in split_tokens(raw) {
        // Windows 文件名不允许包含引号，词内的引号一律视为「黏合语法」剥掉
        // （覆盖 `in:"D:\My Files"` 这类前缀后接引号路径的写法）。
        let tok = raw_tok.replace('"', "");
        if tok.is_empty() {
            continue;
        }

        if let Some(rest) = tok.strip_prefix('!') {
            if !rest.is_empty() {
                q.excludes.push(lower(&normalize_seps(rest)));
            }
            continue;
        }

        if let Some(v) = tok
            .strip_prefix("ext:")
            .or_else(|| tok.strip_prefix("EXT:"))
        {
            for part in v.split(',') {
                let part = part.trim().trim_start_matches('*').trim_start_matches('.');
                if !part.is_empty() {
                    q.exts.push(lower(part));
                }
            }
            continue;
        }

        match lower(&tok).as_str() {
            "dir:" | "type:dir" | "type:folder" | "folder:" => {
                q.kind = Kind::Dir;
                continue;
            }
            "file:" | "type:file" => {
                q.kind = Kind::File;
                continue;
            }
            _ => {}
        }

        if let Some(v) = tok
            .strip_prefix("size:")
            .or_else(|| tok.strip_prefix("SIZE:"))
        {
            if let Some((min, max)) = parse_size(v) {
                q.min_size = min;
                q.max_size = max;
            }
            continue;
        }

        // 内容搜索词：`content:` / `grep:`（大小写均可，值统一小写）。
        let low = lower(&tok);
        if let Some(v) = low.strip_prefix("content:").or_else(|| low.strip_prefix("grep:")) {
            if !v.is_empty() {
                q.content.push(v.to_string());
            }
            continue;
        }

        // 时间过滤：`mtime:>7d` / `mtime:<2024-01-01` / `mtime:2024-01..2024-06`。
        if let Some(v) = low.strip_prefix("mtime:") {
            if let Some((min, max)) = parse_mtime(v) {
                q.min_mtime = min;
                q.max_mtime = max;
            }
            continue;
        }

        // 结果排序：`sort:name` / `sort:-mtime`。非法值忽略。
        if let Some(v) = low.strip_prefix("sort:") {
            if let Some(spec) = parse_sort(v) {
                q.sort = spec;
            }
            continue;
        }

        // 正则匹配：`re:模式`。前缀大小写均可，模式保留原始大小写（编译统一
        // 大小写不敏感）；编译失败时丢弃该词并记录，供 UI 提示。
        if low.starts_with("re:") {
            let pattern = &tok[3..];
            match RegexBuilder::new(pattern).case_insensitive(true).build() {
                Ok(re) => q.terms.push(Term {
                    text: pattern.to_string(),
                    mode: Mode::Regex,
                    chars: Vec::new(),
                    regex: Some(re),
                }),
                Err(err) => q.regex_errors.push(format!("{pattern}: {err}")),
            }
            continue;
        }

        if let Some(v) = tok
            .strip_prefix("in:")
            .or_else(|| tok.strip_prefix("path:"))
            .or_else(|| tok.strip_prefix("IN:"))
        {
            let v = normalize_seps(v);
            let mut l = lower(&v);
            // Strip a trailing separator so `in:D:\work\` works.
            while l.ends_with('\\') && l.len() > 3 {
                l.pop();
            }
            if !l.is_empty() {
                q.unders.push(l);
            }
            continue;
        }

        let text = lower(&normalize_seps(&tok));
        let glob = text.contains('*') || text.contains('?');
        // 显式前缀 `py:xm` → 强制 Pinyin 模式。
        let (text, mode) = if let Some(rest) = text.strip_prefix("py:") {
            (rest.to_string(), Mode::Pinyin)
        } else if glob {
            (text, Mode::Glob)
        } else if fuzzy {
            (text, Mode::Fuzzy)
        } else {
            // 自动拼音检测：纯 ASCII 小写字母 + 不超过 12 字符。
            // 短 ascii-only 词非常像用户在敲拼音首字母（xm, jdzj 等），
            // 但又不想强制：保留 Substr 作为 fallback，Pinyin 只在 term_score
            // 里作为**额外的加分路径**。这样 "xm" 既命中拼音 "项目" 也命中
            // 原文件名叫 "xm_photo" 的。
            (text, Mode::Substr)
        };
        // 推断拼音参与方式，与 term_score 的实际匹配分支保持一致：
        // `py:` 强制；Substr 且纯 ASCII 字母词走自动加分；Glob/Fuzzy 不参与。
        match mode {
            Mode::Pinyin => q.pinyin_mode = PinyinMode::Forced,
            Mode::Substr if text.chars().all(|c| c.is_ascii_alphabetic()) => {
                if q.pinyin_mode != PinyinMode::Forced {
                    q.pinyin_mode = PinyinMode::Auto;
                }
            }
            _ => {}
        }
        q.terms.push(Term {
            chars: text.chars().collect(),
            text,
            mode,
            regex: None,
        });
    }

    q
}

fn parse_size(s: &str) -> Option<(Option<u64>, Option<u64>)> {
    let s = s.trim();
    if let Some((a, b)) = s.split_once("..") {
        return Some((Some(parse_size_value(a)?), Some(parse_size_value(b)?)));
    }
    for (op, cmp) in [(">=", 0u8), ("<=", 1), (">", 2), ("<", 3), ("=", 4)] {
        if let Some(rest) = s.strip_prefix(op) {
            let v = parse_size_value(rest)?;
            return Some(match cmp {
                0 => (Some(v), None),
                1 => (None, Some(v)),
                2 => (Some(v.saturating_add(1)), None),
                3 => (None, Some(v.saturating_sub(1))),
                _ => (Some(v), Some(v)),
            });
        }
    }
    Some((Some(parse_size_value(s)?), None))
}

fn parse_size_value(s: &str) -> Option<u64> {
    let s = s.trim().trim_end_matches('b').trim_end_matches('B');
    let s = s.to_ascii_lowercase();
    let (num, mult) = if let Some(rest) = s.strip_suffix("kib").or_else(|| s.strip_suffix('k')) {
        (rest, 1024u64)
    } else if let Some(rest) = s.strip_suffix("mib").or_else(|| s.strip_suffix('m')) {
        (rest, 1024 * 1024)
    } else if let Some(rest) = s.strip_suffix("gib").or_else(|| s.strip_suffix('g')) {
        (rest, 1024 * 1024 * 1024)
    } else if let Some(rest) = s.strip_suffix("tib").or_else(|| s.strip_suffix('t')) {
        (rest, 1024u64 * 1024 * 1024 * 1024)
    } else {
        (s.as_str(), 1)
    };
    let value: f64 = num.trim().parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some((value * mult as f64) as u64)
}

/// `mtime:` 值解析 → (下界, 上界) Unix 秒，含端点。语法对齐 `size:`：
///
/// - `>7d` 最近 7 天内（晚于 7 天前），`<2024-01-01` 早于该日，`>=`/`<=` 含端点；
/// - `2024-01..2024-06` 区间，终止端整个时段（整月/整日）含入；
/// - `=2024-06-01` 整个命名时段（当天/当月/当年）；
/// - 裸值 = 自该时刻起（含）。
///
/// 相对单位 `d`/`h`/`w`/`mo`(30 天)/`y`(365 天)，支持小数（`1.5w`）；
/// 绝对日期 `YYYY[-MM[-DD]]`（`/` 分隔亦可），本地时区；`today` = 今天零点起。
fn parse_mtime(s: &str) -> Option<(Option<u32>, Option<u32>)> {
    let s = s.trim();
    if let Some((a, b)) = s.split_once("..") {
        let lo = parse_time_point(a.trim()).map(|(start, _)| start)?;
        let hi = parse_time_point(b.trim()).map(|(_, end)| end.saturating_sub(1))?;
        return Some((Some(lo), Some(hi)));
    }
    for (op, cmp) in [(">=", 0u8), ("<=", 1), (">", 2), ("<", 3), ("=", 4)] {
        if let Some(rest) = s.strip_prefix(op) {
            let (start, end) = parse_time_point(rest.trim())?;
            return Some(match cmp {
                0 => (Some(start), None),
                1 => (None, Some(end.saturating_sub(1))),
                2 => (Some(start.saturating_add(1)), None),
                3 => (None, Some(start.saturating_sub(1))),
                // `=`：整个命名时段（当天/当月/当年）。
                _ => (Some(start), Some(end.saturating_sub(1))),
            });
        }
    }
    // 裸值：自该时刻起（含）。
    parse_time_point(s).map(|(start, _)| (Some(start), None))
}

/// 把一个时间值解析为 `[start, end_exclusive)`（Unix 秒，本地时区）。
/// 相对时间与 `today` 只作为时间点参与比较（区间宽度 1 秒，供 `<=` 含端点）。
fn parse_time_point(s: &str) -> Option<(u32, u32)> {
    let now = now_unix_secs() as i64;
    if s.eq_ignore_ascii_case("today") {
        let off = util::local_offset_secs();
        let start = ((now + off).div_euclid(86_400) * 86_400 - off) as u32;
        return Some((start, start.saturating_add(86_400)));
    }
    try_relative_point(s, now).or_else(|| parse_date_span(s))
}

/// 相对时间：数字 + 单位（`d`/`h`/`w`/`mo`/`y`）。
fn try_relative_point(s: &str, now: i64) -> Option<(u32, u32)> {
    let low = s.to_ascii_lowercase();
    let (num, unit) = if let Some(rest) = low.strip_suffix("mo") {
        (rest, 30 * 86_400u64)
    } else if let Some(rest) = low.strip_suffix('d') {
        (rest, 86_400)
    } else if let Some(rest) = low.strip_suffix('h') {
        (rest, 3_600)
    } else if let Some(rest) = low.strip_suffix('w') {
        (rest, 7 * 86_400)
    } else if let Some(rest) = low.strip_suffix('y') {
        (rest, 365 * 86_400)
    } else {
        return None;
    };
    let value: f64 = num.trim().parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let delta = (value * unit as f64) as i64;
    let point = (now.saturating_sub(delta)).max(0) as u32;
    Some((point, point.saturating_add(1)))
}

/// 绝对日期 `YYYY-MM-DD` / `YYYY/MM/DD` / `YYYY-MM` / `YYYY`，返回该粒度时段。
/// 日粒度固定按 86400 s（忽略夏令时的 23/25 小时日）；日校验放宽到 1..=31，
/// 越界日期（如 2 月 30 日）会落到相邻月份，用于过滤无碍。
fn parse_date_span(s: &str) -> Option<(u32, u32)> {
    let s = s.replace('/', "-");
    let parts: Vec<&str> = s.split('-').collect();
    if parts.is_empty() || parts.len() > 3 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let year: i64 = parts[0].parse().ok()?;
    if !(1970..=2100).contains(&year) {
        return None;
    }
    let month = match parts.get(1) {
        Some(m) => {
            let m: u32 = m.trim().parse().ok()?;
            if !(1..=12).contains(&m) {
                return None;
            }
            m
        }
        None => 1,
    };
    let day = match parts.get(2) {
        Some(d) => {
            let d: u32 = d.trim().parse().ok()?;
            if !(1..=31).contains(&d) {
                return None;
            }
            d
        }
        None => 1,
    };
    let off = util::local_offset_secs();
    let start_days = util::days_from_civil(year, month, day);
    let end_days = match parts.len() {
        3 => start_days + 1,
        2 => {
            let (ny, nm) = if month == 12 {
                (year + 1, 1)
            } else {
                (year, month + 1)
            };
            util::days_from_civil(ny, nm, 1)
        }
        _ => util::days_from_civil(year + 1, 1, 1),
    };
    let start = (start_days * 86_400 - off) as u32;
    let end = (end_days * 86_400 - off) as u32;
    (end > start).then_some((start, end))
}

/// `sort:` 值解析：可选 `-` 前缀反向 + 键名（score/name/size/mtime）。
pub fn parse_sort(s: &str) -> Option<SortSpec> {
    let s = s.trim();
    let (reverse, s) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let key = match s {
        "score" => SortKey::Score,
        "name" => SortKey::Name,
        "size" => SortKey::Size,
        "mtime" => SortKey::Mtime,
        _ => return None,
    };
    Some(SortSpec { key, reverse })
}

fn now_unix_secs() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

/// 内容命中的行预览（仅 `content:` / `grep:` 查询有值）。
#[derive(Debug, Clone)]
pub struct LinePreview {
    /// 1-based line number.
    pub no: u32,
    /// Truncated line text around the match.
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct Hit {
    pub idx: u32,
    pub score: u32,
    pub path: String,
    pub name: String,
    pub size: u64,
    pub mtime: u32,
    pub is_dir: bool,
    /// 首个内容命中行（内容搜索时才有）。
    pub line: Option<LinePreview>,
    /// 拼音命中映射回原文件名的高亮区间（字节、已合并；`py:` 与自动拼音
    /// 通道）。内容搜索路径（锁外拿不到 index）为空。
    pub py_ranges: Vec<std::ops::Range<u32>>,
}

#[derive(Debug, Clone, Default)]
pub struct SearchOutcome {
    pub hits: Vec<Hit>,
    /// Total number of matching entries (may exceed `hits.len()`).
    pub total: usize,
    pub elapsed: Duration,
    /// 内容搜索实际尝试读取的文件数（无 `content:` 时为 0）。
    pub content_scanned: usize,
    /// 内容搜索达到预算被截断（结果可能不完整）。
    pub content_truncated: bool,
}

/// Byte length of the extension part without the dot.
fn ext_of(name: &str) -> Option<&str> {
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() {
        return None;
    }
    Some(ext)
}

fn is_boundary(path: &str, pos: usize) -> bool {
    if pos == 0 {
        return true;
    }
    matches!(
        path.as_bytes()[pos - 1],
        b'\\' | b'/' | b'_' | b'-' | b'.' | b' ' | b'(' | b'[' | b'{'
    )
}

#[inline]
fn fold_char(c: char) -> char {
    c.to_ascii_lowercase()
}

/// Case-insensitive substring search on a path.
///
/// ASCII needles use `memchr2` + `eq_ignore_ascii_case` (SIMD fast path). For
/// non-ASCII needles (CJK, accented text) the bytes are compared as-is: CJK has
/// no case, so this is exact; case variants of cased non-ASCII letters in the
/// *directory* part are not folded (file names are matched via `lower_name`).
///
/// `needle_lower` must already be lowercased. The returned byte offset is
/// always on a char boundary (ASCII bytes cannot match inside a multi-byte
/// UTF-8 sequence; exact matches respect UTF-8 self-synchronization).
pub(crate) fn find_ci(hay: &str, needle_lower: &str) -> Option<usize> {
    if needle_lower.is_empty() {
        return Some(0);
    }
    if needle_lower.is_ascii() {
        return find_ascii_ci(hay, needle_lower);
    }
    // Non-ASCII needle: a direct search works for pure CJK (no case), but a
    // mixed needle such as `rust网络` must also match an original `Rust网络`.
    if let Some(pos) = memmem::find(hay.as_bytes(), needle_lower.as_bytes()) {
        return Some(pos);
    }
    // Anchor on the longest ASCII run in the needle, search it case-insensitively
    // (SIMD), then verify the whole needle at that position.
    let mut best: Option<(usize, &str)> = None;
    for (start, run) in ascii_runs(needle_lower) {
        if run.len() >= 2 && best.is_none_or(|(_, b)| b.len() < run.len()) {
            best = Some((start, run));
        }
    }
    if let Some((anchor_off, anchor)) = best {
        let mut from = 0usize;
        while let Some(rel) = find_ascii_ci(&hay[from..], anchor) {
            let at = from + rel;
            if let Some(start) = at.checked_sub(anchor_off)
                && match_ci_at(hay, start, needle_lower)
            {
                return Some(start);
            }
            from = at + 1;
            if from >= hay.len() {
                break;
            }
        }
        return None;
    }
    // No usable ASCII anchor (e.g. `中a文`): fall back to a char-position scan.
    hay.char_indices()
        .find(|(i, _)| match_ci_at(hay, *i, needle_lower))
        .map(|(i, _)| i)
}

fn find_ascii_ci(hay: &str, needle_lower: &str) -> Option<usize> {
    let hay = hay.as_bytes();
    let needle = needle_lower.as_bytes();
    let first = needle[0];
    let upper = first.to_ascii_uppercase();
    let mut start = 0usize;
    while start + needle.len() <= hay.len() {
        let at = start + memchr2(first, upper, &hay[start..])?;
        if at + needle.len() > hay.len() {
            return None;
        }
        if hay[at..at + needle.len()].eq_ignore_ascii_case(needle) {
            return Some(at);
        }
        start = at + 1;
    }
    None
}

/// ASCII runs of length >= 2 with their byte offsets in `s`.
fn ascii_runs(s: &str) -> Vec<(usize, &str)> {
    let mut runs = Vec::new();
    let bytes = s.as_bytes();
    let mut start: Option<usize> = None;
    for (i, b) in bytes.iter().enumerate() {
        if b.is_ascii() {
            if start.is_none() {
                start = Some(i);
            }
        } else if let Some(from) = start.take()
            && i - from >= 2
        {
            runs.push((from, &s[from..i]));
        }
    }
    if let Some(from) = start
        && bytes.len() - from >= 2
    {
        runs.push((from, &s[from..]));
    }
    runs
}

fn match_ci_at(hay: &str, start: usize, needle_lower: &str) -> bool {
    let end = start + needle_lower.len();
    if end > hay.len() || !hay.is_char_boundary(start) || !hay.is_char_boundary(end) {
        return false;
    }
    hay.as_bytes()[start..end].eq_ignore_ascii_case(needle_lower.as_bytes())
}

/// Case-insensitive prefix test (`prefix_lower` is already lowercased).
fn starts_with_ci(path: &str, prefix_lower: &str) -> bool {
    if path.len() < prefix_lower.len() {
        return false;
    }
    // Folding is byte-wise: ASCII letters match either case, non-ASCII bytes
    // must match exactly (CJK has no case).
    path.as_bytes()[..prefix_lower.len()].eq_ignore_ascii_case(prefix_lower.as_bytes())
}

fn glob_match_ci(pattern: &[char], text: &str) -> bool {
    let chars: Vec<char> = text.chars().map(fold_char).collect();
    glob_match(pattern, &chars)
}

fn glob_match(pattern: &[char], text: &[char]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            mark = t;
            p += 1;
        } else if let Some(s) = star {
            p = s + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

/// Greedy subsequence match of `pattern` inside `name`: returns the score and
/// the byte ranges of the matched characters (ascending, adjacent chars merged).
fn fuzzy_positions(name: &str, pattern: &[char]) -> Option<(u32, Vec<std::ops::Range<usize>>)> {
    if pattern.is_empty() {
        return Some((0, Vec::new()));
    }
    let mut iter = name.char_indices();
    let mut prev_end: Option<usize> = None;
    let mut start = 0usize;
    let mut gaps = 0u32;
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for &pc in pattern {
        let (i, c) = loop {
            let (i, c) = iter.next()?;
            if fold_char(c) == pc {
                break (i, c);
            }
        };
        match prev_end {
            Some(prev) => {
                if i > prev {
                    gaps += 1;
                }
            }
            None => start = i,
        }
        let end = i + c.len_utf8();
        match ranges.last_mut() {
            Some(last) if last.end == i => last.end = end,
            _ => ranges.push(i..end),
        }
        prev_end = Some(end);
    }
    let end = prev_end.unwrap_or(start);
    let span = (end - start) as u32;
    let bonus = if gaps == 0 { 100 } else { 0 };
    let started_at_boundary = is_boundary(name, start);
    let mut score =
        700i32 + bonus - (gaps as i32 * 6) - span as i32 + if started_at_boundary { 40 } else { 0 };
    if name.chars().map(fold_char).eq(pattern.iter().copied()) {
        score += 400;
    }
    Some((score.max(1) as u32, ranges))
}

fn fuzzy_score(name: &str, pattern: &[char]) -> Option<u32> {
    fuzzy_positions(name, pattern).map(|(score, _)| score)
}

/// 在一个条目的拼音首字母串里定位查询词的首个命中（字节位置）。
///
/// 前缀命中返回 0，子串命中返回其位置；完全不匹配返回 None。
fn pinyin_find(pinyin: &str, needle: &str) -> Option<usize> {
    if pinyin.is_empty() || needle.is_empty() || needle.len() > pinyin.len() {
        return None;
    }
    if pinyin.starts_with(needle) {
        return Some(0);
    }
    memmem::find(pinyin.as_bytes(), needle.as_bytes())
}

/// 在一个条目的拼音首字母串里匹配查询词。
///
/// 前缀匹配得分最高（文件名的拼音首字母就是 query），子串次之。
/// 完全不匹配返回 None。
fn pinyin_score(pinyin: &str, needle: &str) -> Option<u32> {
    pinyin_find(pinyin, needle).map(|pos| {
        if pos == 0 {
            900
        } else {
            700 - (pos.min(100) as u32)
        }
    })
}

fn term_score(name: &str, path: &str, pinyin: &str, term: &Term) -> Option<u32> {
    match term.mode {
        Mode::Substr => {
            // Prefer the (already lowercased) file name; only fall back to the
            // path, where matching is case-insensitive on the fly.
            let mut score: Option<u32> = None;
            if name == term.text {
                score = Some(1200);
            } else if name.starts_with(&term.text) {
                score = Some(1000);
            } else if let Some(np) = memmem::find(name.as_bytes(), term.text.as_bytes()) {
                score = Some(820 - (np.min(200) as u32));
            }
            if let Some(pos) = find_ci(path, &term.text) {
                let mut ps = if pos == 0 { 520 } else { 420 - (pos.min(360) as u32 / 2) };
                if is_boundary(path, pos) {
                    ps += 40;
                }
                score = Some(score.map_or(ps, |s| s.max(ps)));
            }
            // 自动拼音匹配：查询词全是 ASCII 字母时额外尝试拼音首字母。
            // 这个分支**只加分不否决**——就算拼音没命中，只要文件名或路径命中就通过。
            if term.text.is_ascii()
                && !term.text.is_empty()
                && term.text.chars().all(|c| c.is_ascii_alphabetic())
            {
                if let Some(py) = pinyin_score(pinyin, &term.text) {
                    score = Some(score.map_or(py, |s| s.max(py)));
                }
            }
            score
        }
        Mode::Glob => {
            if glob_match_ci(&term.chars, name) {
                return Some(1000);
            }
            if path
                .split('\\')
                .any(|comp| glob_match_ci(&term.chars, comp))
            {
                return Some(650);
            }
            glob_match_ci(&term.chars, path).then_some(400)
        }
        Mode::Fuzzy => fuzzy_score(name, &term.chars)
            .or_else(|| fuzzy_score(path, &term.chars).map(|s| s.saturating_sub(250))),
        Mode::Pinyin => {
            // 显式 py: 前缀：只走拼音匹配，不做文件名 substring。
            pinyin_score(pinyin, &term.text)
        }
        Mode::Regex => {
            // 与 Glob 通道同构：文件名 > 路径组件 > 全路径。
            let Some(re) = term.regex.as_ref() else {
                return None;
            };
            if re.is_match(name) {
                return Some(1000);
            }
            if path.split('\\').any(|comp| re.is_match(comp)) {
                return Some(650);
            }
            re.is_match(path).then_some(400)
        }
    }
}

#[inline]
fn matches_common(index: &Index, i: usize, q: &SearchQuery, name: &str, path: &str) -> bool {
    let e = index.entry(i);
    match q.kind {
        Kind::Any => {}
        Kind::File if e.is_dir() => return false,
        Kind::Dir if !e.is_dir() => return false,
        _ => {}
    }
    if !q.exts.is_empty() {
        if e.is_dir() {
            return false;
        }
        let Some(ext) = ext_of(name) else {
            return false;
        };
        if !q.exts.iter().any(|want| ext.eq_ignore_ascii_case(want)) {
            return false;
        }
    }
    if let Some(min) = q.min_size
        && e.size < min
    {
        return false;
    }
    if let Some(max) = q.max_size
        && e.size > max
    {
        return false;
    }
    if let Some(min) = q.min_mtime
        && e.mtime < min
    {
        return false;
    }
    if let Some(max) = q.max_mtime
        && e.mtime > max
    {
        return false;
    }
    if !q.unders.is_empty() && !q.unders.iter().any(|u| is_under_dir(path, u)) {
        return false;
    }
    if !q.excludes.is_empty()
        && q.excludes
            .iter()
            .any(|ex| find_ci(path, ex).is_some() || name.contains(ex.as_str()))
    {
        return false;
    }
    true
}

#[inline]
fn match_score(index: &Index, i: usize, q: &SearchQuery) -> Option<u32> {
    let name = index.lower_name(i);
    let path = index.path(i);
    if !matches_common(index, i, q, name, path) {
        return None;
    }
    if q.terms.is_empty() {
        return Some(0);
    }
    let pinyin = index.pinyin(i);
    let mut total = 0u32;
    for (n, term) in q.terms.iter().enumerate() {
        let s = term_score(name, path, pinyin, term)?;
        total += if n + 1 == q.terms.len() { s * 2 } else { s };
    }
    // Prefer shallower paths and files over directories as a tie breaker.
    let depth = path.bytes().filter(|&b| b == b'\\').count() as u32;
    total = total.saturating_sub(depth * 2);
    Some(total)
}

/// Run a query. Results are ranked by filename relevance, then by depth/length.
///
/// 带 `content:` 词时走两阶段：`metadata_pass`（索引上筛选打分）+ `content_pass`
/// （锁外逐文件读内容）。
pub fn search(index: &Index, q: &SearchQuery) -> SearchOutcome {
    let started = Instant::now();
    let mut outcome = SearchOutcome::default();
    if q.is_empty() || index.is_empty() {
        outcome.elapsed = started.elapsed();
        return outcome;
    }
    if q.has_content() {
        let candidates = metadata_pass(index, q);
        return content_pass(&candidates, q, started);
    }

    let limit = q.limit.clamp(1, 5000);
    let total = AtomicUsize::new(0);
    const CHUNK: usize = 8192;

    // 主排序键（score/name/size/mtime）+ rank_order 兜底。Top-N 选择可分解：
    // 每块按同一比较器先取前 N，合并后再排序，与全局 Top-N 一致。
    let cmp = |a: &(u32, u32), b: &(u32, u32)| {
        sort_order(index, a, b, q.sort).then_with(|| rank_order(index, a, b))
    };

    let mut candidates: Vec<(u32, u32)> = index
        .entries
        .par_chunks(CHUNK)
        .enumerate()
        .map(|(chunk_idx, chunk)| {
            let mut local: Vec<(u32, u32)> = Vec::new();
            let mut matches = 0usize;
            for (offset, e) in chunk.iter().enumerate() {
                if e.is_deleted() {
                    continue;
                }
                let i = chunk_idx * CHUNK + offset;
                if let Some(score) = match_score(index, i, q) {
                    matches += 1;
                    local.push((score, i as u32));
                }
            }
            total.fetch_add(matches, AtomicOrdering::Relaxed);
            if local.len() > limit {
                local.select_nth_unstable_by(limit, &cmp);
                local.truncate(limit);
            }
            local
        })
        .reduce(Vec::new, |mut acc, mut v| {
            acc.append(&mut v);
            acc
        });

    outcome.total = total.load(AtomicOrdering::Relaxed);

    candidates.sort_unstable_by(&cmp);
    candidates.truncate(limit);

    outcome.hits = candidates
        .into_iter()
        .map(|(score, idx)| {
            let i = idx as usize;
            let e = *index.entry(i);
            Hit {
                idx,
                score,
                path: index.path(i).to_string(),
                name: index.name(i).to_string(),
                size: e.size,
                mtime: e.mtime,
                is_dir: e.is_dir(),
                line: None,
                py_ranges: pinyin_highlight(index.name(i), index.pinyin(i), q),
            }
        })
        .collect();
    outcome.elapsed = started.elapsed();
    outcome
}

/// Byte ranges of all query matches inside `text`, for GUI result highlighting.
///
/// Coverage by mode: Substr (every occurrence of every term), `re:` (regex
/// matches), fuzzy (greedy subsequence positions; a contiguous substring match
/// is preferred when one exists). Glob and pinyin have no literal character
/// mapping in the display text and are skipped. Offsets are valid on `text`
/// because the lowercase transform used for matching keeps byte alignment
/// (see `push_lower_aligned`). Output is sorted, non-overlapping and always on
/// char boundaries.
pub fn highlight_ranges(text: &str, q: &SearchQuery) -> Vec<std::ops::Range<usize>> {
    let lower_text = lower(text);
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for term in &q.terms {
        match term.mode {
            Mode::Substr if !term.text.is_empty() => {
                for pos in memmem::find_iter(lower_text.as_bytes(), term.text.as_bytes()) {
                    ranges.push(pos..pos + term.text.len());
                }
            }
            Mode::Regex => {
                if let Some(re) = &term.regex {
                    for m in re.find_iter(&lower_text) {
                        ranges.push(m.start()..m.end());
                    }
                }
            }
            Mode::Fuzzy if !term.chars.is_empty() => {
                if let Some(pos) = memmem::find(lower_text.as_bytes(), term.text.as_bytes()) {
                    ranges.push(pos..pos + term.text.len());
                } else if let Some((_, spans)) = fuzzy_positions(text, &term.chars) {
                    ranges.extend(spans);
                }
            }
            _ => {}
        }
    }
    merge_ranges(ranges)
}

/// Byte ranges of all `content:` word occurrences inside `text`, for
/// highlighting the content-hit line preview in the GUI.
pub fn content_ranges(text: &str, words: &[String]) -> Vec<std::ops::Range<usize>> {
    let lower_text = lower(text);
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for w in words {
        if w.is_empty() {
            continue;
        }
        for pos in memmem::find_iter(lower_text.as_bytes(), w.as_bytes()) {
            ranges.push(pos..pos + w.len());
        }
    }
    merge_ranges(ranges)
}

/// 拼音命中 → 原文件名字节高亮区间（与 `term_score` 的拼音参与分支一致：
/// 显式 `py:` 词总是尝试；纯 ASCII 字母词走自动拼音加分通道）。
/// 输出已合并、落在 char 边界上；无拼音命中时为空。
fn pinyin_highlight(name: &str, pinyin: &str, q: &SearchQuery) -> Vec<std::ops::Range<u32>> {
    if pinyin.is_empty() || q.terms.is_empty() {
        return Vec::new();
    }
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for term in &q.terms {
        let explicit = matches!(term.mode, Mode::Pinyin);
        let auto_word = !explicit
            && term.text.is_ascii()
            && !term.text.is_empty()
            && term.text.chars().all(|c| c.is_ascii_alphabetic());
        if !(explicit || auto_word) {
            continue;
        }
        if let Some(pos) = pinyin_find(pinyin, &term.text) {
            let hit_end = pos + term.text.len();
            ranges.extend(crate::pinyin::map_range_to_name(name, pos, hit_end));
        }
    }
    merge_ranges(ranges)
        .into_iter()
        .map(|r| r.start as u32..r.end as u32)
        .collect()
}

/// 路径是否位于 `under` 目录之下（大小写不敏感；边界处必须是路径分隔符）。
fn is_under_dir(path: &str, under: &str) -> bool {
    if !starts_with_ci(path, under) {
        return false;
    }
    if path.len() > under.len()
        && !under.ends_with('\\')
        && path.as_bytes()[under.len()] != b'\\'
    {
        return false;
    }
    true
}

/// 父目录路径列高亮：普通词条（Substr/Regex/Fuzzy）在父目录文本中的命中，
/// 加上 `in:`/`path:` 目录前缀——父目录命中任一 under 目录时高亮最长命中
/// 前缀（多目录前缀可能互相嵌套，最长者语义最准确；lower 折叠保持字节对齐）。
pub fn path_ranges(parent: &str, q: &SearchQuery) -> Vec<std::ops::Range<usize>> {
    let mut ranges = highlight_ranges(parent, q);
    let mut best: Option<&String> = None;
    for u in &q.unders {
        if starts_with_ci(parent, u) && best.map_or(true, |b| u.len() > b.len()) {
            best = Some(u);
        }
    }
    if let Some(u) = best {
        ranges.push(0..u.len());
    }
    merge_ranges(ranges)
}

/// 合并高亮区间（排序 + 相邻/重叠合并），供 GUI 把多来源区间（名称列的
/// `highlight_ranges` 与 `Hit::py_ranges`）取并集。
pub fn merge_highlight_ranges(ranges: Vec<std::ops::Range<usize>>) -> Vec<std::ops::Range<usize>> {
    merge_ranges(ranges)
}

/// Sort by start position and merge overlapping or adjacent ranges.
fn merge_ranges(mut ranges: Vec<std::ops::Range<usize>>) -> Vec<std::ops::Range<usize>> {
    ranges.sort_unstable_by_key(|r| (r.start, r.end));
    let mut out: Vec<std::ops::Range<usize>> = Vec::with_capacity(ranges.len());
    for r in ranges {
        match out.last_mut() {
            Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
            _ => out.push(r),
        }
    }
    out
}

/// Ordering helper for external rankings (higher score first).
pub fn cmp_hits(a: &Hit, b: &Hit) -> Ordering {
    b.score
        .cmp(&a.score)
        .then_with(|| a.name.len().cmp(&b.name.len()))
        .then_with(|| a.path.len().cmp(&b.path.len()))
}

/// Canonical candidate ordering: score desc, then shorter names, files before
/// dirs, shallower paths, then index order. Shared by `search` and
/// `metadata_pass`.
fn rank_order(index: &Index, a: &(u32, u32), b: &(u32, u32)) -> Ordering {
    b.0.cmp(&a.0)
        .then_with(|| {
            let (na, nb) = (
                index.lower_name(a.1 as usize),
                index.lower_name(b.1 as usize),
            );
            na.len().cmp(&nb.len())
        })
        .then_with(|| {
            index
                .entry(a.1 as usize)
                .is_dir()
                .cmp(&index.entry(b.1 as usize).is_dir())
        })
        .then_with(|| {
            index
                .entry(a.1 as usize)
                .path_len
                .cmp(&index.entry(b.1 as usize).path_len)
        })
        .then_with(|| a.1.cmp(&b.1))
}

/// 主排序键比较（`sort:` token / GUI 按钮 / CLI `--sort`），自然方向：
/// score/size/mtime 降序、name 升序；`reverse` 整体反向。键相同时由调用方
/// 链接 `rank_order` 兜底。
fn sort_order(index: &Index, a: &(u32, u32), b: &(u32, u32), spec: SortSpec) -> Ordering {
    let ord = match spec.key {
        SortKey::Score => b.0.cmp(&a.0),
        SortKey::Name => index
            .lower_name(a.1 as usize)
            .cmp(index.lower_name(b.1 as usize)),
        SortKey::Size => index
            .entry(b.1 as usize)
            .size
            .cmp(&index.entry(a.1 as usize).size),
        SortKey::Mtime => index
            .entry(b.1 as usize)
            .mtime
            .cmp(&index.entry(a.1 as usize).mtime),
    };
    if spec.reverse {
        ord.reverse()
    } else {
        ord
    }
}

/// 内容搜索的中间候选：元数据阶段完成筛选与打分后，携带所有权数据退出
/// 索引读锁（文件 I/O 阶段不再持有锁）。
#[derive(Debug, Clone)]
pub struct ScoredCandidate {
    pub idx: u32,
    pub score: u32,
    pub path: String,
    pub name: String,
    pub size: u64,
    pub mtime: u32,
}

/// 内容搜索第一阶段：在索引上做名称/元数据过滤与打分，返回带所有权的候选。
///
/// 目录与超过单文件大小上限的文件直接排除；候选按 `content::MAX_CANDIDATES`
/// 截断——有名称词时按相关性排序取前缀，纯内容查询（无名称词）按大小升序
/// 取前缀，让预算内尽量多扫小文件。
pub fn metadata_pass(index: &Index, q: &SearchQuery) -> Vec<ScoredCandidate> {
    const CHUNK: usize = 8192;
    let max_file = crate::content::MAX_FILE_BYTES;

    let mut candidates: Vec<(u32, u32)> = index
        .entries
        .par_chunks(CHUNK)
        .enumerate()
        .map(|(chunk_idx, chunk)| {
            let mut local: Vec<(u32, u32)> = Vec::new();
            for (offset, e) in chunk.iter().enumerate() {
                if e.is_deleted() || e.is_dir() || e.size > max_file {
                    continue;
                }
                let i = chunk_idx * CHUNK + offset;
                if let Some(score) = match_score(index, i, q) {
                    local.push((score, i as u32));
                }
            }
            local
        })
        .reduce(Vec::new, |mut acc, mut v| {
            acc.append(&mut v);
            acc
        });

    if q.sort != SortSpec::default() {
        // 显式排序请求优先于预算启发式（内容阶段保持候选顺序，即用户要求的顺序）。
        candidates.sort_unstable_by(|a, b| {
            sort_order(index, a, b, q.sort).then_with(|| rank_order(index, a, b))
        });
    } else if q.terms.is_empty() {
        candidates.sort_unstable_by_key(|&(_, i)| index.entry(i as usize).size);
    } else {
        candidates.sort_unstable_by(|a, b| rank_order(index, a, b));
    }
    candidates.truncate(crate::content::MAX_CANDIDATES);

    candidates
        .into_iter()
        .map(|(score, idx)| {
            let i = idx as usize;
            let e = *index.entry(i);
            ScoredCandidate {
                idx,
                score,
                path: index.path(i).to_string(),
                name: index.name(i).to_string(),
                size: e.size,
                mtime: e.mtime,
            }
        })
        .collect()
}

/// 内容命中的固定加分：让名称命中的文件排在纯内容命中之上。
const CONTENT_SCORE_BONUS: u32 = 350;

/// 内容搜索第二阶段：在锁外逐文件读取内容并匹配 `q.content`。
///
/// `candidates` 需已按展示顺序排好；命中文件保持该顺序（`take(limit)` 截断）。
pub fn content_pass(
    candidates: &[ScoredCandidate],
    q: &SearchQuery,
    started: Instant,
) -> SearchOutcome {
    let mut outcome = SearchOutcome::default();
    let budget = crate::content::Budget::start();
    // 携带候选下标收集命中，保证 hit 与候选一一对应（filter_map 会跳过未命中的候选）。
    let matched: Vec<(usize, crate::content::ContentMatch)> = if q.content.is_empty() {
        Vec::new()
    } else {
        candidates
            .par_iter()
            .enumerate()
            .filter_map(|(i, c)| {
                crate::content::find_in_file(&c.path, c.size, &q.content, &budget).map(|m| (i, m))
            })
            .collect()
    };
    outcome.total = matched.len();
    outcome.content_scanned = budget.scanned();
    outcome.content_truncated = budget.truncated();

    let limit = q.limit.clamp(1, 5000);
    outcome.hits = matched
        .into_iter()
        .take(limit)
        .map(|(i, m)| {
            let c = &candidates[i];
            Hit {
                idx: c.idx,
                score: c.score.saturating_add(CONTENT_SCORE_BONUS),
                path: c.path.clone(),
                name: c.name.clone(),
                size: c.size,
                mtime: c.mtime,
                is_dir: false,
                line: Some(LinePreview {
                    no: m.line_no,
                    text: m.line,
                }),
                // 内容路径在锁外运行拿不到 index 的拼音串，名称列拼音高亮
                // 留空（内容命中行本身有高亮）。
                py_ranges: Vec::new(),
            }
        })
        .collect();
    outcome.elapsed = started.elapsed();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{FLAG_DIR, Index};

    fn sample() -> Index {
        let mut i = Index::new();
        i.insert("C:\\Users\\Jin\\Documents\\report.docx", 5000, 100, 0);
        i.insert("C:\\Users\\Jin\\Documents\\notes.txt", 100, 100, 0);
        i.insert("C:\\Users\\Jin\\Pictures", 0, 100, FLAG_DIR);
        i.insert("D:\\Games\\report.bin", 20_000_000, 100, 0);
        i.insert("D:\\code\\rust\\main.rs", 900, 100, 0);
        i.rebuild_lookup();
        i
    }

    fn run(raw: &str, fuzzy: bool) -> SearchOutcome {
        let index = sample();
        let q = parse(raw, fuzzy);
        search(&index, &q)
    }

    #[test]
    fn parses_filters() {
        let q = parse("ext:rs,py size:>1mb in:D:/code type:file report", true);
        assert_eq!(q.exts, vec!["rs", "py"]);
        assert_eq!(q.min_size, Some(1024 * 1024 + 1));
        assert_eq!(q.unders, vec!["d:\\code"]);
        assert_eq!(q.kind, Kind::File);
        assert!(q.fuzzy);
        assert_eq!(q.terms.len(), 1);
    }

    #[test]
    fn size_parsing() {
        assert_eq!(
            parse_size(">10mb"),
            Some((Some(10 * 1024 * 1024 + 1), None))
        );
        assert_eq!(parse_size("<2k"), Some((None, Some(2047))));
        assert_eq!(
            parse_size("1kb..2mb"),
            Some((Some(1024), Some(2 * 1024 * 1024)))
        );
        assert_eq!(parse_size("garbage"), None);
    }

    #[test]
    fn multiple_under_dirs_or() {
        // 多个 in: 词全部收集（顺序保留）。
        let q = parse(r#"in:"D:\code" in:"C:\Users""#, false);
        assert_eq!(q.unders, vec![r#"d:\code"#, r#"c:\users"#]);
        // 过滤 OR：任一目录命中即通过（无文本词 = under 内全部条目）。
        let index = sample();
        let hits = search(&index, &q);
        let paths: Vec<&str> = hits.hits.iter().map(|h| h.path.as_str()).collect();
        assert!(paths.contains(&"D:\\code\\rust\\main.rs"));
        assert!(paths.contains(&"C:\\Users\\Jin\\Documents\\notes.txt"));
        // 两个目录之外的命中被排除。
        assert!(!paths.contains(&"D:\\Games\\report.bin"));
        // 尾部分隔符与嵌套目录（最长前缀命中）。
        let q2 = parse(r#"in:"D:\code\" in:"D:\code\rust""#, false);
        assert_eq!(q2.unders, vec!["d:\\code", "d:\\code\\rust"]);
        let nested = path_ranges(
            r#"D:\code\rust\deep\x.rs"#,
            &parse(r#"in:"D:\code" in:"D:\code\rust""#, false),
        );
        // 最长命中目录前缀（d:\code\rust）被高亮。
        let hit_len = "d:\\code\\rust".len();
        assert!(nested.contains(&(0..hit_len)));
    }

    #[test]
    fn finds_by_name() {
        let out = run("report", false);
        assert_eq!(out.total, 2);
        assert!(out.hits.iter().any(|h| h.name == "report.docx"));
        assert!(out.hits.iter().any(|h| h.name == "report.bin"));
    }

    #[test]
    fn filters_by_ext_and_kind() {
        let out = run("ext:rs main", false);
        assert_eq!(out.total, 1);
        assert_eq!(out.hits[0].name, "main.rs");

        let out = run("pictures type:dir", false);
        assert_eq!(out.total, 1);
        assert!(out.hits[0].is_dir);
    }

    #[test]
    fn matches_path_components() {
        let out = run("jin notes", false);
        assert_eq!(out.total, 1);
        assert_eq!(out.hits[0].name, "notes.txt");
    }

    #[test]
    fn glob_and_fuzzy() {
        let out = run("*.rs", false);
        assert_eq!(out.total, 1);

        let out = run("rprt", true);
        assert!(out.hits.iter().any(|h| h.name == "report.docx"));
    }

    #[test]
    fn pinyin_mode_detection() {
        // `py:` 前缀 → 强制。
        assert_eq!(parse("py:jdzj", false).pinyin_mode, PinyinMode::Forced);
        // 纯 ASCII 字母词 → 自动加分。
        assert_eq!(parse("jdzj", false).pinyin_mode, PinyinMode::Auto);
        // 中文词 → 不参与。
        assert_eq!(parse("报告", false).pinyin_mode, PinyinMode::Off);
        // 含数字/符号 → 不参与。
        assert_eq!(parse("xm2", false).pinyin_mode, PinyinMode::Off);
        assert_eq!(parse("foo-bar", false).pinyin_mode, PinyinMode::Off);
        // Glob 与模糊模式不走拼音自动通道。
        assert_eq!(parse("*.rs", false).pinyin_mode, PinyinMode::Off);
        assert_eq!(parse("rprt", true).pinyin_mode, PinyinMode::Off);
        // 过滤器 token 不触发。
        assert_eq!(parse("ext:pdf size:>1mb", false).pinyin_mode, PinyinMode::Off);
        // 强制优先于自动，与词条顺序无关。
        assert_eq!(parse("xm py:jdzj", false).pinyin_mode, PinyinMode::Forced);
        assert_eq!(parse("py:jdzj xm", false).pinyin_mode, PinyinMode::Forced);
    }

    #[test]
    fn excludes_work() {
        let out = run("report !docx", false);
        assert_eq!(out.total, 1);
        assert_eq!(out.hits[0].name, "report.bin");
    }

    #[test]
    fn path_matching_is_case_insensitive() {
        let out = run("USERS", false);
        assert_eq!(out.total, 3);

        let out = run(r"in:C:\Users\Jin", false);
        assert_eq!(out.total, 3);

        let out = run("DOCUMENTS", false);
        assert_eq!(out.total, 2);
    }

    #[test]
    fn matches_cjk_paths() {
        let mut index = Index::new();
        index.insert(r"D:\项目\报告\季度总结.docx", 100, 1, 0);
        index.insert(r"D:\项目\readme.md", 50, 1, 0);
        index.rebuild_lookup();

        let out = search(&index, &parse("项目", false));
        assert_eq!(out.total, 2);
        let out = search(&index, &parse("季度", false));
        assert_eq!(out.total, 1);
        assert_eq!(out.hits[0].name, "季度总结.docx");
        let out = search(&index, &parse(r"in:D:\项目", false));
        assert_eq!(out.total, 2);
    }

    #[test]
    fn matches_mixed_ascii_and_cjk() {
        let mut index = Index::new();
        index.insert(r"D:\rust_code\Rust网络流量处理\说明.md", 10, 1, 0);
        index.rebuild_lookup();
        assert_eq!(search(&index, &parse("rust网络", false)).total, 1);
        assert_eq!(search(&index, &parse("RUST网络流量", false)).total, 1);
        assert_eq!(search(&index, &parse("说明", false)).total, 1);
        assert_eq!(search(&index, &parse("rust网络 不存在", false)).total, 0);
    }

    #[test]
    fn pinyin_first_letter_auto_detect() {
        let mut index = Index::new();
        index.insert(r"D:\项目\报告.docx", 100, 1, 0);      // pinyin: bgdocx / xmbgdocx
        index.insert(r"D:\项目\季度总结.docx", 100, 1, 0); // pinyin: jdzjdocx
        index.insert(r"D:\readme.md", 100, 1, 0);          // pinyin: readmemd
        index.rebuild_lookup();

        // 显式 py: 前缀
        let out = search(&index, &parse("py:bg", false));
        assert_eq!(out.total, 1, "py:bg 应该只命中 报告.docx");
        assert_eq!(out.hits[0].name, "报告.docx");

        // 自动拼音：输入 "jdzj"（纯 ASCII 字母），自动触发拼音匹配
        let out = search(&index, &parse("jdzj", false));
        assert_eq!(out.total, 1, "jdzj 应该命中 季度总结.docx");
        assert_eq!(out.hits[0].name, "季度总结.docx");

        // 拼音子串也能命中
        let out = search(&index, &parse("zj", false));
        assert!(out.total >= 1, "zj 应该能命中 季度总结.docx");
        assert!(out.hits.iter().any(|h| h.name == "季度总结.docx"));
    }

    #[test]
    fn pinyin_and_substr_coexist() {
        let mut index = Index::new();
        // 文件名含 "xm" → substr 命中
        index.insert(r"D:\xm_photo.jpg", 10, 1, 0);
        // 文件名拼音首字母含 "xm"（熊猫 = xm） → 拼音命中
        index.insert(r"D:\熊猫报告.docx", 10, 1, 0);
        index.rebuild_lookup();

        // "xm" 应该同时命中两者
        let out = search(&index, &parse("xm", false));
        assert_eq!(out.total, 2, "xm 应该同时命中文件名含 xm 和拼音含 xm 的");
    }

    #[test]
    fn empty_query_returns_nothing() {
        let out = run("", false);
        assert!(out.hits.is_empty());
        assert_eq!(out.total, 0);
    }

    #[test]
    fn parses_content_terms() {
        let q = parse("content:foo grep:Bar ext:rs", false);
        assert_eq!(q.content, vec!["foo", "bar"]);
        assert!(q.has_content());
        assert!(!q.is_empty());
        assert!(q.terms.is_empty());
        assert_eq!(q.exts, vec!["rs"]);

        // 大小写前缀均可，值统一小写。
        assert_eq!(parse("Content:Rust", false).content, vec!["rust"]);
        // 空值忽略。
        assert!(parse("content:", false).content.is_empty());
    }

    /// 内容搜索端到端：临时文件 + 内存索引。
    #[test]
    fn content_search_matches_file_contents() {
        let dir = std::env::temp_dir().join(format!(
            "fs-query-content-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.txt"), b"meeting agenda\nQ1 target 2024\n").unwrap();
        std::fs::write(dir.join("todo.txt"), b"buy milk\nother stuff\n").unwrap();

        let mut index = Index::new();
        index.insert(&dir.join("notes.txt").to_string_lossy(), 40, 1, 0);
        index.insert(&dir.join("todo.txt").to_string_lossy(), 30, 1, 0);
        index.insert(&dir.join("sub").to_string_lossy(), 0, 1, FLAG_DIR);
        index.rebuild_lookup();

        // 纯内容查询：只有 notes.txt 内容含 2024，目录不参与。
        let out = search(&index, &parse("content:2024", false));
        assert_eq!(out.total, 1);
        assert_eq!(out.hits[0].name, "notes.txt");
        let line = out.hits[0].line.as_ref().unwrap();
        assert_eq!(line.no, 2);
        assert!(line.text.contains("2024"));
        assert!(out.content_scanned >= 2);
        assert!(!out.content_truncated);
        assert!(out.hits.iter().all(|h| !h.is_dir));

        // 名称词 + 内容词组合：todo.txt 内容不命中。
        let out = search(&index, &parse("todo content:2024", false));
        assert_eq!(out.total, 0);

        // AND 语义：两个内容词都命中才通过。
        let out = search(&index, &parse("content:meeting content:agenda", false));
        assert_eq!(out.total, 1);
        let out = search(&index, &parse("content:meeting content:milk", false));
        assert_eq!(out.total, 0);

        // 大小写不敏感：内容里的 "Target" 命中 "target"。
        let out = search(&index, &parse("content:target", false));
        assert_eq!(out.total, 1);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn regex_matching() {
        let mut index = Index::new();
        index.insert(r"D:\docs\report_2024.txt", 10, 1, 0);
        index.insert(r"D:\docs\report.txt", 10, 1, 0);
        index.insert(r"D:\docs\main_2024.rs", 10, 1, 0);
        index.rebuild_lookup();

        let out = search(&index, &parse(r"re:report_\d{4}\.txt", false));
        assert_eq!(out.total, 1);
        assert_eq!(out.hits[0].name, "report_2024.txt");

        // 大小写不敏感；`^docs$` 经路径组件命中（文件名不含 docs）。
        let out = search(&index, &parse(r"re:^docs$", false));
        assert_eq!(out.total, 3);
        let out = search(&index, &parse(r"re:REPORT_\d+", false));
        assert_eq!(out.total, 1);

        // 与其他过滤器组合（AND 语义）。
        let out = search(&index, &parse(r"re:\d{4} ext:rs", false));
        assert_eq!(out.total, 1);
        assert_eq!(out.hits[0].name, "main_2024.rs");

        // 无效正则：词条丢弃并记录错误，查询整体为空。
        let q = parse("re:([bad", false);
        assert!(q.terms.is_empty());
        assert_eq!(q.regex_errors.len(), 1);
        assert!(q.is_empty());
        assert_eq!(search(&index, &q).total, 0);
    }

    #[test]
    fn mtime_parsing() {
        let now = now_unix_secs() as i64;
        let day = 86_400i64;
        let local = |days: i64| (days * 86_400 - util::local_offset_secs()) as u32;

        // 相对单位：`>7d` = 严格晚于 7 天前。
        let (min, max) = parse_mtime(">7d").unwrap();
        assert_eq!(min, Some((now - 7 * day + 1) as u32));
        assert_eq!(max, None);
        // `<=` 含整个命名时段的端点；相对值区间宽度 1 s。
        let (_, max) = parse_mtime("<=12h").unwrap();
        assert_eq!(max, Some((now - 12 * 3600) as u32));
        // 区间含端点。
        let (min, max) = parse_mtime("15d..5d").unwrap();
        assert_eq!(min, Some((now - 15 * day) as u32));
        assert_eq!(max, Some((now - 5 * day) as u32));
        // 月粒度区间包含整个终止月。
        let (min, max) = parse_mtime("2024-01..2024-06").unwrap();
        assert_eq!(min, Some(local(util::days_from_civil(2024, 1, 1))));
        assert_eq!(max, Some(local(util::days_from_civil(2024, 7, 1)) - 1));
        // `=` 整个命名日。
        let (min, max) = parse_mtime("=2024-06-01").unwrap();
        assert_eq!(min, Some(local(util::days_from_civil(2024, 6, 1))));
        assert_eq!(max, Some(local(util::days_from_civil(2024, 6, 2)) - 1));
        // `/` 分隔与年粒度。
        let (min, max) = parse_mtime("2023/03/05..2024").unwrap();
        assert_eq!(min, Some(local(util::days_from_civil(2023, 3, 5))));
        assert_eq!(max, Some(local(util::days_from_civil(2025, 1, 1)) - 1));
        // 非法输入。
        assert!(parse_mtime("abc").is_none());
        assert!(parse_time_point("d").is_none());
        assert!(parse_time_point("2024-13-01").is_none());
        assert!(parse("mtime:garbage", false).min_mtime.is_none());
        assert!(parse("mtime:garbage", false).max_mtime.is_none());
    }

    #[test]
    fn mtime_filtering() {
        let now = now_unix_secs();
        let day = 86_400u32;
        let mut index = Index::new();
        index.insert(r"D:\fresh.txt", 10, now - 2 * day, 0); // 2 天前
        index.insert(r"D:\week.txt", 10, now - 6 * day, 0); // 6 天前
        index.insert(r"D:\old.txt", 10, now - 20 * day, 0); // 20 天前
        index.insert(r"D:\ancient.txt", 10, now - 800 * day, 0); // ~2015
        index.rebuild_lookup();

        let out = search(&index, &parse("mtime:>7d", false));
        assert_eq!(out.total, 2); // fresh + week
        let out = search(&index, &parse("mtime:<7d", false));
        assert_eq!(out.total, 2); // old + ancient
        let out = search(&index, &parse("mtime:25d..3d", false));
        assert_eq!(out.total, 2); // week + old
        let out = search(&index, &parse("mtime:today", false));
        assert_eq!(out.total, 0);
        let out = search(&index, &parse("mtime:>2010-01-01", false));
        assert_eq!(out.total, 4);
        // 与名称词组合。
        let out = search(&index, &parse("fresh mtime:>7d", false));
        assert_eq!(out.total, 1);
        assert_eq!(out.hits[0].name, "fresh.txt");
    }

    #[test]
    fn sort_orders() {
        let mut index = Index::new();
        index.insert(r"D:\bbb.txt", 300, 500, 0);
        index.insert(r"D:\aaa.txt", 100, 900, 0);
        index.insert(r"D:\ccc.txt", 200, 700, 0);
        index.rebuild_lookup();
        fn names(out: &SearchOutcome) -> Vec<&str> {
            out.hits.iter().map(|h| h.name.as_str()).collect()
        }

        // 仅排序（无词条）也能列出全部；name 升序。
        let out = search(&index, &parse("sort:name", false));
        assert_eq!(names(&out), ["aaa.txt", "bbb.txt", "ccc.txt"]);
        // `-` 反向。
        let out = search(&index, &parse("sort:-name", false));
        assert_eq!(names(&out), ["ccc.txt", "bbb.txt", "aaa.txt"]);
        // size/mtime 自然方向：大/新在前。
        let out = search(&index, &parse("sort:size", false));
        assert_eq!(
            out.hits.iter().map(|h| h.size).collect::<Vec<_>>(),
            [300, 200, 100]
        );
        let out = search(&index, &parse("sort:mtime", false));
        assert_eq!(names(&out), ["aaa.txt", "ccc.txt", "bbb.txt"]);
        let out = search(&index, &parse("sort:-size", false));
        assert_eq!(
            out.hits.iter().map(|h| h.size).collect::<Vec<_>>(),
            [100, 200, 300]
        );
        // 与名称词组合：命中集内排序。
        let out = search(&index, &parse("a sort:mtime", false));
        assert_eq!(names(&out), ["aaa.txt"]);
        // Top-N 截断取全局前 N。
        let mut q = parse("sort:size", false);
        q.limit = 2;
        let out = search(&index, &q);
        assert_eq!(
            out.hits.iter().map(|h| h.size).collect::<Vec<_>>(),
            [300, 200]
        );
        // 非法 sort 值忽略：解析层保持默认；带词条时退回相关度排序。
        assert_eq!(parse("sort:bogus", false).sort, SortSpec::default());
        let out = search(&index, &parse("a sort:bogus", false));
        assert_eq!(names(&out), ["aaa.txt"]);
    }

    fn ranges(text: &str, raw: &str, fuzzy: bool) -> Vec<std::ops::Range<usize>> {
        highlight_ranges(text, &parse(raw, fuzzy))
    }

    #[test]
    fn highlight_substr_all_occurrences_and_terms() {
        // 多次出现全部命中；区间按字节偏移。
        assert_eq!(ranges("a-report-a", "report", false), vec![2..8]);
        assert_eq!(
            ranges("rep-report-rep", "rep", false),
            vec![0..3, 4..7, 11..14]
        );
        // 多词条：每个词都高亮，输出有序。
        assert_eq!(ranges("foo-bar", "bar foo", false), vec![0..3, 4..7]);
        // 大小写不敏感：偏移对原文本有效。
        assert_eq!(ranges("Report.pdf", "report", false), vec![0..6]);
        // 无命中：空。
        assert!(ranges("hello.txt", "world", false).is_empty());
        // 无词条（纯过滤查询）：空。
        assert!(ranges("hello.txt", "ext:txt", false).is_empty());
    }

    #[test]
    fn highlight_regex_matches() {
        // `re:` 大小写不敏感正则，全部匹配。
        assert_eq!(ranges("Report2024.docx", "re:202\\d", false), vec![6..10]);
        assert_eq!(ranges("abc12def34", r"re:\d+", false), vec![3..5, 8..10]);
        // 正则与子串词条并存。
        assert_eq!(
            ranges("x_abc_123", "abc re:1(2|3)", false),
            vec![2..5, 6..8]
        );
    }

    #[test]
    fn highlight_fuzzy_positions() {
        // 非模糊查询时 fuzzy 通道不参与。
        assert!(ranges("report.txt", "rpt", false).is_empty());
        // 模糊查询：子序列字符高亮（r@0 p@2 t@5）。
        assert_eq!(ranges("report.txt", "rpt", true), vec![0..1, 2..3, 5..6]);
        // 连续子串时优先整体高亮，而不是散点。
        assert_eq!(ranges("report.txt", "port", true), vec![2..6]);
        // 中文模糊：字符级偏移落在多字节字符边界上（季@0..3 总@6..9）。
        assert_eq!(
            ranges("季度总结.docx", "季总", true),
            vec![0..3, 6..9]
        );
        // 模糊词在名称中不存在（只经路径命中）：不高亮。
        assert!(ranges("main.rs", "xyz", true).is_empty());
    }

    #[test]
    fn highlight_merges_overlaps() {
        // 相邻/重叠区间合并：regex `a|abc` 与 substr 交叉。
        assert_eq!(ranges("abcab", "ab re:a|abc", false), vec![0..2, 3..5]);
    }

    #[test]
    fn highlight_glob_and_pinyin_skipped() {
        // glob 没有字面映射，不高亮；py: 在 highlight_ranges（字面映射通道）
        // 中仍跳过——拼音高亮由 search 时算好的 Hit::py_ranges 补上，见下。
        assert!(ranges("main.rs", "*.rs", false).is_empty());
        assert!(ranges("项目计划.txt", "py:xmjh", false).is_empty());
    }

    #[test]
    fn pinyin_highlight_maps_back_to_name() {
        let mut index = Index::new();
        index.insert(r"D:\项目\季度总结.docx", 100, 1, 0); // pinyin: jdzjdocx
        index.insert(r"D:\项目\报告.docx", 100, 1, 0); // pinyin: bgdocx
        // py: 显式拼音命中 → 映射回「季度总结」四字（0..12）。
        let q = parse("py:jdzj", false);
        let out = search(&index, &q);
        assert_eq!(out.hits.len(), 1);
        assert_eq!(out.hits[0].py_ranges, vec![0..12]);
        // 自动拼音通道（纯 ASCII 短词）同样映射。
        let q = parse("jdzj", false);
        let out = search(&index, &q);
        let hit = out
            .hits
            .iter()
            .find(|h| h.name == "季度总结.docx")
            .expect("拼音词应命中");
        assert_eq!(hit.py_ranges, vec![0..12]);
        // 非 ASCII 的 substr 词不走自动拼音通道，py 区间为空。
        let q = parse("报告", false);
        let out = search(&index, &q);
        assert!(out.hits.iter().all(|h| h.py_ranges.is_empty()));
        // ASCII 词同时是拼音串子串（docx ⊂ jdzjdocx）→ 自动通道命中并映射
        // 回 docx 文本本身（与字面命中位置一致）。
        let q = parse("docx", false);
        let out = search(&index, &q);
        let hit = out
            .hits
            .iter()
            .find(|h| h.name == "季度总结.docx")
            .expect("docx 应命中");
        assert_eq!(hit.py_ranges, vec![13..17]);
    }

    #[test]
    fn path_ranges_in_prefix_and_terms() {
        // in: 目录前缀（lower 折叠保持字节对齐）+ 普通词条在父目录中的命中。
        let q = parse(r#"in:"D:\My Work" report"#, false);
        let ranges = path_ranges(r"D:\My Work\reports\weekly", &q);
        assert_eq!(ranges, vec![0..10, 11..17]);
        // 无 in: 时只有词条命中。
        let q = parse("weekly", false);
        assert_eq!(path_ranges(r"D:\My Work\reports\weekly", &q), vec![19..25]);
        // 父目录不在 under 之下（path_ranges 不做过滤，仅无前缀命中）。
        let q = parse(r#"in:"D:\Other""#, false);
        assert!(path_ranges(r"D:\My Work\reports", &q).is_empty());
    }

    #[test]
    fn content_ranges_words() {
        let words = vec!["hello".to_string(), "世界".to_string()];
        // 多词多出现，合并排序；偏移对原文有效（中文 3 字节）。
        assert_eq!(
            content_ranges("say hello, 世界! hello 世界", &words),
            vec![4..9, 11..17, 19..24, 25..31]
        );
        // 空词表：空。
        assert!(content_ranges("anything", &[]).is_empty());
        // 大小写不敏感。
        assert_eq!(
            content_ranges("Hello HELLO", &["hello".to_string()]),
            vec![0..5, 6..11]
        );
    }

    #[test]
    fn split_tokens_quote_aware() {
        assert_eq!(split_tokens("a b  c"), vec!["a", "b", "c"]);
        // 引号内空白不切分。
        assert_eq!(
            split_tokens(r#"in:"D:\My Files" report"#),
            vec![r#"in:"D:\My Files""#, "report"]
        );
        // 引号不配对：剩余整体一个词。
        assert_eq!(split_tokens(r#"content:"multi word"#), vec![r#"content:"multi word"#]);
        // 前缀后接引号路径，剥引号后完整。
        let q = parse(r#"in:"D:\My Files" ext:pdf"#, false);
        assert_eq!(q.unders, vec![r#"d:\my files"#]);
        assert_eq!(q.exts, vec!["pdf"]);
        // 带引号多词短语（此前 README 标注不支持）。
        let q = parse(r#"content:"hello world""#, false);
        assert_eq!(q.content, vec!["hello world"]);
        // 空引号词被丢弃。
        let q = parse(r#"abc "" def"#, false);
        assert_eq!(q.terms.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(), ["abc", "def"]);
    }
}
