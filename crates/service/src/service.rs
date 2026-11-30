//! Live index orchestration: startup cache load, background full scan,
//! file-watcher updates and search access for the UI/CLI.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::{Mutex, RwLock};

use fs_core::fast;
use fs_core::index::{self, Index, IndexSource};
use fs_core::query::{self, SearchOutcome, SearchQuery};
use fs_core::store::{self, Config};
use crate::watch;

/// UI repaint callback. The orchestration layer must not depend on any GUI
/// framework; the GUI passes `Arc::new(|| ctx.request_repaint())`.
pub type RepaintFn = Option<Arc<dyn Fn() + Send + Sync>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Loading,
    Scanning,
    Ready,
    Error,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub phase: Phase,
    pub scanned: usize,
    pub elapsed: Duration,
    /// Last human-readable update (e.g. "从缓存加载 1,204,331 项").
    pub message: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct IndexStats {
    pub entries: usize,
    pub dirs: usize,
    pub memory_bytes: usize,
    pub build_time: Duration,
    pub built_at: Option<SystemTime>,
    pub from_cache: bool,
    pub watching: bool,
    pub update_batches: u64,
    /// Where the current index came from.
    pub source: IndexSource,
    /// True when the loaded cache was confirmed fresh by the USN journal.
    pub journal_fresh: bool,
}

pub struct IndexStore {
    index: RwLock<Index>,
    /// Incremented whenever the index contents change; the UI re-runs its query.
    pub generation: AtomicU64,
    pub status: RwLock<Status>,
    pub stats: RwLock<IndexStats>,
    pub config: RwLock<Config>,
    watchers: Mutex<Vec<notify::RecommendedWatcher>>,
    busy: AtomicBool,
    /// content: 查询结果缓存（B 方案）：键 `(raw|fuzzy)` + 索引代数，
    /// MRU 头部插入、容量 8 条；结果过大不缓存。
    query_cache: Mutex<Vec<QueryCacheEntry>>,
}

/// 内容搜索查询结果缓存条目。
#[derive(Clone)]
struct QueryCacheEntry {
    key: String,
    /// 缓存写入时的索引代数；当前代数不同即失效。
    edition: u64,
    outcome: SearchOutcome,
}

/// 查询结果缓存容量（条）。
const QUERY_CACHE_MAX: usize = 8;
/// 结果命中数超过该值不缓存（clone 成本与内存收益失衡）。
const QUERY_CACHE_MAX_HITS: usize = 1000;

impl IndexStore {
    pub fn new(config: Config) -> Self {
        Self {
            index: RwLock::new(Index::new()),
            generation: AtomicU64::new(1),
            status: RwLock::new(Status::default()),
            stats: RwLock::new(IndexStats::default()),
            config: RwLock::new(config),
            watchers: Mutex::new(Vec::new()),
            busy: AtomicBool::new(false),
            query_cache: Mutex::new(Vec::new()),
        }
    }

    pub fn config_snapshot(&self) -> Config {
        self.config.read().clone()
    }

    /// Run `f` with a read lock on the index (used by the cleanup analyser).
    pub fn read_index<R>(&self, f: impl FnOnce(&Index) -> R) -> R {
        let index = self.index.read();
        f(&index)
    }

    pub fn search(&self, q: &SearchQuery) -> SearchOutcome {
        if q.content.is_empty() {
            let index = self.index.read();
            return query::search(&index, q);
        }
        // 查询级结果缓存：同 (raw|fuzzy) 且索引代数未变时直接返回，
        // 消除重复查询的全部磁盘 I/O（结果过大不缓存）。
        let edition = self.generation.load(Ordering::Relaxed);
        let key = format!("{}|{}", q.raw, q.fuzzy);
        let cached = {
            let mut cache = self.query_cache.lock();
            cache.retain(|e| e.edition == edition);
            if let Some(pos) = cache.iter().position(|e| e.key == key) {
                let entry = cache.remove(pos);
                cache.insert(0, entry.clone()); // MRU 头部
                Some(entry.outcome)
            } else {
                None
            }
        };
        if let Some(outcome) = cached {
            return outcome;
        }
        // 内容搜索需要逐文件读磁盘（可达数秒）：候选筛选在读锁内完成，
        // 文件 I/O 放到锁外，避免长时间阻塞索引写入（重建 / USN 应用）。
        let started = Instant::now();
        let candidates = {
            let index = self.index.read();
            query::metadata_pass(&index, q)
        };
        let outcome = query::content_pass(&candidates, q, started);
        if outcome.hits.len() <= QUERY_CACHE_MAX_HITS {
            let mut cache = self.query_cache.lock();
            cache.insert(0, QueryCacheEntry { key, edition, outcome: outcome.clone() });
            if cache.len() > QUERY_CACHE_MAX {
                cache.pop();
            }
        }
        outcome
    }

    pub fn total_entries(&self) -> usize {
        self.index.read().len()
    }

    /// 内容搜索查询缓存当前条目数（测试与诊断用）。
    pub fn query_cache_len(&self) -> usize {
        self.query_cache.lock().len()
    }

    /// Install a freshly built or cached index (bumps the generation counter).
    pub fn install_index(&self, index: Index, from_cache: bool) {
        let entries = index.len();
        let dirs = store::count_dirs(&index);
        let memory = index.memory_bytes();
        let build_time = index.build_time;
        let built_at = Some(index.built_at);
        let source = index.source;
        {
            let mut guard = self.index.write();
            *guard = index;
        }
        {
            let mut stats = self.stats.write();
            stats.entries = entries;
            stats.dirs = dirs;
            stats.memory_bytes = memory;
            stats.build_time = build_time;
            stats.built_at = built_at;
            stats.from_cache = from_cache;
            stats.source = source;
        }
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Apply a debounced batch of filesystem changes.
    pub fn apply_updates(&self, added: Vec<PathBuf>, removed: Vec<PathBuf>, repaint: &RepaintFn) {
        if added.is_empty() && removed.is_empty() {
            return;
        }
        let mut index = self.index.write();
        if !removed.is_empty() {
            let removed: Vec<String> = removed
                .iter()
                .map(|p| fs_core::index::normalize_path_str(&p.to_string_lossy()))
                .collect();
            index.remove_paths(&removed);
        }
        for path in &added {
            let text = fs_core::index::normalize_path_str(&path.to_string_lossy());
            match std::fs::metadata(path) {
                Ok(md) => {
                    let is_dir = md.is_dir();
                    let mtime = md
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
                        .unwrap_or(0);
                    let size = if is_dir { 0 } else { md.len() };
                    let flags = if is_dir { index::FLAG_DIR } else { 0 };
                    index.insert(&text, size, mtime, flags);
                }
                Err(_) => index.remove_path(&text),
            }
        }
        if index.dead() > 4096 && index.dead() * 4 > index.len() {
            index.compact();
        }
        let dirs = store::count_dirs(&index);
        let entries = index.len();
        let memory = index.memory_bytes();
        drop(index);

        {
            let mut stats = self.stats.write();
            stats.entries = entries;
            stats.dirs = dirs;
            stats.memory_bytes = memory;
            stats.update_batches = stats.update_batches.saturating_add(1);
        }
        self.generation.fetch_add(1, Ordering::Relaxed);
        if let Some(repaint) = repaint {
            repaint();
        }
    }

    pub fn start_watching(
        self: &Arc<Self>,
        roots: Vec<PathBuf>,
        repaint: RepaintFn,
    ) {
        self.stop_watching();
        if roots.is_empty() {
            return;
        }
        match watch::start(self.clone(), roots, repaint) {
            Ok(watcher) => {
                self.watchers.lock().push(watcher);
                self.stats.write().watching = true;
            }
            Err(err) => {
                self.status.write().message = format!("文件监听启动失败: {err}");
                self.stats.write().watching = false;
            }
        }
    }

    pub fn stop_watching(&self) {
        let mut w = self.watchers.lock();
        w.clear();
        self.stats.write().watching = false;
    }

    /// Kick off a background rebuild (used by "重建索引" and settings changes).
    pub fn rebuild(self: &Arc<Self>, repaint: RepaintFn) {
        if self.busy.swap(true, Ordering::SeqCst) {
            return;
        }
        let store = self.clone();
        std::thread::spawn(move || {
            store.stop_watching();
            scan::scan_and_install(&store, repaint.clone(), true);
            store.busy.store(false, Ordering::SeqCst);
        });
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Relaxed)
    }
}

pub mod scan {
    use super::*;

    /// Load the cached snapshot (instant results), then scan in the background.
    pub fn start(store: Arc<IndexStore>, repaint: RepaintFn) {
        store.busy.store(true, Ordering::SeqCst);
        std::thread::spawn(move || {
            scan_and_install(&store, repaint, false);
            store.busy.store(false, Ordering::SeqCst);
        });
    }

    pub(super) fn scan_and_install(
        store: &Arc<IndexStore>,
        repaint: RepaintFn,
        reindex: bool,
    ) {
        let cfg = store.config_snapshot();
        let roots = cfg.root_paths();
        if roots.is_empty() {
            let mut status = store.status.write();
            status.phase = Phase::Error;
            status.error = Some("没有配置任何搜索目录".into());
            return;
        }

        let fast_ready = cfg.use_mft && fast::available();

        if !reindex && cfg.use_cache {
            {
                let mut status = store.status.write();
                status.phase = Phase::Loading;
                status.message = "正在加载索引缓存…".into();
            }
            call_repaint(&repaint);
            let cached = match store::load_snapshot(&store::cache_index_path()) {
                Ok(cached) if store::snapshot_matches(&cached, &roots) && !cached.is_empty() => {
                    Some(cached)
                }
                _ => None,
            };
            if let Some(mut cached) = cached {
                let n = cached.len();
                let mut replay_note: Option<String> = None;
                // A cached MFT index carries per-entry file references and the
                // journal position of every volume, so startup can apply just the
                // changes instead of re-parsing the whole MFT.
                let replayable =
                    fast_ready && cached.source == IndexSource::Mft && !cached.journal.is_empty();
                if replayable {
                    let opts = cfg.build_options();
                    match fast::usn_sync(&mut cached, &opts) {
                        Ok(None) => {
                            store.install_index(cached, true);
                            {
                                let mut status = store.status.write();
                                status.phase = Phase::Ready;
                                status.scanned = n;
                                status.message =
                                    format!("已加载 {n} 项缓存，USN 日志显示无变化，跳过扫描");
                            }
                            store.stats.write().journal_fresh = true;
                            store.start_watching(roots, repaint.clone());
                            call_repaint(&repaint);
                            return;
                        }
                        Ok(Some(outcome)) => {
                            let entries = cached.len();
                            let changes = outcome.stats;
                            store.install_index(cached, true);
                            {
                                let mut status = store.status.write();
                                status.phase = Phase::Ready;
                                status.scanned = entries;
                                status.message = format!(
                                    "已加载 {n} 项缓存，按 USN 增量更新 {} 条（新增 {} / 删除 {} / 更新 {} / 改名目录 {}），跳过全盘扫描",
                                    changes.records,
                                    changes.added,
                                    changes.removed,
                                    changes.updated,
                                    changes.rebased
                                );
                            }
                            store.stats.write().journal_fresh = true;
                            store.start_watching(roots, repaint.clone());
                            call_repaint(&repaint);
                            // Persist only the changes (a delta block is a few KB,
                            // versus a full multi-second snapshot rewrite).
                            if cfg.use_cache {
                                persist_changes(store, &outcome.ops);
                            }
                            call_repaint(&repaint);
                            return;
                        }
                        Err(reason) => replay_note = Some(reason),
                    }
                }
                store.install_index(cached, true);
                let mut status = store.status.write();
                status.phase = Phase::Ready;
                status.message = match replay_note {
                    Some(reason) => {
                        format!("已从缓存加载 {n} 项，USN 增量不可用（{reason}），正在重新扫描…")
                    }
                    None => format!("已从缓存加载 {n} 项，正在后台校验…"),
                };
                drop(status);
                call_repaint(&repaint);
            }
        }

        {
            let mut status = store.status.write();
            status.phase = Phase::Scanning;
            status.scanned = 0;
            status.elapsed = Duration::ZERO;
            status.error = None;
            status.message = if fast_ready {
                "正在解析 NTFS MFT…".into()
            } else {
                "正在扫描磁盘…".into()
            };
        }
        call_repaint(&repaint);

        let started = Instant::now();
        let mut last_report = Instant::now();
        let progress_store = store.clone();
        let progress_repaint = repaint.clone();
        let mut progress = move |scanned: usize| {
            if last_report.elapsed() < Duration::from_millis(150) {
                return;
            }
            last_report = Instant::now();
            let mut status = progress_store.status.write();
            status.scanned = scanned;
            status.elapsed = started.elapsed();
            drop(status);
            if let Some(repaint) = &progress_repaint {
                repaint();
            }
        };

        let opts = cfg.build_options();
        let mut fallback_note: Option<String> = None;
        let (index, stats) = if fast_ready {
            match fast::build_guarded(&roots, &opts, &mut progress) {
                Ok(fast_build) if !fast_build.index.is_empty() => {
                    (fast_build.index, fast_build.stats)
                }
                Ok(_) => {
                    fallback_note = Some("$MFT 未返回任何条目".to_string());
                    index::build(&roots, &opts, &mut progress)
                }
                Err(err) => {
                    fallback_note = Some(err);
                    index::build(&roots, &opts, &mut progress)
                }
            }
        } else {
            index::build(&roots, &opts, &mut progress)
        };
        let entries = index.len();
        let source = index.source;
        if entries == 0 {
            let mut status = store.status.write();
            status.phase = Phase::Error;
            status.error = Some("扫描完成，但没有找到任何文件（检查目录权限）".into());
            return;
        }
        store.install_index(index, false);
        {
            let mut status = store.status.write();
            status.phase = Phase::Ready;
            status.scanned = stats.scanned;
            status.elapsed = stats.elapsed;
            let mut message = format!(
                "已索引 {} 项（{} 个目录），{} 耗时 {:.2}s",
                entries,
                stats.dirs,
                if source == IndexSource::Mft {
                    "NTFS MFT"
                } else {
                    "目录遍历"
                },
                stats.elapsed.as_secs_f64()
            );
            if let Some(err) = &fallback_note {
                message.push_str(&format!("；MFT 不可用，已回退: {err}"));
            }
            status.message = message;
        }
        call_repaint(&repaint);

        // Start watching before the (potentially multi-second) snapshot write so
        // changes made meanwhile are not lost for this session.
        store.start_watching(roots, repaint.clone());

        if cfg.use_cache {
            persist_snapshot(store);
        }

        call_repaint(&repaint);
    }

    /// Append a delta block, falling back to a full snapshot when the log has
    /// grown too large or the index has no base snapshot.
    fn persist_changes(store: &Arc<IndexStore>, ops: &[store::DeltaOp]) {
        let path = store::cache_index_path();
        let result = {
            let index = store.index.read();
            store::save_delta(&index, ops, &path)
        };
        match result {
            Ok(store::DeltaOutcome::Appended { bytes }) => {
                store.status.write().message = format!(
                    "索引变更已增量保存（{} 字节），下次启动直接回放",
                    fs_util::thousands(bytes as usize)
                );
            }
            Ok(store::DeltaOutcome::NeedsFullSave) => persist_snapshot(store),
            Err(err) => {
                store.status.write().message = format!("增量保存失败: {err}（下次启动会重新扫描）");
            }
        }
    }

    /// Write a complete base snapshot and drop the delta log.
    fn persist_snapshot(store: &Arc<IndexStore>) {
        let path = store::cache_index_path();
        let id = store::new_snapshot_id();
        // Publish the id before writing: if the process dies mid-write, the old
        // base keeps its own id and any later delta is ignored rather than
        // applied to the wrong base.
        store.index.write().set_snapshot_id(id);
        let result = {
            let index = store.index.read();
            store::save_index(&index, &path, id)
        };
        if let Err(err) = result {
            store.index.write().set_snapshot_id(0);
            store.status.write().message = format!("索引缓存写入失败: {err}");
        }
    }

    fn call_repaint(f: &RepaintFn) {
        if let Some(repaint) = f {
            repaint();
        }
    }
}
