//! Rendering a [`CleanReport`] as text (CLI) or JSON (GUI/scripts).

use crate::util::{human_duration, human_size, thousands};

use super::{CleanReport, Safety};

/// All rows with a positive size, largest first.
fn visible(report: &CleanReport, safety: Safety) -> Vec<&super::JunkHit> {
    let mut rows: Vec<&super::JunkHit> = report
        .junk
        .iter()
        .filter(|hit| hit.safety == safety && hit.bytes > 0)
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row.bytes));
    rows
}

pub fn text(report: &CleanReport) -> String {
    let mut out = String::new();
    let used = report.total_bytes.saturating_sub(report.free_bytes);
    if report.total_bytes > 0 {
        out.push_str(&format!(
            "磁盘清理分析 · {}   已用 {} / {}（剩余 {}）\n",
            report.volume,
            human_size(used),
            human_size(report.total_bytes),
            human_size(report.free_bytes)
        ));
    } else {
        out.push_str("磁盘清理分析\n");
    }
    if report.index_entries > 0 {
        out.push_str(&format!(
            "索引: {} 项（{}）  分析耗时 {}\n",
            thousands(report.index_entries),
            report.index_note,
            human_duration(std::time::Duration::from_millis(report.elapsed_ms))
        ));
    }

    for safety in [Safety::Safe, Safety::Review, Safety::Risky] {
        let rows = visible(report, safety);
        let total = report.junk_bytes(safety);
        out.push_str(&format!(
            "\n== {} · {} ==\n",
            safety.label(),
            human_size(total)
        ));
        if rows.is_empty() {
            out.push_str("  （无）\n");
        }
        for hit in rows {
            let more = if hit.paths.len() > 1 {
                format!("（{} 处）", hit.paths.len())
            } else {
                String::new()
            };
            let path = hit.paths.first().cloned().unwrap_or_default();
            out.push_str(&format!(
                "  {:>9}  {:>10} 个文件  {:<20} {}{}\n",
                human_size(hit.bytes),
                thousands(hit.files as usize),
                hit.name,
                path,
                more
            ));
            if !hit.note.is_empty() {
                out.push_str(&format!("              └ {}\n", hit.note));
            }
        }
    }

    let denied: Vec<&super::JunkHit> = report.junk.iter().filter(|hit| hit.needs_admin()).collect();
    if !denied.is_empty() {
        out.push_str("\n以下位置因权限不足未能统计（用管理员终端重新运行可见大小）：\n");
        for hit in denied {
            out.push_str(&format!(
                "  {:<20} {}\n",
                hit.name,
                hit.paths.first().cloned().unwrap_or_default()
            ));
        }
    }

    let reclaimable = report.reclaimable();
    let review = report.junk_bytes(Safety::Review);
    let risky = report.junk_bytes(Safety::Risky);
    out.push_str(&format!(
        "\n合计：可安全清理 {} ｜ 需确认 {} ｜ 谨慎 {}（共 {}）\n",
        human_size(reclaimable),
        human_size(review),
        human_size(risky),
        human_size(reclaimable + review + risky)
    ));

    if !report.large_files.is_empty() {
        out.push_str("\n== 大文件 ==\n");
        for file in &report.large_files {
            out.push_str(&format!(
                "  {:>9}  {:<16} {}\n",
                human_size(file.bytes),
                crate::util::format_unix_time(file.mtime),
                file.path
            ));
        }
    }

    if !report.top_dirs.is_empty() {
        out.push_str(&format!("\n== 目录占用 Top {} ==\n", report.top_dirs.len()));
        for dir in &report.top_dirs {
            out.push_str(&format!(
                "  {:>9}  {:>10} 个文件  {}\n",
                human_size(dir.bytes),
                thousands(dir.files as usize),
                dir.path
            ));
        }
    }

    if !report.apps.is_empty() {
        out.push_str(&format!(
            "\n== 软件占用 Top {}（安装 + 数据）==\n",
            report.apps.len()
        ));
        for app in &report.apps {
            let estimate = if app.size_is_estimate() { "≈" } else { "" };
            let version = if app.version.is_empty() {
                String::new()
            } else {
                format!(" {}", app.version)
            };
            out.push_str(&format!(
                "  {:>9}  安装 {:>8}{}  数据 {:>8}  {}{}  {}\n",
                human_size(app.total_bytes()),
                human_size(app.effective_bytes()),
                estimate,
                human_size(app.data_bytes),
                app.name,
                version,
                app.location
            ));
            if !app.data_paths.is_empty() {
                out.push_str(&format!(
                    "              └ 数据: {}\n",
                    app.data_paths.join(" ｜ ")
                ));
            }
        }
    }

    if !report.data_dirs.is_empty() {
        out.push_str(&format!(
            "\n== 用户数据目录 Top {} ==\n",
            report.data_dirs.len()
        ));
        for dir in &report.data_dirs {
            out.push_str(&format!(
                "  {:>9}  {:>10} 个文件  {}\n",
                human_size(dir.bytes),
                thousands(dir.files as usize),
                dir.path
            ));
        }
    }

    out.push_str("\n本命令只做统计，不会删除任何文件。\n");
    out
}

pub fn json(report: &CleanReport) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}
