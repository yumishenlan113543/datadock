//! Task directory checks and file-scanning logic.

use std::fs;
use std::io;
use std::path::PathBuf;

use log::{debug, info};

use super::Task;
use crate::core::file_utils::{collect_files, files_differ};

/// Scanning and directory-checking logic for [`Task`].
impl Task {
    /// Return whether both the source and destination paths exist and are real
    /// directories (not symlinks).
    ///
    /// [super::TasksList::run] and [super::TasksList::dry_run] skip a task whose
    /// directories are missing (e.g. an unmounted removable drive), are not
    /// directories, or are symlinks instead of scheduling it.
    pub(super) fn directories_exist(&self) -> bool {
        fs::symlink_metadata(&self.src).is_ok_and(|metadata| metadata.file_type().is_dir())
            && fs::symlink_metadata(&self.dst).is_ok_and(|metadata| metadata.file_type().is_dir())
    }
    /// Compute the relative paths and byte sizes of every source file that must
    /// be copied to bring `dst` up to date with `src`.
    ///
    /// A file is copied when it is missing under `dst`, or, when `scan_contents`
    /// is `true`, when its destination copy differs (compared by size, then
    /// content). Files that exist only under `dst` are left untouched. Each
    /// entry is a `(relative path, size in bytes)` pair.
    ///
    /// Files are discovered with [`collect_files`], so hidden and ignored files
    /// are not considered. Entries that cannot be read are passed to `report`.
    /// Scanning stops early when `is_cancelled` returns `true`. A missing `src`
    /// or `dst` contributes an empty set rather than an error.
    pub(super) fn compute_files_to_copy(
        &self,
        report: &mut dyn FnMut(String),
        is_cancelled: &dyn Fn() -> bool,
    ) -> io::Result<Vec<(PathBuf, u64)>> {
        info!("Task `{}`: computing files to copy...", self.name);

        let src_files = collect_files(&self.src, report, is_cancelled);
        let dst_files = collect_files(&self.dst, report, is_cancelled);

        let mut to_copy = Vec::new();
        for src_path in src_files {
            // Stop building the copy list once a cancellation was requested.
            if is_cancelled() {
                break;
            }
            // Every collected path is under `src`, so this cannot fail.
            let rel = src_path
                .strip_prefix(&self.src)
                .expect("collected path is not under the source root")
                .to_path_buf();
            let dst_path = self.dst.join(&rel);

            // Copy when the destination is missing the file, or (if content
            // scanning is enabled) when the existing destination copy differs
            // from the source (size, then content).
            let should_copy = if !dst_files.contains(&dst_path) {
                debug!(
                    "Task `{}`: \"{}\" is missing from \"{}\"",
                    self.name,
                    rel.display(),
                    self.dst.display()
                );
                true
            } else if self.scan_contents && files_differ(&src_path, &dst_path)? {
                debug!(
                    "Task `{}`: \"{}\" differs from its copy in \"{}\"",
                    self.name,
                    rel.display(),
                    self.dst.display()
                );
                true
            } else {
                false
            };

            if should_copy {
                let size = fs::metadata(&src_path)?.len();
                to_copy.push((rel, size));
            }
        }

        debug!(
            "Task `{}`: {} file(s) need to be copied",
            self.name,
            to_copy.len()
        );

        Ok(to_copy)
    }
}

#[cfg(test)]
mod compute_files_to_copy_tests {
    //! [Task::compute_files_to_copy] tests.

    use super::*;
    use crate::core::task::test_helpers::{task, task_with_scan_contents};
    use crate::test_utils::{temp_dir, write_file};

    #[test]
    fn compute_files_to_copy_copies_missing_files() {
        let dir = temp_dir("compute_missing");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"a");
        fs::create_dir_all(&dst).unwrap();

        let to_copy = task("t", &src, &dst)
            .compute_files_to_copy(&mut |_| {}, &|| false)
            .unwrap();

        assert_eq!(to_copy, vec![(PathBuf::from("a.txt"), 1)]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compute_files_to_copy_copies_changed_files() {
        let dir = temp_dir("compute_changed");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("changed.txt"), b"new content");
        write_file(&dst.join("changed.txt"), b"old");
        write_file(&src.join("same.txt"), b"identical");
        write_file(&dst.join("same.txt"), b"identical");

        let to_copy = task("t", &src, &dst)
            .compute_files_to_copy(&mut |_| {}, &|| false)
            .unwrap();

        assert_eq!(to_copy, vec![(PathBuf::from("changed.txt"), 11)]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compute_files_to_copy_name_only_skips_changed_files() {
        let dir = temp_dir("compute_name_only");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("changed.txt"), b"new content");
        write_file(&dst.join("changed.txt"), b"old");
        write_file(&src.join("missing.txt"), b"missing");
        write_file(&src.join("same.txt"), b"identical");
        write_file(&dst.join("same.txt"), b"identical");

        let to_copy = task_with_scan_contents("t", &src, &dst, false)
            .compute_files_to_copy(&mut |_| {}, &|| false)
            .unwrap();

        // With content scanning disabled, only the missing file is copied; the
        // existing file with different contents is left untouched.
        assert_eq!(to_copy, vec![(PathBuf::from("missing.txt"), 7)]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compute_files_to_copy_ignores_dst_only_files() {
        let dir = temp_dir("compute_dst_only");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"a");
        write_file(&dst.join("a.txt"), b"a");
        write_file(&dst.join("extra.txt"), b"extra");

        let to_copy = task("t", &src, &dst)
            .compute_files_to_copy(&mut |_| {}, &|| false)
            .unwrap();

        assert!(to_copy.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compute_files_to_copy_returns_empty_when_src_missing() {
        let dir = temp_dir("compute_src_missing");
        let dst = dir.join("dst");
        fs::create_dir_all(&dst).unwrap();

        let to_copy = task("t", &dir.join("src"), &dst)
            .compute_files_to_copy(&mut |_| {}, &|| false)
            .unwrap();
        assert!(to_copy.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compute_files_to_copy_treats_missing_dst_as_empty() {
        let dir = temp_dir("compute_dst_missing");
        let src = dir.join("src");
        write_file(&src.join("a.txt"), b"a");

        // A missing destination contributes no files, so every source file is
        // treated as missing (tasks are not run at all unless both directories
        // exist; see `directories_exist`).
        let to_copy = task("t", &src, &dir.join("dst"))
            .compute_files_to_copy(&mut |_| {}, &|| false)
            .unwrap();
        assert_eq!(to_copy, vec![(PathBuf::from("a.txt"), 1)]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compute_files_to_copy_stops_when_cancelled() {
        let dir = temp_dir("compute_cancelled");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"a");
        fs::create_dir_all(&dst).unwrap();

        // The first check happens before the first entry is processed; request
        // cancellation on the next check, while the source is being scanned.
        let checks = std::cell::Cell::new(0);
        let is_cancelled = || {
            let check = checks.get();
            checks.set(check + 1);
            check > 0
        };

        let to_copy = task("t", &src, &dst)
            .compute_files_to_copy(&mut |_| {}, &is_cancelled)
            .unwrap();

        // The missing destination file would normally be copied, but the
        // cancelled scan stops before the copy list is completed.
        assert!(to_copy.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compute_files_to_copy_skips_hidden_and_ignored_files() {
        let dir = temp_dir("compute_ignored");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join(".ignore"), b"ignored.txt\n");
        write_file(&src.join("visible.txt"), b"visible");
        write_file(&src.join("ignored.txt"), b"ignored");
        write_file(&src.join(".hidden.txt"), b"hidden");
        fs::create_dir_all(&dst).unwrap();

        let to_copy = task("t", &src, &dst)
            .compute_files_to_copy(&mut |_| {}, &|| false)
            .unwrap();

        assert_eq!(to_copy, vec![(PathBuf::from("visible.txt"), 7)]);

        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod directories_exist_tests {
    //! [Task::directories_exist] tests.

    use super::*;
    use crate::core::task::test_helpers::task;
    use crate::test_utils::{temp_dir, write_file};

    #[test]
    fn directories_exist_requires_both_directories() {
        let dir = temp_dir("dirs_exist");
        let src = dir.join("src");
        let dst = dir.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        let src_file = dir.join("src_file");
        let dst_file = dir.join("dst_file");
        // Build tasks before creating the files, since a task cannot be
        // constructed pointing at an existing non-directory path.
        let src_file_task = task("t", &src_file, &dst);
        let dst_file_task = task("t", &src, &dst_file);
        let both_file_task = task("t", &src_file, &dst_file);
        write_file(&src_file, b"x");
        write_file(&dst_file, b"x");

        // Neither exists.
        assert!(!task("t", &dir.join("other_src"), &dir.join("other_dst")).directories_exist());
        // Only `src` exists.
        assert!(!task("t", &src, &dir.join("other_dst")).directories_exist());
        // Only `dst` exists.
        assert!(!task("t", &dir.join("other_src"), &dst).directories_exist());
        // Both exist.
        assert!(task("t", &src, &dst).directories_exist());
        // Existing paths that are files are not directories.
        assert!(!src_file_task.directories_exist());
        assert!(!dst_file_task.directories_exist());
        assert!(!both_file_task.directories_exist());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn directories_exist_rejects_symlinked_directories() {
        let dir = temp_dir("dirs_exist_symlink");
        let real_src = dir.join("real_src");
        let real_dst = dir.join("real_dst");
        fs::create_dir_all(&real_src).unwrap();
        fs::create_dir_all(&real_dst).unwrap();
        let src_link = dir.join("src_link");
        let dst_link = dir.join("dst_link");
        std::os::unix::fs::symlink(&real_src, &src_link).unwrap();
        std::os::unix::fs::symlink(&real_dst, &dst_link).unwrap();

        // A symlinked root is not treated as a directory, so its task is
        // skipped instead of being traversed.
        assert!(!task("t", &src_link, &real_dst).directories_exist());
        assert!(!task("t", &real_src, &dst_link).directories_exist());
        assert!(!task("t", &src_link, &dst_link).directories_exist());
        assert!(task("t", &real_src, &real_dst).directories_exist());

        fs::remove_dir_all(&dir).unwrap();
    }
}
