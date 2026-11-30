//! 拼音首字母提取。
//!
//! 为索引中的每个文件名生成一个 ASCII 小写的首字母串（如 "季度总结.docx" → "jdzj"）。
//! 非 ASCII 字符（CJK 扩展、日文假名、emoji 等）无法识别时跳过；ASCII 字母原样小写保留，
//! 数字和 ASCII 标点被丢弃。这个行为正好符合「首字母搜索」的直觉：用户输入
//! "xm" 既能命中 "项目报告" 也能命中 "XiaoMing"，但不会误命中路径里的数字。

use pinyin::ToPinyin;

/// 一个字符在 `gen_initials` 输出中的贡献长度（字节）。
///
/// 与 `gen_initials` 保持一致：ASCII 字母产出 1 字节（小写）、可识别拼音的
/// 字符产出 1 字节（首字母）、其余（数字/标点/emoji/无法识别字符）产出 0。
fn contribution_len(c: char) -> usize {
    if c.is_ascii_alphabetic() {
        return 1;
    }
    if c.to_pinyin().is_some() {
        return 1;
    }
    0
}

/// 把首字母串 `[start, end)` 的字节区间映射回原文件名的字节区间列表。
///
/// 首字母串是逐字符压缩的（每字符最多产出 1 字节），因此可以按同样的规则
/// 重放原名，把覆盖 needle 的那些字符的字节区间找回来。输出已按字节序合并
/// 相邻区间，保证落在 char 边界上；needle 完全落在丢弃字符区时返回空。
pub fn map_range_to_name(name: &str, start: usize, end: usize) -> Vec<std::ops::Range<usize>> {
    let mut out: Vec<std::ops::Range<usize>> = Vec::new();
    let mut cursor = 0usize;
    for (bi, c) in name.char_indices() {
        if contribution_len(c) == 0 {
            continue;
        }
        if cursor >= start && cursor < end {
            let range_end = bi + c.len_utf8();
            match out.last_mut() {
                Some(last) if last.end == bi => last.end = range_end,
                _ => out.push(bi..range_end),
            }
        }
        cursor += 1;
    }
    out
}

/// 为一个文件名字符串生成拼音首字母。
///
/// 例：
/// ```text
/// gen_initials("季度总结.docx") == "jdzj"
/// gen_initials("report_2024.docx") == "report"
/// gen_initials("README.md") == "readme"
/// gen_initials("说明") == "sm"
/// ```
pub fn gen_initials(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphabetic() {
            out.push(c.to_ascii_lowercase());
        } else if let Some(py) = c.to_pinyin() {
            // `.plain()` 返回无声调拼音（feature = plain）。
            let first = py.plain();
            if let Some(ch) = first.chars().next() {
                out.push(ch.to_ascii_lowercase());
            }
        }
        // 其他字符（数字、标点、emoji、假名等）直接丢弃。
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chinese_names() {
        assert_eq!(gen_initials("季度总结.docx"), "jdzjdocx");
        assert_eq!(gen_initials("项目报告"), "xmbg");
        assert_eq!(gen_initials("再见.docx"), "zjdocx");
    }

    #[test]
    fn ascii_names_pass_through() {
        assert_eq!(gen_initials("report.docx"), "reportdocx");
        assert_eq!(gen_initials("README.md"), "readmemd");
        assert_eq!(gen_initials("foo-bar.txt"), "foobartxt"); // `-` 丢弃，字母保留
    }

    #[test]
    fn mixed_cjk_and_ascii() {
        assert_eq!(gen_initials("Rust网络流量.md"), "rustwlllmd");
        assert_eq!(gen_initials("说明README.txt"), "smreadmetxt");
    }

    #[test]
    fn empty_or_non_chinese() {
        assert_eq!(gen_initials(""), "");
        assert_eq!(gen_initials("12345"), "");
        assert_eq!(gen_initials("..."), "");
    }

    #[test]
    fn map_range_back_to_name() {
        use super::map_range_to_name as map;
        // "季度总结.docx" → "jdzjdocx"：jdzj(0..4) ↔ 季度总结(0..12)。
        assert_eq!(map("季度总结.docx", 0, 4), vec![0..12]);
        // 季(0..3) 单字符映射。
        assert_eq!(map("季度总结.docx", 0, 1), vec![0..3]);
        // docx 是 ASCII 原样：jdzj(0..4) + .(12) 丢弃，docx = 13..17。
        assert_eq!(map("季度总结.docx", 4, 8), vec![13..17]);
        // 混合串："Rust网络流量.md" → "rustwlllmd"；网(4..7)、络(7..10)、流(10..13)、量(13..16)。
        assert_eq!(map("Rust网络流量.md", 4, 8), vec![4..16]);
        // 非连续字符（中间隔丢弃字符）产出多段：gen_initials("foo-bar.txt") = "foobartxt"，
        // bar 对应 fo[3..6] = o-b-a？注意 `-` 丢弃：foo(0..3) bar(4..7)。
        assert_eq!(map("foo-bar.txt", 3, 6), vec![4..7]);
        // needle 全落在丢弃字符区（数字/标点）→ 空。
        assert_eq!(map("v2版", 0, 0), Vec::<std::ops::Range<usize>>::new());
        // "v2版" → "vb"：v(0..1)、版(2..5)。
        assert_eq!(map("v2版", 1, 2), vec![2..5]);
    }
}
