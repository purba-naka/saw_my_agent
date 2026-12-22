//! saw_my_agent: run coding agents safely, then compare their results fairly.

pub mod activity;
pub mod attention;
pub mod changes;
pub mod cli;
pub mod commands;
pub mod diff;
pub mod doctor;
pub mod error;
pub mod git;
pub mod guard;
pub mod insights;
pub mod lock;
pub mod process;
pub mod race;
pub mod restore;
mod retention;
mod runner;
pub mod snapshot;
pub mod store;
pub mod style;
pub mod timefmt;
pub mod tui;
pub mod workspace;

pub use error::{Error, Result};
