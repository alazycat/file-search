//! Integration tests for index maintenance and live filesystem updates.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use fs_core::index::{self, BuildOptions, FLAG_DIR, Index};
use fs_core::query::{self, Kind};
use fs_core::store::Config;
use fs_service::service::IndexStore;
use fs_service::watch;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("fs-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn build(dir: &Path) -> Index {
    let (index, _) = index::build(
        std::slice::from_ref(&dir.to_path_buf()),
        &BuildOptions::default(),
        &mut |_| {},
    );
    index
}

fn wait_for(store: &IndexStore, generation: u64, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if store.generation.load(std::sync::atomic::Ordering::Relaxed) != generation {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn indexed_tree_is_searchable() {
    let dir = temp_dir("search");
    std::fs::create_dir_all(dir.join("docs")).unwrap();
    std::fs::write(dir.join("docs").join("budget.xlsx"), b"1234").unwrap();
    std::fs::write(dir.join("readme.md"), b"hi").unwrap();

    let index = build(&dir);
    assert_eq!(index.len(), 3, "two files and one directory");

    let q = query::parse("budget", false);
    let out = query::search(&index, &q);
    assert_eq!(out.total, 1);
    assert!(out.hits[0].path.ends_with("budget.xlsx"));
    assert_eq!(out.hits[0].size, 4);

    let mut q = query::parse("docs", false);
    q.kind = Kind::Dir;
    let out = query::search(&index, &q);
    assert_eq!(out.total, 1);
    assert!(out.hits[0].is_dir);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn watcher_applies_creates_and_deletes() {
    let dir = temp_dir("watch");
    std::fs::write(dir.join("first.txt"), b"1").unwrap();

    let store = Arc::new(IndexStore::new(Config::default()));
    store.install_index(build(&dir), false);
    let _watcher = watch::start(store.clone(), vec![dir.clone()], None).unwrap();

    let baseline = store.generation.load(std::sync::atomic::Ordering::Relaxed);
    std::fs::write(dir.join("second.txt"), b"22").unwrap();
    assert!(
        wait_for(&store, baseline, Duration::from_secs(5)),
        "index was not updated after creating a file"
    );
    assert!(
        store
            .search(&query::parse("second", false))
            .hits
            .iter()
            .any(|h| h.name == "second.txt")
    );

    let baseline = store.generation.load(std::sync::atomic::Ordering::Relaxed);
    std::fs::remove_file(dir.join("first.txt")).unwrap();
    assert!(
        wait_for(&store, baseline, Duration::from_secs(5)),
        "index was not updated after deleting a file"
    );
    assert!(store.search(&query::parse("first", false)).hits.is_empty());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn directory_removal_drops_subtree() {
    let mut index = Index::new();
    index.insert("C:\\work", 0, 0, FLAG_DIR);
    index.insert("C:\\work\\a.txt", 10, 0, 0);
    index.insert("C:\\work\\sub", 0, 0, FLAG_DIR);
    index.insert("C:\\work\\sub\\b.txt", 10, 0, 0);
    index.insert("C:\\work2\\c.txt", 10, 0, 0);
    index.rebuild_lookup();

    index.remove_path("C:\\work");
    assert_eq!(index.len(), 1);
    assert_eq!(index.path(4), "C:\\work2\\c.txt");
}

#[test]
fn cache_roundtrip_preserves_results() {
    let dir = temp_dir("cache");
    std::fs::write(dir.join("notes.md"), b"abc").unwrap();
    let index = build(&dir);

    let path = dir.join("index.bin");
    let id = fs_core::store::new_snapshot_id();
    fs_core::store::save_index(&index, &path, id).unwrap();
    let loaded = fs_core::store::load_index(&path).unwrap();
    assert_eq!(loaded.len(), index.len());
    assert!(fs_core::store::snapshot_matches(
        &loaded,
        std::slice::from_ref(&dir)
    ));

    let out = query::search(&loaded, &query::parse("notes", false));
    assert_eq!(out.total, 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn query_cache_hits_until_generation_bumps() {
    let dir = temp_dir("qcache");
    std::fs::write(dir.join("note.txt"), b"alpha needle content\n").unwrap();
    let store = Arc::new(IndexStore::new(Config::default()));
    store.install_index(build(&dir), false);

    let q = query::parse("note content:needle", false);
    let first = store.search(&q);
    assert_eq!(first.hits.len(), 1);
    assert_eq!(store.query_cache_len(), 1, "first search stores the result");

    // 同查询再次执行：命中缓存（不新增条目，结果一致）。
    let second = store.search(&q);
    assert_eq!(store.query_cache_len(), 1);
    assert_eq!(second.hits.len(), 1);
    assert_eq!(second.hits[0].path, first.hits[0].path);

    // 内容修改 + 索引重建（代数递增）→ 缓存失效，新内容可搜。
    std::fs::write(
        dir.join("note.txt"),
        b"alpha needle content\nsecond needle line\n",
    )
    .unwrap();
    store.install_index(build(&dir), false);
    let q2 = query::parse("note content:second", false);
    let third = store.search(&q2);
    assert_eq!(
        third.hits.len(),
        1,
        "fresh content must be found after cache invalidation"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}
