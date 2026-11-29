//! Index engine for the file-search tool.
//!
//! * [`index`] — compact in-memory path index built by a parallel disk walk
//! * [`pinyin`] — Chinese → pinyin initials, used for pinyin-first-letter search
//! * [`query`] — filter-aware query parser, parallel matcher and ranking
//! * [`fast`] — NTFS MFT fast indexing and USN-driven incremental updates
//! * [`store`] — configuration and snapshot persistence (zstd, base + delta)
//! * [`usn`] — USN journal record parsing

pub mod fast;
pub mod index;
pub mod pinyin;
pub mod query;
pub mod store;
pub mod usn;
