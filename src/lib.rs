//! Fast local file search for Windows 11.
//!
//! * [`index`] — compact in-memory path index built by a parallel disk walk
//! * [`pinyin`] — Chinese → pinyin initials, used for pinyin-first-letter search
//! * [`query`] — filter-aware query parser, parallel matcher and ranking
//! * [`service`] — background scan, cache load and live watcher updates
//! * [`store`] — configuration and snapshot persistence
//! * [`clean`] — read-only disk cleanup analysis (junk, large files, apps)
//! * [`gui`] — the desktop UI (egui/eframe)

pub mod clean;
pub mod fast;
pub mod gui;
pub mod index;
pub mod pinyin;
pub mod platform;
pub mod query;
pub mod service;
pub mod store;
pub mod usn;
pub mod util;
pub mod watch;
