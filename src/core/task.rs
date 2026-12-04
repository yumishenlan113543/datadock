use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};

use super::file_utils::{FailedFiles, collect_files, copy_file_list, files_differ};

type CopyThreadJoinHandle = thread::JoinHandle<io::Result<TaskOutcome>>;

/// The result of a task's background copy thread.
pub struct TaskOutcome {
    /// Files that failed to copy or verify.
    pub failures: FailedFiles,
    /// Whether a cancellation was requested before the task finished.
    pub cancelled: bool,
}

/// A single backup/copy task, deserialized from a `tasks.toml` entry.
///
/// Task behavior (scanning and copying files) lives here in `core::task`;
/// `config.rs` handles loading and persisting the task list.
#[derive(Debug, Deserialize, Serialize)]
pub struct Task {
    /// Human-readable name of the task.
    name: String,
    /// Source path to copy from.
    src: PathBuf,
    /// Destination path to copy to.
    dst: PathBuf,
    /// Whether to compare file contents when deciding what to copy.
    ///
    /// When `true`, files whose contents differ are copied over the destination.
    /// When `false`, only file names are considered, so differing files are left
    /// untouched. Defaults to `false` when omitted from the config file.
    #[serde(default)]
    scan_contents: bool,
    /// Whether to verify copied files against their source afterwards.
    ///
    /// When `true`, every file copied in a run is compared with its source
    /// once the copy finishes; files that are missing from the destination or
    /// whose contents differ are copied again. Files that were not copied in
    /// the run are not verified. Defaults to `false` when omitted from the
    /// config file.
    #[serde(default)]
    verify: bool,
}

/// The parsed top-level contents of the `tasks.toml` config file.
///
/// This models the on-disk structure and schedules the tasks it contains;
/// creating, loading, and validating the file itself lives in `config.rs`.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct TasksList {
    /// The tasks defined in the config file. Defaults to an empty list, so an
    /// empty config file deserializes cleanly.
    #[serde(default)]
    pub tasks: Vec<Task>,
}

impl Task {
    /// Create a task from its config fields.
    ///
    /// The fields are private so tasks can only be built through this
    /// constructor from outside `core::task`; call [`Task::validate`] before
    /// persisting the task.
    pub fn new(
        name: String,
        src: PathBuf,
        dst: PathBuf,
        scan_contents: bool,
        verify: bool,
    ) -> Self {
        Self {
            name,
            src,
            dst,
            scan_contents,
            verify,
        }
    }
    /// Return this task's human-readable name.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// Return this task's source path.
    pub fn src(&self) -> &Path {
        &self.src
    }
    /// Return this task's destination path.
    pub fn dst(&self) -> &Path {
        &self.dst
    }
    /// Validate this task's configuration, returning an error when it is
    /// invalid.
    ///
    /// A task is rejected when either path is relative or contains a `..`
    /// component, when a path that exists is not a directory, or when the
    /// source and destination are identical or nested (which would back a
    /// directory up into itself).
    pub fn validate(&self) -> io::Result<()> {
        // Reject relative paths, which are ambiguous about the intended root.
        if !self.src.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task \"{}\": source path \"{}\" must be absolute",
                    self.name,
                    self.src.display()
                ),
            ));
        }
        if !self.dst.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task \"{}\": destination path \"{}\" must be absolute",
                    self.name,
                    self.dst.display()
                ),
            ));
        }

        // Reject `..` components before canonicalizing: a path such as
        // `/a/b/../c` is ambiguous about which directory is meant.
        if self.src.components().any(|c| c == Component::ParentDir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task \"{}\": source path \"{}\" must not contain \"..\"",
                    self.name,
                    self.src.display()
                ),
            ));
        }
        if self.dst.components().any(|c| c == Component::ParentDir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task \"{}\": destination path \"{}\" must not contain \"..\"",
                    self.name,
                    self.dst.display()
                ),
            ));
        }

        // A path that exists but is not a directory can never be a valid
        // source or destination root. Missing paths are still allowed here:
        // they may be on an unmounted removable drive, and the task is skipped
        // at run time instead.
        if self.src.exists() && !self.src.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task \"{}\": source path \"{}\" is not a directory",
                    self.name,
                    self.src.display()
                ),
            ));
        }
        if self.dst.exists() && !self.dst.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task \"{}\": destination path \"{}\" is not a directory",
                    self.name,
                    self.dst.display()
                ),
            ));
        }

        // Resolve symlinks where possible (falling back to the already-absolute
        // path when it doesn't exist yet) so nesting through a symlink is also
        // caught.
        let src = fs::canonicalize(&self.src).unwrap_or_else(|_| self.src.clone());
        let dst = fs::canonicalize(&self.dst).unwrap_or_else(|_| self.dst.clone());
        if dst.starts_with(&src) || src.starts_with(&dst) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task \"{}\": source \"{}\" and destination \"{}\" must not be identical or nested",
                    self.name,
                    self.src.display(),
                    self.dst.display()
                ),
            ));
        }

        Ok(())
    }
    /// Return whether both the source and destination paths exist and are real
    /// directories (not symlinks).
    ///
    /// [`TasksList::run`] skips a task whose directories are missing (e.g. an
    /// unmounted removable drive), are not directories, or are symlinks instead
    /// of scheduling it.
    fn directories_exist(&self) -> bool {
        fs::symlink_metadata(&self.src).is_ok_and(|metadata| metadata.file_type().is_dir())
            && fs::symlink_metadata(&self.dst).is_ok_and(|metadata| metadata.file_type().is_dir())
    }
    /// Compute the relative paths and byte sizes of every source file that must
    /// be copied to make `dst` mirror `src`.
    ///
    /// A file is copied when it is missing under `dst`, or, when `scan_contents`
    /// is `true`, when its destination copy differs (compared by size, then
    /// content). Files that exist only under `dst` are left untouched. Each
    /// entry is a `(relative path, size in bytes)` pair.
    ///
    /// Files are discovered with [`collect_files`], so hidden and ignored files
    /// are not considered. A missing `src` or `dst` contributes an empty set
    /// rather than an error.
    fn compute_files_to_copy(&self) -> io::Result<Vec<(PathBuf, u64)>> {
        info!("Computing files in task \"{}\" to copy...", self.name);

        let src_files = collect_files(&self.src);
        let dst_files = collect_files(&self.dst);

        let mut to_copy = Vec::new();
        for src_path in src_files {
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
                    "Task \"{}\": \"{}\" is missing from \"{}\"",
                    self.name,
                    rel.display(),
                    self.dst.display()
                );
                true
            } else if self.scan_contents && files_differ(&src_path, &dst_path)? {
                debug!(
                    "Task \"{}\": \"{}\" differs from its copy in \"{}\"",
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
            "Task \"{}\": {} file(s) need to be copied",
            self.name,
            to_copy.len()
        );

        Ok(to_copy)
    }
    /// Compute the files to copy, then spawn a background thread that copies
    /// them while reporting progress to a bar registered under `mp`.
    ///
    /// Returns the thread's [`thread::JoinHandle`], which resolves to a
    /// [`TaskOutcome`] describing the failed files and whether the task was
    /// cancelled, or an error if a source file cannot be inspected while
    /// building the list, or while creating a destination directory. When
    /// `verify` is enabled, a file that cannot be compared after copying is
    /// also reported as a failed file.
    ///
    /// Copying stops when `cancel` becomes `true`: the file currently being
    /// copied is finished, verification is skipped, and the outcome reports
    /// `cancelled`.
    fn run(&self, mp: &MultiProgress, cancel: Arc<AtomicBool>) -> io::Result<CopyThreadJoinHandle> {
        // Determine which files to copy.
        let files_to_copy = self.compute_files_to_copy()?;
        if files_to_copy.is_empty() {
            info!(
                "Task \"{}\": nothing to copy from \"{}\" (destination is up to date)",
                self.name,
                self.src.display()
            );
        } else {
            info!(
                "Task \"{}\": {} file(s) to copy from \"{}\" to \"{}\"",
                self.name,
                files_to_copy.len(),
                self.src.display(),
                self.dst.display()
            );
        }

        // Register a progress bar for this task and size it in bytes.
        let total_bytes: u64 = files_to_copy.iter().map(|(_, size)| *size).sum();
        let bar = mp.add(ProgressBar::new(total_bytes));
        bar.set_style(
            ProgressStyle::with_template(
                "{prefix} [{elapsed_precise}/{eta}] {bar:40.cyan/blue} {bytes}/{total_bytes} {msg}",
            )
            .expect("valid progress bar template"),
        );
        bar.set_prefix(self.name.clone());

        // Clone `src`, `dst` and the bar so the copy thread can use them.
        let src = self.src.clone();
        let dst = self.dst.clone();
        let verify = self.verify;
        let bar = bar.clone();

        Ok(thread::spawn(move || {
            // Copy the files that need to be copied, reporting progress to the bar.
            let mut result = copy_file_list(&src, &dst, &files_to_copy, &bar, || {
                cancel.load(Ordering::Relaxed)
            });

            // Verify the destination files after copying, and retry any that
            // are missing or differ from their source. A cancelled run skips
            // verification and does not retry any files.
            if verify && !files_to_copy.is_empty() && !cancel.load(Ordering::Relaxed) {
                bar.println(format!("Verifying files in {}...", dst.display()));
                let mut retry_list: Vec<(PathBuf, u64)> = Vec::new();
                for (src_path, size) in &files_to_copy {
                    // Stop verifying once a cancellation was requested.
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let dst_path = dst.join(src_path);
                    match files_differ(&src.join(src_path), &dst_path) {
                        Ok(false) => {}
                        Ok(true) => {
                            bar.println(format!(
                                "Verification failed: \"{}\" differs from its copy in \"{}\", adding to the retry list...",
                                src_path.display(),
                                dst.display()
                            ));
                            retry_list.push((src_path.clone(), *size));
                        }
                        // A missing destination copy means the original copy
                        // failed, so retry it as well.
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {
                            bar.println(format!(
                                "Verification failed: \"{}\" is missing from \"{}\", adding to the retry list...",
                                src_path.display(),
                                dst.display()
                            ));
                            retry_list.push((src_path.clone(), *size));
                        }
                        // Any other comparison error is reported as a failed
                        // file, without aborting verification of the rest.
                        Err(error) => {
                            warn!(
                                "Failed to verify \"{}\" against \"{}\": {error}",
                                src_path.display(),
                                dst_path.display()
                            );
                            if let Ok(failures) = &mut result {
                                failures.push((src.join(src_path), error.to_string()));
                            }
                        }
                    }
                }
                if !retry_list.is_empty() && !cancel.load(Ordering::Relaxed) {
                    let total_bytes: u64 = retry_list.iter().map(|(_, size)| *size).sum();
                    bar.set_prefix(format!("Retrying {}", bar.prefix()));
                    bar.set_position(0);
                    bar.set_length(total_bytes);
                    match copy_file_list(&src, &dst, &retry_list, &bar, || {
                        cancel.load(Ordering::Relaxed)
                    }) {
                        Ok(mut retried_failures) => {
                            if let Ok(failures) = &mut result {
                                // Retried files are now reported by the retry
                                // result, so drop their original failure entries.
                                failures.retain(|(path, _)| {
                                    !retry_list.iter().any(|(rel, _)| src.join(rel) == *path)
                                });
                                failures.append(&mut retried_failures);
                            }
                        }
                        // A retry error (for example, failing to create a
                        // directory) aborts the task.
                        Err(error) => {
                            if result.is_ok() {
                                result = Err(error);
                            }
                        }
                    }
                }
            }

            // Mark the bar as abandoned, not completed, when the task was
            // cancelled so the display does not imply that it finished.
            let cancelled = cancel.load(Ordering::Relaxed);
            if cancelled {
                bar.abandon();
            } else {
                bar.finish();
            }
            result.map(|failures| TaskOutcome {
                failures,
                cancelled,
            })
        }))
    }
    /// Perform a dry run of this task, returning the absolute paths of every source.
    fn dry_run(&self) -> io::Result<Vec<PathBuf>> {
        // Determine which files to copy.
        let files_to_copy = self.compute_files_to_copy()?;
        let paths: Vec<PathBuf> = files_to_copy
            .into_iter()
            .map(|(path, _size)| self.src.join(path))
            .collect();

        Ok(paths)
    }
}

impl TasksList {
    /// Schedule every task on its own background thread and return the
    /// [`thread::JoinHandle`]s so the caller can wait for them to finish.
    ///
    /// Returns the scheduled handles, any scheduling errors, and the number of
    /// tasks that were skipped because cancellation was requested before they
    /// could start.
    ///
    /// Each handle resolves to a [`TaskOutcome`] describing the files that
    /// failed to copy and whether the task was cancelled. Each task registers
    /// its own [`ProgressBar`] under `mp`, which the caller uses to render all
    /// bars together.
    ///
    /// The same `cancel` flag is shared with every task thread; setting it to
    /// `true` makes each running task stop after its current file. Tasks that
    /// have not started yet are skipped and included in the returned skip
    /// count.
    ///
    /// A task whose source or destination directory is missing or is not a
    /// directory is skipped with a message; any other scheduling failure is
    /// collected into the returned error list. The remaining tasks still run
    /// unless a cancellation was requested.
    pub fn run(
        &self,
        mp: &MultiProgress,
        cancel: Arc<AtomicBool>,
    ) -> (Vec<CopyThreadJoinHandle>, Vec<io::Error>, usize) {
        let mut join_handles = Vec::new();
        let mut errors = Vec::new();
        let mut skipped_by_cancel = 0usize;

        for task in &self.tasks {
            if cancel.load(Ordering::Relaxed) {
                skipped_by_cancel += 1;
                info!(
                    "Task \"{}\" skipped because a cancellation was requested",
                    task.name
                );
                let _ = mp.println(format!(
                    "Task \"{}\" skipped because a cancellation was requested",
                    task.name
                ));
                continue;
            }

            if task.directories_exist() {
                info!("Starting task \"{}\"...", task.name);
                let _ = mp.println(format!("Starting task \"{}\"", task.name));
                let task_cancel = Arc::clone(&cancel);
                match task.run(mp, task_cancel) {
                    Ok(join_handle) => {
                        info!("Task \"{}\" scheduled on a background thread", task.name);
                        join_handles.push(join_handle);
                    }
                    Err(e) => {
                        warn!("Task \"{}\" failed to start: {e}", task.name);
                        errors.push(e);
                    }
                }
            } else {
                info!(
                    "At least one folder for task \"{}\" is missing or not a directory, skipping...",
                    task.name
                );
                let _ = mp.println(format!(
                    "At least one folder for task \"{}\" is missing or not a directory, skipping...",
                    task.name
                ));
            }
        }

        (join_handles, errors, skipped_by_cancel)
    }
    /// Perform a dry run of every task in `self`, printing the results to `out`.
    ///
    /// Returns the number of tasks whose scan failed. Tasks skipped because a
    /// directory is missing or is not a directory are not counted.
    pub fn dry_run(&self, out: &mut impl Write) -> usize {
        let mut failures = 0;

        for task in &self.tasks {
            if task.directories_exist() {
                info!("Dry run for task \"{}\"...", task.name);
                writeln!(out, "Dry run for task \"{}\"...", task.name).unwrap();
                match task.dry_run() {
                    Ok(paths) => {
                        info!(
                            "Task \"{}\" dry run found {} file(s) to copy",
                            task.name,
                            paths.len()
                        );
                        writeln!(
                            out,
                            "Task \"{}\" dry run found {} file(s) to copy:",
                            task.name,
                            paths.len()
                        )
                        .unwrap();
                        for path in paths {
                            writeln!(out, "    \"{}\"", path.display()).unwrap();
                        }
                    }
                    Err(e) => {
                        failures += 1;
                        warn!("Task \"{}\" dry run failed: {e}", task.name);
                        writeln!(out, "Task \"{}\" dry run failed: {e}", task.name).unwrap();
                    }
                }
            } else {
                info!(
                    "At least one folder for task \"{}\" is missing or not a directory, skipping dry run...",
                    task.name
                );
                writeln!(
                    out,
                    "At least one folder for task \"{}\" is missing or not a directory, skipping dry run...",
                    task.name
                ).unwrap();
            }
        }

        failures
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use indicatif::ProgressDrawTarget;

    use super::*;

    /// Build a unique, per-test directory under the system temp directory that
    /// is safe to write to and clean up afterwards.
    fn temp_dir(test_name: &str) -> PathBuf {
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
    fn write_file(path: &Path, contents: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    /// Build a [`Task`] pointing at the given source and destination paths,
    /// with content scanning enabled.
    fn task(name: &str, src: &Path, dst: &Path) -> Task {
        task_with_scan_contents(name, src, dst, true)
    }

    /// Build a [`Task`] pointing at the given source and destination paths,
    /// with content scanning set explicitly.
    fn task_with_scan_contents(name: &str, src: &Path, dst: &Path, scan_contents: bool) -> Task {
        Task {
            name: name.to_string(),
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            scan_contents,
            verify: false,
        }
    }

    /// Build a [`Task`] with both content scanning and post-copy verification
    /// enabled.
    fn verified_task(name: &str, src: &Path, dst: &Path) -> Task {
        Task {
            name: name.to_string(),
            src: src.to_path_buf(),
            dst: dst.to_path_buf(),
            scan_contents: true,
            verify: true,
        }
    }

    /// A [`MultiProgress`] whose bars never render, keeping test output clean.
    fn hidden_multi_progress() -> MultiProgress {
        MultiProgress::with_draw_target(ProgressDrawTarget::hidden())
    }

    /// A cancellation flag that has not been set.
    fn not_cancelled() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    /// A cancellation flag that has already been set.
    fn cancelled() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(true))
    }

    #[test]
    fn compute_files_to_copy_copies_missing_files() {
        let dir = temp_dir("compute_missing");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"a");
        fs::create_dir_all(&dst).unwrap();

        let to_copy = task("t", &src, &dst).compute_files_to_copy().unwrap();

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

        let to_copy = task("t", &src, &dst).compute_files_to_copy().unwrap();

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
            .compute_files_to_copy()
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

        let to_copy = task("t", &src, &dst).compute_files_to_copy().unwrap();

        assert!(to_copy.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compute_files_to_copy_returns_empty_when_src_missing() {
        let dir = temp_dir("compute_src_missing");
        let dst = dir.join("dst");
        fs::create_dir_all(&dst).unwrap();

        let to_copy = task("t", &dir.join("src"), &dst)
            .compute_files_to_copy()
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
            .compute_files_to_copy()
            .unwrap();
        assert_eq!(to_copy, vec![(PathBuf::from("a.txt"), 1)]);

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

        let to_copy = task("t", &src, &dst).compute_files_to_copy().unwrap();

        assert_eq!(to_copy, vec![(PathBuf::from("visible.txt"), 7)]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn validate_rejects_relative_src() {
        let root = temp_dir("validate_relative_src");
        let t = task(
            "t",
            Path::new("photos"),
            &root.join("backup").join("photos"),
        );
        assert!(t.validate().is_err());
    }

    #[test]
    fn validate_rejects_relative_dst() {
        let root = temp_dir("validate_relative_dst");
        let t = task(
            "t",
            &root.join("home").join("user").join("photos"),
            Path::new("backup"),
        );
        assert!(t.validate().is_err());
    }

    #[test]
    fn validate_rejects_src_with_parent_dir() {
        let root = temp_dir("validate_src_parent_dir");
        let t = task(
            "t",
            &root
                .join("home")
                .join("user")
                .join("photos")
                .join("..")
                .join("other"),
            &root.join("backup").join("photos"),
        );
        assert!(t.validate().is_err());
    }

    #[test]
    fn validate_rejects_dst_with_parent_dir() {
        let root = temp_dir("validate_dst_parent_dir");
        let t = task(
            "t",
            &root.join("home").join("user").join("photos"),
            &root.join("backup").join("..").join("photos"),
        );
        assert!(t.validate().is_err());
    }

    #[test]
    fn validate_rejects_identical_paths() {
        let root = temp_dir("validate_identical");
        let path = root.join("home").join("user").join("photos");
        let t = task("t", &path, &path);
        assert!(t.validate().is_err());
    }

    #[test]
    fn validate_rejects_dst_nested_in_src() {
        let root = temp_dir("validate_dst_nested");
        let src = root.join("home").join("user").join("photos");
        let t = task("t", &src, &src.join("backup"));
        assert!(t.validate().is_err());
    }

    #[test]
    fn validate_rejects_src_nested_in_dst() {
        let root = temp_dir("validate_src_nested");
        let dst = root.join("home").join("user").join("photos");
        let t = task("t", &dst.join("sub"), &dst);
        assert!(t.validate().is_err());
    }

    #[test]
    fn validate_accepts_sibling_paths() {
        let root = temp_dir("validate_siblings");
        let t = task(
            "t",
            &root.join("home").join("user").join("photos"),
            &root.join("backup").join("photos"),
        );
        assert!(t.validate().is_ok());
    }

    #[test]
    fn validate_rejects_src_that_is_a_file() {
        let root = temp_dir("validate_src_file");
        let src = root.join("not_a_dir");
        write_file(&src, b"x");

        let t = task("t", &src, &root.join("backup"));
        assert!(t.validate().is_err());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn validate_rejects_dst_that_is_a_file() {
        let root = temp_dir("validate_dst_file");
        let dst = root.join("not_a_dir");
        write_file(&dst, b"x");

        let t = task("t", &root.join("photos"), &dst);
        assert!(t.validate().is_err());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn validate_accepts_missing_directories() {
        let root = temp_dir("validate_missing_dirs");
        fs::create_dir_all(&root).unwrap();

        // Missing paths are allowed so a task on an unmounted drive can be
        // skipped at run time instead of rejecting the whole config.
        let t = task("t", &root.join("photos"), &root.join("backup"));
        assert!(t.validate().is_ok());

        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn validate_rejects_nesting_through_symlink() {
        let dir = temp_dir("validate_symlink");
        let src = dir.join("src");
        let link = dir.join("link");
        fs::create_dir_all(src.join("backup")).unwrap();
        std::os::unix::fs::symlink(&src, &link).unwrap();

        // `link` points at `src`, so `link/backup` is nested inside `src` even
        // though the paths do not look related before canonicalization.
        let t = task("t", &src, &link.join("backup"));
        assert!(t.validate().is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn directories_exist_requires_both_directories() {
        let dir = temp_dir("dirs_exist");
        let src = dir.join("src");
        let dst = dir.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        let src_file = dir.join("src_file");
        let dst_file = dir.join("dst_file");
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
        assert!(!task("t", &src_file, &dst).directories_exist());
        assert!(!task("t", &src, &dst_file).directories_exist());
        assert!(!task("t", &src_file, &dst_file).directories_exist());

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

    #[test]
    fn run_copies_files() {
        let dir = temp_dir("run_copies");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"hello");
        fs::create_dir_all(&dst).unwrap();

        let mp = hidden_multi_progress();
        let handle = task("t", &src, &dst).run(&mp, not_cancelled()).unwrap();
        let outcome = handle.join().unwrap().unwrap();

        assert!(!outcome.cancelled);
        assert!(outcome.failures.is_empty());
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"hello");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn run_with_verify_copies_files() {
        let dir = temp_dir("run_verify");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"hello");
        write_file(&src.join("sub").join("b.txt"), b"world");
        fs::create_dir_all(&dst).unwrap();

        let mp = hidden_multi_progress();
        let handle = verified_task("t", &src, &dst)
            .run(&mp, not_cancelled())
            .unwrap();
        let outcome = handle.join().unwrap().unwrap();

        assert!(!outcome.cancelled);
        assert!(outcome.failures.is_empty());

        // Verification runs after the copy and leaves identical files in place.
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"hello");
        assert_eq!(fs::read(dst.join("sub").join("b.txt")).unwrap(), b"world");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn run_stops_without_copying_when_cancelled() {
        let dir = temp_dir("run_cancelled");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"hello");
        fs::create_dir_all(&dst).unwrap();

        let mp = hidden_multi_progress();
        let handle = task("t", &src, &dst).run(&mp, cancelled()).unwrap();
        let outcome = handle.join().unwrap().unwrap();

        // The cancellation was observed before the first file, so nothing was
        // copied and no copy failures were reported.
        assert!(outcome.cancelled);
        assert!(outcome.failures.is_empty());
        assert!(!dst.join("a.txt").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn run_skips_verification_when_cancelled() {
        let dir = temp_dir("run_cancelled_verify");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"hello");
        fs::create_dir_all(&dst).unwrap();

        let mp = hidden_multi_progress();
        let handle = verified_task("t", &src, &dst)
            .run(&mp, cancelled())
            .unwrap();
        let outcome = handle.join().unwrap().unwrap();

        // Cancellation must not be undone by the verification/retry pass: the
        // un-copied file stays absent and is not reported as a failed file.
        assert!(outcome.cancelled);
        assert!(outcome.failures.is_empty());
        assert!(!dst.join("a.txt").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tasks_list_run_skips_all_tasks_when_cancelled() {
        let dir = temp_dir("run_list_cancel");
        let src1 = dir.join("src1");
        let dst1 = dir.join("dst1");
        let src2 = dir.join("src2");
        let dst2 = dir.join("dst2");
        write_file(&src1.join("a.txt"), b"a");
        write_file(&src2.join("b.txt"), b"b");
        fs::create_dir_all(&dst1).unwrap();
        fs::create_dir_all(&dst2).unwrap();

        let tasks = TasksList {
            tasks: vec![task("t1", &src1, &dst1), task("t2", &src2, &dst2)],
        };

        let mp = hidden_multi_progress();
        let (handles, errors, skipped_by_cancel) = tasks.run(&mp, cancelled());

        // Tasks that have not started are skipped rather than scheduled, and
        // the caller is told how many were skipped so it can report the run as
        // cancelled.
        assert!(handles.is_empty());
        assert!(errors.is_empty());
        assert_eq!(skipped_by_cancel, 2);
        assert!(!dst1.join("a.txt").exists());
        assert!(!dst2.join("b.txt").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tasks_list_run_runs_all_tasks() {
        let dir = temp_dir("run_list");
        let src1 = dir.join("src1");
        let dst1 = dir.join("dst1");
        let src2 = dir.join("src2");
        let dst2 = dir.join("dst2");
        write_file(&src1.join("a.txt"), b"a");
        write_file(&src2.join("b.txt"), b"b");
        fs::create_dir_all(&dst1).unwrap();
        fs::create_dir_all(&dst2).unwrap();

        let tasks = TasksList {
            tasks: vec![task("t1", &src1, &dst1), task("t2", &src2, &dst2)],
        };

        let mp = hidden_multi_progress();
        let (handles, errors, skipped_by_cancel) = tasks.run(&mp, not_cancelled());

        assert!(errors.is_empty());
        assert_eq!(skipped_by_cancel, 0);
        assert_eq!(handles.len(), 2);
        for handle in handles {
            let outcome = handle.join().unwrap().unwrap();
            assert!(!outcome.cancelled);
            assert!(outcome.failures.is_empty());
        }

        assert_eq!(fs::read(dst1.join("a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(dst2.join("b.txt")).unwrap(), b"b");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tasks_list_run_skips_tasks_with_missing_directories() {
        let dir = temp_dir("run_list_skip");
        fs::create_dir_all(&dir).unwrap();

        let tasks = TasksList {
            tasks: vec![task("t", &dir.join("missing"), &dir.join("dst"))],
        };

        let mp = hidden_multi_progress();
        let (handles, errors, skipped_by_cancel) = tasks.run(&mp, not_cancelled());

        // A task whose source directory is missing is skipped, not reported as
        // an error, so neither a handle nor a startup error is produced.
        assert!(handles.is_empty());
        assert!(errors.is_empty());
        assert_eq!(skipped_by_cancel, 0);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tasks_list_run_runs_remaining_tasks_when_one_is_skipped() {
        let dir = temp_dir("run_list_mixed");
        let good_src = dir.join("good_src");
        let good_dst = dir.join("good_dst");
        write_file(&good_src.join("a.txt"), b"a");
        fs::create_dir_all(&good_dst).unwrap();

        let tasks = TasksList {
            tasks: vec![
                // This task's source directory is missing, so it is skipped.
                task("skipped", &dir.join("missing"), &dir.join("dst")),
                task("good", &good_src, &good_dst),
            ],
        };

        let mp = hidden_multi_progress();
        let (handles, errors, skipped_by_cancel) = tasks.run(&mp, not_cancelled());

        // The skipped task produces no error, and the remaining task still runs.
        assert!(errors.is_empty());
        assert_eq!(skipped_by_cancel, 0);
        assert_eq!(handles.len(), 1);
        for handle in handles {
            handle.join().unwrap().unwrap();
        }

        assert_eq!(fs::read(good_dst.join("a.txt")).unwrap(), b"a");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dry_run_returns_absolute_paths_of_files_to_copy() {
        let dir = temp_dir("dry_run_files");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("missing.txt"), b"new");
        write_file(&src.join("same.txt"), b"same");
        write_file(&dst.join("same.txt"), b"same");
        write_file(&dst.join("extra.txt"), b"extra");

        let paths = task("t", &src, &dst).dry_run().unwrap();

        // Only files that would be copied are reported, as absolute source
        // paths. Files that are already up to date and destination-only files
        // are omitted.
        assert_eq!(paths, vec![src.join("missing.txt")]);
        // A dry run must not modify the destination.
        assert!(!dst.join("missing.txt").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dry_run_honors_scan_contents() {
        let dir = temp_dir("dry_run_scan_contents");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("changed.txt"), b"new content");
        write_file(&dst.join("changed.txt"), b"old");

        // With content scanning disabled, the differing file is left alone, so
        // there is nothing for the dry run to report.
        let paths = task_with_scan_contents("t", &src, &dst, false)
            .dry_run()
            .unwrap();
        assert!(paths.is_empty());

        // With content scanning enabled, the differing file is reported.
        let paths = task("t", &src, &dst).dry_run().unwrap();
        assert_eq!(paths, vec![src.join("changed.txt")]);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tasks_list_dry_run_reports_files_to_copy() {
        let dir = temp_dir("dry_run_list");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"a");
        fs::create_dir_all(&dst).unwrap();

        let tasks = TasksList {
            tasks: vec![task("t", &src, &dst)],
        };

        let mut out = Vec::new();
        let failures = tasks.dry_run(&mut out);
        let output = String::from_utf8(out).unwrap();

        assert_eq!(failures, 0);
        assert!(output.contains("Dry run for task \"t\"..."));
        assert!(output.contains("Task \"t\" dry run found 1 file(s) to copy:"));
        assert!(output.contains(&src.join("a.txt").display().to_string()));
        // The dry run only prints; nothing is copied.
        assert!(!dst.join("a.txt").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tasks_list_dry_run_skips_tasks_with_missing_directories() {
        let dir = temp_dir("dry_run_list_skip");
        fs::create_dir_all(&dir).unwrap();

        let tasks = TasksList {
            tasks: vec![task("t", &dir.join("missing"), &dir.join("dst"))],
        };

        let mut out = Vec::new();
        let failures = tasks.dry_run(&mut out);
        let output = String::from_utf8(out).unwrap();

        // Skipped tasks are not scan failures.
        assert_eq!(failures, 0);
        assert!(output.contains("skipping dry run"));
        assert!(!output.contains("found"));

        fs::remove_dir_all(&dir).unwrap();
    }
}
