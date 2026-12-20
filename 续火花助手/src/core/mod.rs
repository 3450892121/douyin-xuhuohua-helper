//! Core operations take explicit data directories. No startup or desktop side effects.
pub mod config;
pub mod friends;
pub mod history;
pub mod notify;
pub mod schedule;

use serde::de::DeserializeOwned;
use std::{fs, io, path::Path};

fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    let text = fs::read_to_string(path)?;
    Ok(serde_json::from_str(text.trim_start_matches('\u{feff}'))?)
}

#[cfg(test)]
use crate::test_support::test_dir;
