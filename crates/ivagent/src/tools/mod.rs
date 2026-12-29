//! Built-in tool profiles.

pub mod command;
pub mod fs;
mod group;
pub mod nvim;
pub mod patch;
pub mod rex;
pub mod shell;
pub mod time;

use std::path::PathBuf;

/// The default `root`: `.`, which resolves to the runner's root.
fn here() -> PathBuf {
    PathBuf::from(".")
}
