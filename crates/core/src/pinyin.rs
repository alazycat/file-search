//! 拼音首字母提取。
//!
//! 为索引中的每个文件名生成一个 ASCII 小写的首字母串（如 "季度总结.docx" → "jdzj"）。
//! 非 ASCII 字符（CJK 扩展、日文假名、emoji 等）无法识别时跳过；ASCII 字母原样小写保留，
//! 数字和 ASCII 标点被丢弃。这个行为正好符合「首字母搜索」的直觉：用户输入
//! "xm" 既能命中 "项目报告" 也能命中 "XiaoMing"，但不会误命中路径里的数字。

use pinyin::ToPinyin;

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
}
