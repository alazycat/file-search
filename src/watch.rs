//! Debounced filesystem watcher that keeps the in-memory index live.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::service::IndexStore;

/// Coalesce bursts of filesystem events (builds, extractions) into one update.
const DEBOUNCE: Duration = Duration::from_millis(350);
const MAX_BATCH: usize = 20_000;

pub type WatchHandle = RecommendedWatcher;

pub fn start(
    store: Arc<IndexStore>,
    roots: Vec<PathBuf>,
    ctx: Option<eframe::egui::Context>,
) -> notify::Result<WatchHandle> {
    let (tx, rx) = mpsc::channel::<notify::Result<Event>>();
    let mut watcher = notify::recommended_watcher(move |res| {
        let _ = tx.send(res);
    })?;

    let mut watched = 0usize;
    for root in &roots {
        match watcher.watch(root, RecursiveMode::Recursive) {
            Ok(()) => watched += 1,
            Err(err) => eprintln!("watch {} failed: {err}", root.display()),
        }
    }
    if watched == 0 {
        return Err(notify::Error::generic("no directory could be watched"));
    }

    std::thread::spawn(move || run(store, rx, ctx));
    Ok(watcher)
}

fn run(
    store: Arc<IndexStore>,
    rx: mpsc::Receiver<notify::Result<Event>>,
    ctx: Option<eframe::egui::Context>,
) {
    let mut added: HashSet<PathBuf> = HashSet::new();
    let mut removed: HashSet<PathBuf> = HashSet::new();

    loop {
        let first = match rx.recv() {
            Ok(res) => res,
            Err(_) => return,
        };
        ingest(first, &mut added, &mut removed);

        let deadline = Instant::now() + DEBOUNCE;
        loop {
            let now = Instant::now();
            if now >= deadline || added.len() + removed.len() >= MAX_BATCH {
                break;
            }
            match rx.recv_timeout(deadline - now) {
                Ok(res) => ingest(res, &mut added, &mut removed),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }

        if !added.is_empty() || !removed.is_empty() {
            let added: Vec<PathBuf> = added.drain().collect();
            let removed: Vec<PathBuf> = removed.drain().collect();
            store.apply_updates(added, removed, ctx.as_ref());
        }
    }
}

fn ingest(
    res: notify::Result<Event>,
    added: &mut HashSet<PathBuf>,
    removed: &mut HashSet<PathBuf>,
) {
    let Ok(event) = res else { return };
    match event.kind {
        EventKind::Create(_) => {
            added.extend(event.paths);
        }
        EventKind::Remove(_) => {
            removed.extend(event.paths);
        }
        EventKind::Modify(notify::event::ModifyKind::Name(mode)) => match mode {
            notify::event::RenameMode::Both => {
                if event.paths.len() >= 2 {
                    removed.insert(event.paths[0].clone());
                    added.insert(event.paths[1].clone());
                } else {
                    added.extend(event.paths);
                }
            }
            notify::event::RenameMode::From => removed.extend(event.paths),
            notify::event::RenameMode::To | notify::event::RenameMode::Any => {
                added.extend(event.paths);
            }
            notify::event::RenameMode::Other => added.extend(event.paths),
        },
        // Content/metadata writes would cause constant churn; sizes in the index
        // are refreshed by the next rebuild or a create/rename event.
        _ => {}
    }
}
