//! Shared helpers for the unit-test modules.
//!
//! This module is compiled only for tests; see the `#[cfg(test)]` declaration
//! in `main.rs`.

use std::fs;
use std::path::{Path, PathBuf};

use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget};

/// Build a unique, per-test directory under the system temp directory that is
/// safe to write to and clean up afterwards.
pub(crate) fn temp_dir(test_name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "datadock_test_{}_{}",
        std::process::id(),
        test_name
    ));
    // Start from a clean slate in case a previous run left files behind.
    let _ = fs::remove_dir_all(&dir);
    dir
}

/// Create a file at `path` (and its parent directories) with `contents`.
pub(crate) fn write_file(path: &Path, contents: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

/// Render `path` for embedding in a TOML basic string.
///
/// Windows paths contain backslashes, which are escape characters in TOML, so
/// use forward slashes instead; `PathBuf` accepts them on every platform.
pub(crate) fn toml_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// A progress bar that never renders, keeping test output clean.
pub(crate) fn hidden_bar() -> ProgressBar {
    ProgressBar::with_draw_target(None, ProgressDrawTarget::hidden())
}

/// A [`MultiProgress`] whose bars never render, keeping test output clean.
pub(crate) fn hidden_multi_progress() -> MultiProgress {
    MultiProgress::with_draw_target(ProgressDrawTarget::hidden())
}
