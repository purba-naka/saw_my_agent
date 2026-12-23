//! Library-level snapshot, restore and diff tests, grouped by topic.

#[path = "../common/mod.rs"]
mod common;

mod capture;
mod diffs;
mod links;
mod locking;
mod recovery;
mod restore_apply;
mod selective;
