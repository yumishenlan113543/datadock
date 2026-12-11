use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};

use super::file_utils::{FailedFiles, collect_files, copy_file_list, files_differ};

/// The result of running a [`Task`].
pub struct TaskOutcome {
    /// Files that failed to copy or verify.
    pub failed_files: FailedFiles,
    /// Whether a cancellation was requested before the task finished.
    pub cancelled: bool,
}

/// The combined result of running every task in a [`TasksList`].
pub struct TaskListOutcome {
    /// Number of tasks that finished without a task-level error or cancellation.
    pub succeeded: usize,
    /// Number of tasks that failed with an error or panic. Cancelled and
    /// skipped tasks are counted separately in [`Self::cancelled`].
    pub failed: usize,
    /// Number of tasks that were stopped or skipped because a cancellation was
    /// requested.
    pub cancelled: usize,
    /// Files that failed to copy or verify across all tasks.
    pub failed_files: FailedFiles,
    /// Errors that aborted a task, each prefixed with the task name in the form
    /// ``Task `name`: ...``.
    pub copy_errors: Vec<io::Error>,
    /// Panics reported by task threads, paired with the task name.
    pub thread_panics: Vec<(String, Box<dyn std::any::Any + Send + 'static>)>,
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

impl TaskListOutcome {
    /// Create an empty outcome, ready to record task results.
    fn new() -> Self {
        Self {
            succeeded: 0,
            failed: 0,
            cancelled: 0,
            failed_files: Vec::new(),
            copy_errors: Vec::new(),
            thread_panics: Vec::new(),
        }
    }

    /// Record the result of one task thread.
    fn record(&mut self, name: &str, result: thread::Result<io::Result<TaskOutcome>>) {
        match result {
            Ok(Ok(outcome)) => {
                // The thread finished and the internal logic executed successfully.
                self.failed_files.extend(outcome.failed_files);
                if outcome.cancelled {
                    self.cancelled += 1;
                } else {
                    self.succeeded += 1;
                }
            }
            Ok(Err(error)) => {
                // The thread finished but the internal logic failed.
                self.copy_errors.push(io::Error::new(
                    error.kind(),
                    format!("Task `{name}`: {error}"),
                ));
                self.failed += 1;
            }
            Err(panic) => {
                // The thread panicked.
                self.thread_panics.push((name.to_owned(), panic));
                self.failed += 1;
            }
        }
    }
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
        info!("Task `{}`: computing files to copy...", self.name);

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
    /// Compute the files to copy and copy them, reporting progress to `bar`.
    ///
    /// Returns a [`TaskOutcome`] describing the failed files and whether the
    /// task was cancelled, or an error if a source file cannot be inspected
    /// while building the list, or while creating a destination directory. When
    /// `verify` is enabled, a file that cannot be compared after copying is
    /// also reported as a failed file.
    ///
    /// Copying stops when `cancel` becomes `true`: the file currently being
    /// copied is finished, verification is skipped, and the outcome reports
    /// `cancelled`.
    fn run(&self, bar: ProgressBar, cancel: Arc<AtomicBool>) -> io::Result<TaskOutcome> {
        // Style the bar and show what the task is doing while its file list is
        // computed. The caller registered `bar`, so abandon it on failure
        // instead of leaving it displayed as unfinished.
        bar.set_style(
            ProgressStyle::with_template(
                "{prefix} [{elapsed_precise}/{eta}] {bar:40.cyan/blue} {bytes}/{total_bytes} {msg}",
            )
            .expect("valid progress bar template"),
        );
        bar.set_prefix(self.name.clone());
        bar.set_message("scanning files to copy...");

        // Determine which files to copy.
        let files_to_copy = match self.compute_files_to_copy() {
            Ok(files) => files,
            Err(error) => {
                bar.abandon();
                return Err(error);
            }
        };
        if files_to_copy.is_empty() {
            info!(
                "Task `{}`: nothing to copy from \"{}\" (destination is up to date)",
                self.name,
                self.src.display()
            );
        } else {
            info!(
                "Task `{}`: {} file(s) to copy from \"{}\" to \"{}\"",
                self.name,
                files_to_copy.len(),
                self.src.display(),
                self.dst.display()
            );
        }

        // Size the bar in bytes now that the file list is known.
        bar.set_length(files_to_copy.iter().map(|(_, size)| *size).sum());

        // Copy the files that need to be copied, reporting progress to the bar.
        let mut result = copy_file_list(&self.src, &self.dst, &files_to_copy, &bar, || {
            cancel.load(Ordering::Relaxed)
        });

        // Verify the destination files after copying, and retry any that
        // are missing or differ from their source. A cancelled run skips
        // verification and does not retry any files.
        if self.verify && !files_to_copy.is_empty() && !cancel.load(Ordering::Relaxed) {
            bar.println(format!("Verifying files in {}...", self.dst.display()));
            let mut retry_list: Vec<(PathBuf, u64)> = Vec::new();
            for (src_path, size) in &files_to_copy {
                // Stop verifying once a cancellation was requested.
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                let dst_path = self.dst.join(src_path);
                match files_differ(&self.src.join(src_path), &dst_path) {
                    Ok(false) => {}
                    Ok(true) => {
                        bar.println(format!(
                                "Verification failed: \"{}\" differs from its copy in \"{}\", adding to the retry list...",
                                src_path.display(),
                                self.dst.display()
                            ));
                        retry_list.push((src_path.clone(), *size));
                    }
                    // A missing destination copy means the original copy
                    // failed, so retry it as well.
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        bar.println(format!(
                                "Verification failed: \"{}\" is missing from \"{}\", adding to the retry list...",
                                src_path.display(),
                                self.dst.display()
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
                            failures.push((self.src.join(src_path), error.to_string()));
                        }
                    }
                }
            }
            if !retry_list.is_empty() && !cancel.load(Ordering::Relaxed) {
                let total_bytes: u64 = retry_list.iter().map(|(_, size)| *size).sum();
                bar.set_prefix(format!("Retrying {}", bar.prefix()));
                bar.set_position(0);
                bar.set_length(total_bytes);
                match copy_file_list(&self.src, &self.dst, &retry_list, &bar, || {
                    cancel.load(Ordering::Relaxed)
                }) {
                    Ok(mut retried_failures) => {
                        if let Ok(failures) = &mut result {
                            // Retried files are now reported by the retry
                            // result, so drop their original failure entries.
                            failures.retain(|(path, _)| {
                                !retry_list
                                    .iter()
                                    .any(|(rel, _)| self.src.join(rel) == *path)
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
            failed_files: failures,
            cancelled,
        })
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
    /// Group the tasks into layers that can run in parallel.
    ///
    /// A task must run after every task whose destination is its source, so
    /// files copied by the earlier task are available to the later one. Each
    /// inner vector contains references to tasks with no dependency on one
    /// another; the outer vector is ordered from the first layer to run to the
    /// last, so a task's dependencies always appear in an earlier layer.
    ///
    /// Tasks keep their configured order within a layer.
    ///
    /// Task lists are validated to be acyclic before being saved or loaded. If
    /// this is called on a cyclic list anyway, the tasks that cannot be ordered
    /// are returned together in one final layer so none are silently dropped.
    fn build_running_list(&self) -> Vec<Vec<&Task>> {
        let task_count = self.tasks.len();

        // Build a dependency graph: an edge from `i` to `j` means task `i`
        // writes to the directory task `j` reads from, so `i` must run first.
        let mut indegree = vec![0usize; task_count];
        let mut dependents = vec![Vec::new(); task_count];
        for (i, task) in self.tasks.iter().enumerate() {
            for (j, other) in self.tasks.iter().enumerate() {
                if i != j && task.dst() == other.src() {
                    dependents[i].push(j);
                    indegree[j] += 1;
                }
            }
        }

        let mut running_list = Vec::new();
        let mut completed = vec![false; task_count];
        let mut remaining = task_count;

        // Repeatedly take every task whose dependencies have all completed.
        // Those tasks form one layer and can be run in parallel.
        while remaining > 0 {
            let ready: Vec<usize> = (0..task_count)
                .filter(|&index| !completed[index] && indegree[index] == 0)
                .collect();

            if ready.is_empty() {
                // Only a cycle can leave tasks without a ready node.
                running_list.push(
                    (0..task_count)
                        .filter(|&index| !completed[index])
                        .map(|index| &self.tasks[index])
                        .collect(),
                );
                break;
            }

            for &index in &ready {
                completed[index] = true;
                for &dependent in &dependents[index] {
                    indegree[dependent] -= 1;
                }
            }
            remaining -= ready.len();

            running_list.push(ready.into_iter().map(|index| &self.tasks[index]).collect());
        }

        running_list
    }
    /// Run the tasks layer by layer, waiting for each layer to finish before
    /// starting the next one, and combine their results into a
    /// [`TaskListOutcome`].
    ///
    /// The layers come from [`TasksList::build_running_list`], so a task whose
    /// source is another task's destination runs only after that earlier task
    /// has finished. Tasks within one layer run in parallel.
    ///
    /// One [`ProgressBar`] is added to `mp` per started task, and the bars for
    /// all running tasks are rendered together.
    ///
    /// The same `cancel` flag is shared with every task thread; setting it to
    /// `true` makes each running task stop after its current file. Tasks that
    /// have not started yet are skipped and counted in the returned
    /// [`TaskListOutcome::cancelled`].
    ///
    /// A task whose source or destination directory is missing or is not a
    /// directory is skipped with a message; errors from planning or copying a
    /// task are collected into the returned outcome. The remaining tasks still
    /// run unless a cancellation was requested.
    pub fn run(&self, mp: &MultiProgress, cancel: Arc<AtomicBool>) -> TaskListOutcome {
        let mut outcome = TaskListOutcome::new();

        thread::scope(|scope| {
            for layer in self.build_running_list() {
                let mut join_handles = Vec::new();

                for task in layer {
                    if cancel.load(Ordering::Relaxed) {
                        outcome.cancelled += 1;
                        info!(
                            "Task `{}`: skipped because a cancellation was requested",
                            task.name
                        );
                        let _ = mp.println(format!(
                            "Task `{}`: skipped because a cancellation was requested",
                            task.name
                        ));
                        continue;
                    }

                    if task.directories_exist() {
                        info!("Task `{}`: starting...", task.name);
                        let _ = mp.println(format!("Task `{}`: starting...", task.name));
                        let bar = mp.add(ProgressBar::new(0));
                        let task_cancel = Arc::clone(&cancel);
                        join_handles.push((
                            task.name.clone(),
                            scope.spawn(move || task.run(bar, task_cancel)),
                        ));
                    } else {
                        info!(
                            "Task `{}`: at least one folder is missing or not a directory, skipping...",
                            task.name
                        );
                        let _ = mp.println(format!(
                            "Task `{}`: at least one folder is missing or not a directory, skipping...",
                            task.name
                        ));
                    }
                }

                // Wait for the whole layer before starting dependent tasks.
                for (name, handle) in join_handles {
                    outcome.record(&name, handle.join());
                }
            }
        });

        outcome
    }
    /// Perform a dry run of every task in `self`, printing the results to `out`.
    ///
    /// Returns the number of tasks whose scan failed. Tasks skipped because a
    /// directory is missing or is not a directory are not counted.
    pub fn dry_run(&self, out: &mut impl Write) -> usize {
        let mut failures = 0;

        for task in &self.tasks {
            if task.directories_exist() {
                info!("Task `{}`: dry run...", task.name);
                writeln!(out, "Task `{}`: dry run...", task.name).unwrap();
                match task.dry_run() {
                    Ok(paths) => {
                        info!(
                            "Task `{}`: dry run found {} file(s) to copy",
                            task.name,
                            paths.len()
                        );
                        writeln!(
                            out,
                            "Task `{}`: dry run found {} file(s) to copy:",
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
                        warn!("Task `{}`: dry run failed: {e}", task.name);
                        writeln!(out, "Task `{}`: dry run failed: {e}", task.name).unwrap();
                    }
                }
            } else {
                info!(
                    "Task `{}`: at least one folder is missing or not a directory, skipping dry run...",
                    task.name
                );
                writeln!(
                    out,
                    "Task `{}`: at least one folder is missing or not a directory, skipping dry run...",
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

    /// Run `task` on a hidden progress bar.
    fn run_task(task: &Task, cancel: Arc<AtomicBool>) -> io::Result<TaskOutcome> {
        let mp = hidden_multi_progress();
        task.run(mp.add(ProgressBar::new(0)), cancel)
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

    /// Extract the task names from each layer, for concise assertions.
    fn layer_names<'a>(layers: &[Vec<&'a Task>]) -> Vec<Vec<&'a str>> {
        layers
            .iter()
            .map(|layer| layer.iter().map(|task| task.name()).collect())
            .collect()
    }

    #[test]
    fn build_running_list_returns_no_layers_for_no_tasks() {
        let list = TasksList::default();
        assert!(list.build_running_list().is_empty());
    }

    #[test]
    fn build_running_list_puts_independent_tasks_in_one_layer() {
        let dir = temp_dir("build_running_list_independent");
        let list = TasksList {
            tasks: vec![
                task("a", &dir.join("a"), &dir.join("out_a")),
                task("b", &dir.join("b"), &dir.join("out_b")),
                task("c", &dir.join("c"), &dir.join("out_c")),
            ],
        };

        let layers = list.build_running_list();

        assert_eq!(layer_names(&layers), vec![vec!["a", "b", "c"]]);
    }

    #[test]
    fn build_running_list_orders_tasks_by_destination_and_source() {
        let dir = temp_dir("build_running_list_example");
        let list = TasksList {
            tasks: vec![
                task("a", &dir.join("a"), &dir.join("b")),
                task("b", &dir.join("c"), &dir.join("d")),
                task("c", &dir.join("b"), &dir.join("e")),
            ],
        };

        let layers = list.build_running_list();

        // `a` and `b` do not depend on each other, while `c` reads the
        // destination of `a`, so it must run in the next layer.
        assert_eq!(layer_names(&layers), vec![vec!["a", "b"], vec!["c"]]);
    }

    #[test]
    fn build_running_list_orders_a_chain_from_start_to_end() {
        let dir = temp_dir("build_running_list_chain");
        let list = TasksList {
            tasks: vec![
                task("a", &dir.join("a"), &dir.join("b")),
                task("b", &dir.join("b"), &dir.join("c")),
                task("c", &dir.join("c"), &dir.join("d")),
            ],
        };

        let layers = list.build_running_list();

        assert_eq!(layer_names(&layers), vec![vec!["a"], vec!["b"], vec!["c"]]);
    }

    #[test]
    fn build_running_list_groups_a_diamond_into_parallel_layers() {
        let dir = temp_dir("build_running_list_diamond");
        let shared = dir.join("shared");
        let list = TasksList {
            tasks: vec![
                task("a", &dir.join("a"), &shared),
                task("b", &shared, &dir.join("b")),
                task("c", &shared, &dir.join("c")),
                task("d", &dir.join("b"), &dir.join("d")),
            ],
        };

        let layers = list.build_running_list();

        // `b` and `c` both read `a`'s destination and can run together; `d`
        // reads `b`'s destination, so it must wait for both.
        assert_eq!(
            layer_names(&layers),
            vec![vec!["a"], vec!["b", "c"], vec!["d"]]
        );
    }

    #[test]
    fn build_running_list_keeps_tasks_from_a_cycle() {
        let dir = temp_dir("build_running_list_cycle");
        let list = TasksList {
            tasks: vec![
                task("a", &dir.join("a"), &dir.join("b")),
                task("b", &dir.join("b"), &dir.join("a")),
            ],
        };

        let layers = list.build_running_list();

        // A cycle cannot be ordered, but no task is dropped.
        assert_eq!(layer_names(&layers), vec![vec!["a", "b"]]);
    }

    #[test]
    fn run_copies_files() {
        let dir = temp_dir("run_copies");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"hello");
        fs::create_dir_all(&dst).unwrap();

        let outcome = run_task(&task("t", &src, &dst), not_cancelled()).unwrap();

        assert!(!outcome.cancelled);
        assert!(outcome.failed_files.is_empty());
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

        let outcome = run_task(&verified_task("t", &src, &dst), not_cancelled()).unwrap();

        assert!(!outcome.cancelled);
        assert!(outcome.failed_files.is_empty());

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

        let outcome = run_task(&task("t", &src, &dst), cancelled()).unwrap();

        // The cancellation was observed before the first file, so nothing was
        // copied and no copy failures were reported.
        assert!(outcome.cancelled);
        assert!(outcome.failed_files.is_empty());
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

        let outcome = run_task(&verified_task("t", &src, &dst), cancelled()).unwrap();

        // Cancellation must not be undone by the verification/retry pass: the
        // un-copied file stays absent and is not reported as a failed file.
        assert!(outcome.cancelled);
        assert!(outcome.failed_files.is_empty());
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
        let outcome = tasks.run(&mp, cancelled());

        // Tasks that have not started are skipped rather than scheduled, and
        // the caller is told how many were skipped so it can report the run as
        // cancelled.
        assert_eq!(outcome.succeeded, 0);
        assert_eq!(outcome.failed, 0);
        assert_eq!(outcome.cancelled, 2);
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
        let outcome = tasks.run(&mp, not_cancelled());

        assert!(outcome.copy_errors.is_empty());
        assert!(outcome.thread_panics.is_empty());
        assert_eq!(outcome.cancelled, 0);
        assert_eq!(outcome.succeeded, 2);
        assert_eq!(outcome.failed, 0);
        assert!(outcome.failed_files.is_empty());

        assert_eq!(fs::read(dst1.join("a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(dst2.join("b.txt")).unwrap(), b"b");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tasks_list_run_respects_task_dependencies() {
        let dir = temp_dir("run_list_dependencies");
        let src = dir.join("src");
        let middle = dir.join("middle");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"from the first task");
        fs::create_dir_all(&middle).unwrap();
        fs::create_dir_all(&dst).unwrap();

        // List the dependent task first to prove that run reorders the layers:
        // `second` reads `middle`, which only `first` fills.
        let tasks = TasksList {
            tasks: vec![task("second", &middle, &dst), task("first", &src, &middle)],
        };

        let mp = hidden_multi_progress();
        let outcome = tasks.run(&mp, not_cancelled());

        assert_eq!(outcome.cancelled, 0);
        assert_eq!(outcome.succeeded, 2);
        assert_eq!(outcome.failed, 0);
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"from the first task");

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
        let outcome = tasks.run(&mp, not_cancelled());

        // A task whose source directory is missing is skipped, not reported as
        // an error, so nothing is counted as started or failed.
        assert_eq!(outcome.succeeded, 0);
        assert_eq!(outcome.failed, 0);
        assert_eq!(outcome.cancelled, 0);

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
        let outcome = tasks.run(&mp, not_cancelled());

        // The skipped task produces no error, and the remaining task still runs.
        assert_eq!(outcome.cancelled, 0);
        assert_eq!(outcome.succeeded, 1);
        assert_eq!(outcome.failed, 0);
        assert!(outcome.failed_files.is_empty());

        assert_eq!(fs::read(good_dst.join("a.txt")).unwrap(), b"a");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn tasks_list_run_reports_copy_errors() {
        let dir = temp_dir("run_list_copy_error");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("sub").join("a.txt"), b"a");
        fs::create_dir_all(&dst).unwrap();
        // A regular file where the task needs a directory makes the copy abort
        // with a task-level error instead of a per-file failure.
        write_file(&dst.join("sub"), b"not a directory");

        let tasks = TasksList {
            tasks: vec![task("t", &src, &dst)],
        };

        let mp = hidden_multi_progress();
        let outcome = tasks.run(&mp, not_cancelled());

        assert_eq!(outcome.copy_errors.len(), 1);
        assert!(outcome.thread_panics.is_empty());
        assert_eq!(outcome.failed, 1);
        assert_eq!(outcome.succeeded, 0);
        assert_eq!(outcome.cancelled, 0);
        assert!(outcome.failed_files.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn task_list_outcome_records_task_results() {
        let mut outcome = TaskListOutcome::new();

        // A completed task counts as succeeded and contributes its failed files.
        outcome.record(
            "t",
            Ok(Ok(TaskOutcome {
                failed_files: vec![(PathBuf::from("a.txt"), "copy failed".to_string())],
                cancelled: false,
            })),
        );
        assert_eq!(outcome.succeeded, 1);
        assert_eq!(outcome.failed_files.len(), 1);

        // A cancelled task is counted separately from succeeded and failed.
        outcome.record(
            "t",
            Ok(Ok(TaskOutcome {
                failed_files: Vec::new(),
                cancelled: true,
            })),
        );
        assert_eq!(outcome.cancelled, 1);

        // A task that returned an error counts as failed and records the error.
        outcome.record("t", Ok(Err(io::Error::other("task failed"))));
        assert_eq!(outcome.copy_errors.len(), 1);
        assert!(
            outcome.copy_errors[0]
                .to_string()
                .contains("Task `t`: task failed")
        );
        assert_eq!(outcome.failed, 1);

        // A task thread that panicked counts as failed and records the panic.
        let panic: thread::Result<io::Result<TaskOutcome>> = Err(Box::new("thread panicked"));
        outcome.record("t", panic);
        assert_eq!(outcome.thread_panics.len(), 1);
        assert_eq!(outcome.failed, 2);

        assert_eq!(outcome.succeeded, 1);
        assert_eq!(outcome.cancelled, 1);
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
        assert!(output.contains("Task `t`: dry run..."));
        assert!(output.contains("Task `t`: dry run found 1 file(s) to copy:"));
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
