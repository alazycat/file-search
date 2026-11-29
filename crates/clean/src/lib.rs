//! Disk cleanup analysis: known junk locations, large files, per-software usage.
//!
//! Everything in this module is **read-only**: it measures and reports, it never
//! deletes anything. Deletion is a separate, opt-in step so that a measurement
//! bug can never destroy user data.

pub mod analyze;
pub mod apps;
pub mod cli;
pub mod delete;
pub mod junk;
pub mod measure;
pub mod report;

use std::path::PathBuf;

use serde::Serialize;

pub use analyze::{DirUsage, LargeFile};
pub use apps::AppUsage;
pub use junk::{JunkHit, JunkRule};

/// How safe it is to remove something.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Safety {
    /// Regenerated automatically, or already-deleted content (temp files, caches).
    Safe,
    /// Re-downloadable or re-creatable, but costs time/bandwidth (dev caches, thumbnails).
    Review,
    /// Contains user data or is needed by the OS (chat history, hiberfil, pagefile).
    Risky,
}

impl Safety {
    pub fn label(self) -> &'static str {
        match self {
            Safety::Safe => "可安全清理",
            Safety::Review => "需确认",
            Safety::Risky => "谨慎操作",
        }
    }
}

/// Coarse grouping used by the UI to build sections.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Temp,
    Browser,
    Update,
    DevCache,
    Store,
    AppCache,
    Dump,
    System,
    Recycle,
}

impl Category {
    pub fn label(self) -> &'static str {
        match self {
            Category::Temp => "临时文件",
            Category::Browser => "浏览器缓存",
            Category::Update => "系统更新",
            Category::DevCache => "开发工具缓存",
            Category::Store => "应用商店",
            Category::AppCache => "应用缓存",
            Category::Dump => "日志与转储",
            Category::System => "系统文件",
            Category::Recycle => "回收站",
        }
    }
}

/// Options for one analysis run.
#[derive(Clone, Debug)]
pub struct ScanOptions {
    /// Volumes to analyse, e.g. `C:\`.
    pub roots: Vec<PathBuf>,
    /// Minimum size of a file to show up in the "large files" list.
    pub min_large: u64,
    /// How many rows per section.
    pub top: usize,
    /// Directory aggregation depth (1 = `C:\Windows`, 2 = `C:\Users\jin`).
    pub depth: usize,
    /// Skip walking known junk locations (index-only analysis).
    pub skip_junk: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            min_large: 500 * 1024 * 1024,
            top: 20,
            depth: 2,
            skip_junk: false,
        }
    }
}

/// Full result of one analysis run, serialisable to JSON for the GUI/scripts.
#[derive(Clone, Default, Serialize)]
pub struct CleanReport {
    /// Display name of the analysed volume, e.g. `C:`.
    pub volume: String,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub junk: Vec<JunkHit>,
    pub large_files: Vec<LargeFile>,
    pub top_dirs: Vec<DirUsage>,
    pub apps: Vec<AppUsage>,
    pub data_dirs: Vec<DirUsage>,
    /// How the index was produced (`MFT`, `目录遍历`, `未建立`).
    pub index_note: String,
    pub index_entries: usize,
    pub elapsed_ms: u64,
}

impl CleanReport {
    /// Total size of junk hits at or below the given safety level.
    pub fn junk_bytes(&self, max: Safety) -> u64 {
        self.junk
            .iter()
            .filter(|h| h.safety <= max)
            .map(|h| h.bytes)
            .sum()
    }

    /// Junk that can be removed without thinking (temp files, update cache, ...).
    pub fn reclaimable(&self) -> u64 {
        self.junk_bytes(Safety::Safe)
    }
}

/// Run the whole analysis. `index` may be empty (junk-only mode).
pub fn scan(index: &fs_core::index::Index, opts: &ScanOptions) -> CleanReport {
    let started = std::time::Instant::now();
    let mut report = CleanReport {
        index_entries: index.len(),
        ..CleanReport::default()
    };
    if let Some(root) = opts.roots.first() {
        let (total, free) = analyze::volume_space(root);
        report.total_bytes = total;
        report.free_bytes = free;
        report.volume = analyze::volume_name(root);
    }
    if !opts.skip_junk {
        report.junk = junk::scan(&opts.roots);
    }
    report.large_files = analyze::large_files(index, opts.min_large, opts.top);
    report.top_dirs = analyze::top_dirs(index, opts.depth, opts.top);
    report.data_dirs = analyze::data_dirs(index, opts.top);
    report.apps = apps::installed(index, opts.top);
    report.elapsed_ms = started.elapsed().as_millis() as u64;
    report
}
