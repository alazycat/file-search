//! Opt-in deletion for measured cleanup items.
//!
//! Two guard rails keep this boring and safe:
//!
//! 1. [`plan`] only accepts [`Safety::Safe`] items (plus [`Safety::Review`] when
//!    the caller explicitly asks) and refuses any path that is a drive root, a
//!    user library, an OS directory or otherwise protected.
//! 2. [`execute`] deletes the *contents* of a rule directory, never the rule
//!    root itself, skips reparse points, and reports every file it could not
//!    remove instead of aborting the whole run.
//!
//! The default mode is [`DeleteMode::Recycle`]: files go to the recycle bin, so
//! a wrong selection is recoverable. `Permanent` is opt-in.

use std::path::{Path, PathBuf};

use super::measure::{self, DirSize};
use super::{JunkHit, Safety};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteMode {
    /// Move to the recycle bin (`SHFileOperationW` + `FOF_ALLOWUNDO`).
    Recycle,
    /// `remove_file`, irreversible.
    Permanent,
}

#[derive(Clone, Debug)]
pub struct DeleteItem {
    pub id: String,
    pub name: String,
    pub safety: Safety,
    pub paths: Vec<String>,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub struct DeletePlan {
    pub items: Vec<DeleteItem>,
    pub bytes: u64,
    /// Items that were skipped and why (risky, protected, needs admin, ...).
    pub skipped: Vec<String>,
}

impl DeletePlan {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

#[derive(Clone, Debug, Default)]
pub struct DeleteOutcome {
    pub files: u64,
    pub bytes: u64,
    pub dirs: u64,
    pub errors: u64,
    pub failures: Vec<String>,
    pub recycle_bin_emptied: bool,
}

impl DeleteOutcome {
    fn fail(&mut self, path: &Path, err: impl std::fmt::Display) {
        self.errors += 1;
        if self.failures.len() < 12 {
            self.failures.push(format!("{}: {err}", path.display()));
        }
    }
}

/// Paths that must never be deleted, even if a rule points at them.
fn protected_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for var in [
        "SystemDrive",
        "SystemRoot",
        "WINDIR",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "PROGRAMDATA",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
    ] {
        if let Ok(value) = std::env::var(var) {
            roots.push(PathBuf::from(value));
        }
    }
    if let Ok(home) = std::env::var("USERPROFILE") {
        for name in [
            "Desktop",
            "Documents",
            "Downloads",
            "Pictures",
            "Videos",
            "Music",
            "OneDrive",
            "WeChat Files",
        ] {
            roots.push(PathBuf::from(&home).join(name));
        }
    }
    roots
}

/// `Some(reason)` when the path itself is protected (exact match, not a child).
fn protection(path: &str) -> Option<&'static str> {
    let trimmed = path.trim_end_matches('\\');
    for root in protected_roots() {
        let root = root.to_string_lossy();
        let root = root.trim_end_matches('\\');
        if trimmed.eq_ignore_ascii_case(root) {
            return Some("受保护的系统/用户目录");
        }
    }
    // A bare drive root like `C:` or `C:\` is never deletable.
    if trimmed.len() <= 2 && trimmed.ends_with(':') {
        return Some("磁盘根目录");
    }
    None
}

/// Build a deletion plan from scan hits.
pub fn plan(hits: &[JunkHit], include_review: bool, only: Option<&[String]>) -> DeletePlan {
    let mut plan = DeletePlan::default();
    for hit in hits {
        let selected = only.is_none_or(|ids| ids.iter().any(|id| id == &hit.id));
        if !selected {
            continue;
        }
        if hit.id == "recycle_bin"
            && only.is_none_or(|ids| !ids.iter().any(|id| id == "recycle_bin"))
        {
            plan.skipped
                .push("回收站：请用 --only recycle_bin 单独清空".to_string());
            continue;
        }
        if hit.safety == Safety::Risky {
            plan.skipped
                .push(format!("{}：谨慎项，不自动清理", hit.name));
            continue;
        }
        if hit.safety == Safety::Review && !include_review {
            plan.skipped.push(format!(
                "{}：需确认项（加 --include-review 才清理）",
                hit.name
            ));
            continue;
        }
        if hit.needs_admin() {
            plan.skipped
                .push(format!("{}：权限不足，无法统计/清理", hit.name));
            continue;
        }
        let mut paths = Vec::new();
        for path in &hit.paths {
            match protection(path) {
                Some(reason) => plan
                    .skipped
                    .push(format!("{}：{}（{}）", hit.name, reason, path)),
                None => paths.push(path.clone()),
            }
        }
        if paths.is_empty() {
            continue;
        }
        plan.bytes += hit.bytes;
        plan.items.push(DeleteItem {
            id: hit.id.clone(),
            name: hit.name.clone(),
            safety: hit.safety,
            paths,
            bytes: hit.bytes,
        });
    }
    plan
}

/// Execute a plan. Never deletes a planned root itself, only its contents.
pub fn execute(plan: &DeletePlan, mode: DeleteMode) -> DeleteOutcome {
    let mut out = DeleteOutcome::default();
    for item in &plan.items {
        if item.id == "recycle_bin" {
            if empty_recycle_bin() {
                out.recycle_bin_emptied = true;
                out.bytes += item.bytes;
            } else {
                out.errors += 1;
                out.failures.push("清空回收站失败".to_string());
            }
            continue;
        }
        for path in &item.paths {
            if protection(path).is_some() {
                out.failures.push(format!("拒绝删除受保护路径: {path}"));
                out.errors += 1;
                continue;
            }
            match mode {
                DeleteMode::Permanent => delete_contents(Path::new(path), &mut out, 0),
                DeleteMode::Recycle => recycle(Path::new(path), &mut out),
            }
        }
    }
    out
}

fn delete_contents(path: &Path, out: &mut DeleteOutcome, depth: usize) {
    if depth > 64 {
        out.fail(Path::new(path), "目录层级过深");
        return;
    }
    let Ok(md) = std::fs::symlink_metadata(path) else {
        return;
    };
    if md.file_type().is_symlink() {
        // Never follow junctions: they may point outside the rule directory.
        return;
    }
    if md.is_file() {
        remove_file(path, md.len(), out);
        return;
    }
    let Ok(rd) = std::fs::read_dir(path) else {
        out.fail(path, "无法读取目录");
        return;
    };
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let child = entry.path();
        if ft.is_dir() {
            delete_contents(&child, out, depth + 1);
            if std::fs::remove_dir(&child).is_ok() {
                out.dirs += 1;
            }
        } else if !ft.is_symlink() {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            remove_file(&child, size, out);
        }
    }
}

fn remove_file(path: &Path, size: u64, out: &mut DeleteOutcome) {
    match std::fs::remove_file(path) {
        Ok(()) => {
            out.files += 1;
            out.bytes += size;
        }
        Err(err) => out.fail(path, err),
    }
}

/// Move a rule path to the recycle bin (batched, top-level entries only).
fn recycle(path: &Path, out: &mut DeleteOutcome) {
    let Ok(md) = std::fs::symlink_metadata(path) else {
        return;
    };
    if md.file_type().is_symlink() {
        return;
    }
    let mut targets: Vec<PathBuf> = Vec::new();
    if md.is_file() {
        targets.push(path.to_path_buf());
    } else {
        match std::fs::read_dir(path) {
            Ok(rd) => {
                for entry in rd.flatten() {
                    if entry.file_type().is_ok_and(|ft| ft.is_symlink()) {
                        continue;
                    }
                    targets.push(entry.path());
                }
            }
            Err(err) => {
                out.fail(path, err);
                return;
            }
        }
    }
    for chunk in targets.chunks(256) {
        let before = chunk.iter().map(|p| measure::path_size(p)).fold(
            DirSize::default(),
            |mut acc, size| {
                acc.merge(size);
                acc
            },
        );
        let ok = recycle_batch(chunk);
        if !ok {
            out.errors += 1;
            out.failures
                .push(format!("回收站操作失败: {}", chunk[0].display()));
            continue;
        }
        let after = chunk.iter().map(|p| measure::path_size(p)).fold(
            DirSize::default(),
            |mut acc, size| {
                acc.merge(size);
                acc
            },
        );
        out.files += before.files.saturating_sub(after.files);
        out.dirs += before.dirs.saturating_sub(after.dirs);
        out.bytes += before.bytes.saturating_sub(after.bytes);
    }
}

#[cfg(windows)]
fn recycle_batch(paths: &[PathBuf]) -> bool {
    use windows_sys::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, SHFILEOPSTRUCTW,
        SHFileOperationW,
    };
    let mut list: Vec<u16> = Vec::new();
    for path in paths {
        list.extend(path.to_string_lossy().encode_utf16());
        list.push(0);
    }
    list.push(0);
    let mut op: SHFILEOPSTRUCTW = unsafe { std::mem::zeroed() };
    op.wFunc = FO_DELETE;
    op.pFrom = list.as_ptr();
    op.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16;
    let rc = unsafe { SHFileOperationW(&mut op) };
    rc == 0 && op.fAnyOperationsAborted == 0
}

#[cfg(not(windows))]
fn recycle_batch(_paths: &[PathBuf]) -> bool {
    false
}

#[cfg(windows)]
fn empty_recycle_bin() -> bool {
    use windows_sys::Win32::UI::Shell::{
        SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI, SHERB_NOSOUND, SHEmptyRecycleBinW,
    };
    let flags = SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND;
    let hr = unsafe { SHEmptyRecycleBinW(std::ptr::null_mut(), std::ptr::null(), flags) };
    hr >= 0
}

#[cfg(not(windows))]
fn empty_recycle_bin() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clean::Category;

    fn hit(id: &str, safety: Safety, paths: Vec<String>, bytes: u64) -> JunkHit {
        JunkHit {
            id: id.to_string(),
            name: id.to_string(),
            category: Category::Temp,
            safety,
            bytes,
            files: 1,
            errors: 0,
            paths,
            note: String::new(),
        }
    }

    #[test]
    fn risky_items_are_never_planned() {
        let hits = vec![hit(
            "wechat",
            Safety::Risky,
            vec![r"C:\Users\jin\Documents\WeChat Files".to_string()],
            1024,
        )];
        let plan = plan(&hits, true, None);
        assert!(plan.is_empty());
        assert_eq!(plan.skipped.len(), 1);
    }

    #[test]
    fn review_items_need_the_flag() {
        let hits = vec![hit(
            "cargo",
            Safety::Review,
            vec![r"C:\Users\jin\.cargo\registry\cache".to_string()],
            2048,
        )];
        assert!(plan(&hits, false, None).is_empty());
        assert_eq!(plan(&hits, true, None).items.len(), 1);
    }

    #[test]
    fn protected_roots_are_refused() {
        assert!(protection(r"C:\").is_some());
        assert!(protection(r"C:").is_some());
        let home = std::env::var("USERPROFILE").unwrap();
        assert!(protection(&home).is_some());
        assert!(protection(&format!(r"{home}\Documents")).is_some());
        assert!(protection(r"C:\Users\jin\AppData\Local\Temp").is_none());
    }

    /// Manual check of the shell recycle path (moves a tiny temp file to the
    /// recycle bin): `cargo test -- --ignored recycle_roundtrip`.
    #[test]
    #[ignore]
    fn recycle_roundtrip() {
        let dir = std::env::temp_dir().join(format!("fs-recycle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("recycle-me.txt");
        std::fs::write(&file, b"tiny").unwrap();
        let item = DeleteItem {
            id: "t".to_string(),
            name: "t".to_string(),
            safety: Safety::Safe,
            paths: vec![dir.to_string_lossy().into_owned()],
            bytes: 4,
        };
        let plan = DeletePlan {
            items: vec![item],
            bytes: 4,
            skipped: Vec::new(),
        };
        let outcome = execute(&plan, DeleteMode::Recycle);
        assert_eq!(outcome.bytes, 4, "failures: {:?}", outcome.failures);
        assert!(!file.exists());
        assert!(dir.is_dir());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn permanent_delete_removes_contents_but_keeps_root() {
        let root = std::env::temp_dir().join(format!("fs-del-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.tmp"), vec![0u8; 10]).unwrap();
        std::fs::write(root.join("sub/b.tmp"), vec![0u8; 20]).unwrap();

        let item = DeleteItem {
            id: "t".to_string(),
            name: "t".to_string(),
            safety: Safety::Safe,
            paths: vec![root.to_string_lossy().into_owned()],
            bytes: 30,
        };
        let plan = DeletePlan {
            items: vec![item],
            bytes: 30,
            skipped: Vec::new(),
        };
        let outcome = execute(&plan, DeleteMode::Permanent);
        assert_eq!(outcome.files, 2);
        assert_eq!(outcome.bytes, 30);
        assert!(root.is_dir(), "rule root must survive");
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
