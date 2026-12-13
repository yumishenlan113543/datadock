use std::collections::HashSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use log::{debug, info, warn};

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
    /// Number of tasks that failed with an error or panic. Tasks stopped or
    /// skipped by a cancellation are counted separately in [`Self::cancelled`].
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

/// A single backup/copy task.
///
/// A task is built through [`Task::new`], which validates its configuration.
/// Task behavior (scanning and copying files) lives here in `core::task`;
/// `config.rs` handles loading and persisting the task list.
#[derive(Debug)]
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
    /// untouched.
    scan_contents: bool,
    /// Whether to verify copied files against their source afterwards.
    ///
    /// When `true`, every file copied in a run is compared with its source
    /// once the copy finishes; files that are missing from the destination or
    /// whose contents differ are copied again. Files that were not copied in
    /// the run are not verified.
    verify: bool,
}

/// The in-memory task list.
///
/// The list can only be mutated through methods that keep it valid, such as
/// [`TasksList::add_task`], [`TasksList::remove_task`], and
/// [`TasksList::set_tasks`]; loading and persisting it lives in `config.rs`.
#[derive(Debug, Default)]
pub struct TasksList {
    /// The tasks defined in the config file.
    tasks: Vec<Task>,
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

/// Public APIs for [`Task`].
impl Task {
    /// Create a task from its config fields, validating it before returning.
    ///
    /// The fields are private so tasks can only be built through this
    /// constructor from outside `core::task`.
    pub fn new(
        name: String,
        src: PathBuf,
        dst: PathBuf,
        scan_contents: bool,
        verify: bool,
    ) -> io::Result<Self> {
        let task = Self {
            name,
            src,
            dst,
            scan_contents,
            verify,
        };
        task.validate().map(|()| task)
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
    /// Return whether content scanning is enabled for this task.
    pub fn scan_contents(&self) -> bool {
        self.scan_contents
    }
    /// Return whether post-copy verification is enabled for this task.
    pub fn verify(&self) -> bool {
        self.verify
    }
}

/// Public APIs for [`TasksList`].
impl TasksList {
    /// Return the tasks in the list.
    pub fn tasks(&self) -> &[Task] {
        &self.tasks
    }
    /// Replace the tasks in the list with `tasks`.
    ///
    /// The new list is validated before it is committed. When validation fails,
    /// the error is returned and the previous tasks are left unchanged.
    pub fn set_tasks(&mut self, tasks: Vec<Task>) -> io::Result<()> {
        let candidate = Self { tasks };
        candidate.validate()?;
        self.tasks = candidate.tasks;
        Ok(())
    }
    /// Add a task to the list.
    ///
    /// The resulting list is validated before the task is kept. When validation
    /// fails, the error is returned and the task is not added.
    pub fn add_task(&mut self, task: Task) -> io::Result<()> {
        self.tasks.push(task);
        match self.validate() {
            Ok(()) => Ok(()),
            Err(e) => {
                self.tasks.pop();
                Err(e)
            }
        }
    }
    /// Remove the task at `index` from the list.
    ///
    /// Returns an error when `index` is out of range.
    pub fn remove_task(&mut self, index: usize) -> io::Result<()> {
        if index >= self.tasks.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Task index {index} is out of range"),
            ));
        }
        // Removing a task cannot introduce a duplicate name or a cycle, so the
        // remaining list is still valid.
        self.tasks.remove(index);
        Ok(())
    }
}

/// Running and validation logic for [`Task`].
impl Task {
    /// Validate this task's configuration, returning an error when it is
    /// invalid.
    ///
    /// A task is rejected when either path is relative or contains a `..`
    /// component, when a path that exists is not a directory, or when the
    /// source and destination are identical or nested (which would back a
    /// directory up into itself).
    fn validate(&self) -> io::Result<()> {
        let name = self.name();
        let src = self.src();
        let dst = self.dst();

        // Reject relative paths, which are ambiguous about the intended root.
        if !src.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task `{}`: source path \"{}\" must be absolute",
                    name,
                    src.display()
                ),
            ));
        }
        if !dst.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task `{}`: destination path \"{}\" must be absolute",
                    name,
                    dst.display()
                ),
            ));
        }

        // Reject `..` components before canonicalizing: a path such as
        // `/a/b/../c` is ambiguous about which directory is meant.
        if src.components().any(|c| c == Component::ParentDir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task `{}`: source path \"{}\" must not contain \"..\"",
                    name,
                    src.display()
                ),
            ));
        }
        if dst.components().any(|c| c == Component::ParentDir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task `{}`: destination path \"{}\" must not contain \"..\"",
                    name,
                    dst.display()
                ),
            ));
        }

        // A path that exists but is not a directory can never be a valid
        // source or destination root. Missing paths are still allowed here:
        // they may be on an unmounted removable drive, and the task is skipped
        // at run time instead.
        if src.exists() && !src.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task `{}`: source path \"{}\" is not a directory",
                    name,
                    src.display()
                ),
            ));
        }
        if dst.exists() && !dst.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task `{}`: destination path \"{}\" is not a directory",
                    name,
                    dst.display()
                ),
            ));
        }

        // Resolve symlinks where possible (falling back to the already-absolute
        // path when it doesn't exist yet) so nesting through a symlink is also
        // caught.
        let canonical_src = fs::canonicalize(src).unwrap_or_else(|_| src.to_path_buf());
        let canonical_dst = fs::canonicalize(dst).unwrap_or_else(|_| dst.to_path_buf());
        if canonical_dst.starts_with(&canonical_src) || canonical_src.starts_with(&canonical_dst) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task `{}`: source \"{}\" and destination \"{}\" must not be identical or nested",
                    name,
                    src.display(),
                    dst.display()
                ),
            ));
        }

        Ok(())
    }
    /// Return whether both the source and destination paths exist and are real
    /// directories (not symlinks).
    ///
    /// [`TasksList::run`] and [`TasksList::dry_run`] skip a task whose
    /// directories are missing (e.g. an unmounted removable drive), are not
    /// directories, or are symlinks instead of scheduling it.
    fn directories_exist(&self) -> bool {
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
    fn compute_files_to_copy(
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
    /// Compute the files to copy and copy them, reporting progress to `bar`.
    ///
    /// Returns a [`TaskOutcome`] describing the failed files and whether the
    /// task was cancelled. Returns an error if the copy list cannot be built or
    /// a copy cannot be set up (for example, when a destination directory
    /// cannot be created). When `verify` is enabled, a file that cannot be
    /// compared after copying is reported as a failed file.
    ///
    /// Scanning and copying stop when `cancel` becomes `true`: scanning stops
    /// at the next entry, a file currently being copied is finished,
    /// verification is skipped, and the outcome reports `cancelled`.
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

        // Determine which files to copy, reporting any unreadable entries above
        // the progress bar.
        let is_cancelled = || cancel.load(Ordering::Relaxed);
        let files_to_copy = match self.compute_files_to_copy(
            &mut |message| {
                bar.println(message);
            },
            &is_cancelled,
        ) {
            Ok(files) => files,
            Err(error) => {
                bar.abandon();
                return Err(error);
            }
        };

        // A cancellation during scanning stops the task before any file is
        // copied. Report it as cancelled rather than failed.
        if is_cancelled() {
            info!(
                "Task `{}`: cancelled while scanning for files to copy",
                self.name
            );
            bar.abandon();
            return Ok(TaskOutcome {
                failed_files: Vec::new(),
                cancelled: true,
            });
        }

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
        if self.verify && !files_to_copy.is_empty() {
            self.verify_and_retry(&files_to_copy, &bar, &cancel, &mut result);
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
    /// Verify the files copied in a run and retry any that are missing or
    /// differ from their source.
    ///
    /// Verification stops when `cancel` is set, and no retry is attempted after
    /// a cancellation. A retried file replaces its earlier failure entry when
    /// the retry succeeds, and appends a new failure when it fails. An error
    /// while setting up a retry (for example, failing to create a destination
    /// directory) turns `result` into an error when it is still `Ok`.
    fn verify_and_retry(
        &self,
        files_to_copy: &[(PathBuf, u64)],
        bar: &ProgressBar,
        cancel: &AtomicBool,
        result: &mut io::Result<FailedFiles>,
    ) {
        // A cancelled run skips verification and does not retry any files.
        if cancel.load(Ordering::Relaxed) {
            return;
        }

        bar.println(format!("Verifying files in {}...", self.dst.display()));
        let mut retry_list: Vec<(PathBuf, u64)> = Vec::new();
        for (src_path, size) in files_to_copy {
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
                // A missing destination copy means the original copy failed,
                // so retry it as well.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    bar.println(format!(
                        "Verification failed: \"{}\" is missing from \"{}\", adding to the retry list...",
                        src_path.display(),
                        self.dst.display()
                    ));
                    retry_list.push((src_path.clone(), *size));
                }
                // Any other comparison error is reported as a failed file,
                // without aborting verification of the rest.
                Err(error) => {
                    warn!(
                        "Failed to verify \"{}\" against \"{}\": {error}",
                        src_path.display(),
                        dst_path.display()
                    );
                    if let Ok(failures) = &mut *result {
                        failures.push((self.src.join(src_path), error.to_string()));
                    }
                }
            }
        }

        if retry_list.is_empty() || cancel.load(Ordering::Relaxed) {
            return;
        }

        let total_bytes: u64 = retry_list.iter().map(|(_, size)| *size).sum();
        bar.set_prefix(format!("Retrying {}", bar.prefix()));
        bar.set_position(0);
        bar.set_length(total_bytes);
        match copy_file_list(&self.src, &self.dst, &retry_list, bar, || {
            cancel.load(Ordering::Relaxed)
        }) {
            Ok(mut retried_failures) => {
                if let Ok(failures) = &mut *result {
                    // Retried files are now reported by the retry result, so
                    // drop their original failure entries.
                    failures.retain(|(path, _)| {
                        !retry_list
                            .iter()
                            .any(|(rel, _)| self.src.join(rel) == *path)
                    });
                    failures.append(&mut retried_failures);
                }
            }
            // A retry error (for example, failing to create a directory)
            // aborts the task.
            Err(error) => {
                if result.is_ok() {
                    *result = Err(error);
                }
            }
        }
    }
    /// Perform a dry run of this task, returning the absolute paths of every
    /// source file that would be copied.
    ///
    /// Entries that cannot be read while scanning are passed to `report`.
    fn dry_run(&self, report: &mut dyn FnMut(String)) -> io::Result<Vec<PathBuf>> {
        // Determine which files to copy. A dry run has no cancellation flag.
        let is_cancelled = || false;
        let files_to_copy = self.compute_files_to_copy(report, &is_cancelled)?;
        let paths: Vec<PathBuf> = files_to_copy
            .into_iter()
            .map(|(path, _size)| self.src.join(path))
            .collect();

        Ok(paths)
    }
}

/// Running and validation logic for [`TasksList`].
impl TasksList {
    /// Return each task's source and destination with symlinks resolved where
    /// possible, falling back to the already-absolute path when it does not
    /// exist yet.
    ///
    /// Used by both cycle validation and dependency layering so they agree on
    /// when two paths refer to the same directory.
    fn canonical_paths(&self) -> Vec<(PathBuf, PathBuf)> {
        self.tasks
            .iter()
            .map(|task| {
                (
                    fs::canonicalize(task.src()).unwrap_or_else(|_| task.src().to_path_buf()),
                    fs::canonicalize(task.dst()).unwrap_or_else(|_| task.dst().to_path_buf()),
                )
            })
            .collect()
    }
    /// Return the task dependency graph.
    ///
    /// `dependents[i]` lists every task that must wait for task `i` because
    /// task `i` writes into a directory the other task reads from. Nested
    /// directories count too: a source inside a destination, or a destination
    /// inside a source, creates a dependency in the appropriate direction.
    fn task_dependencies(&self) -> Vec<Vec<usize>> {
        let canonical = self.canonical_paths();
        let mut dependents = vec![Vec::new(); canonical.len()];
        for (i, (_src, dst)) in canonical.iter().enumerate() {
            for (j, (other_src, _dst)) in canonical.iter().enumerate() {
                // The directories are equal, or one is nested inside the other.
                if i != j && (dst.starts_with(other_src) || other_src.starts_with(dst)) {
                    dependents[i].push(j);
                }
            }
        }
        dependents
    }
    /// Return the dependency cycle found by a DFS from `node`, if one exists.
    ///
    /// The returned indices follow the directed edges of `dependents` in cycle
    /// order, starting at the task the back edge points to and ending at its
    /// predecessor (the caller closes the loop when reporting).
    fn find_dependency_cycle(
        node: usize,
        dependents: &[Vec<usize>],
        visited: &mut [bool],
        rec_stack: &mut Vec<usize>,
    ) -> Option<Vec<usize>> {
        // If the node is already on the current path, the tasks since its first
        // occurrence form a cycle.
        if let Some(start) = rec_stack.iter().position(|&on_stack| on_stack == node) {
            return Some(rec_stack[start..].to_vec());
        }

        // If the node has already been visited and fully processed, skip it.
        if visited[node] {
            return None;
        }

        // Mark the current node as visited and add it to the recursion stack.
        rec_stack.push(node);

        // Recursively visit all the dependents of the current node.
        for &dependent in &dependents[node] {
            if let Some(cycle) =
                Self::find_dependency_cycle(dependent, dependents, visited, rec_stack)
            {
                return Some(cycle);
            }
        }

        // Remove the node from the recursion stack and mark it as fully processed.
        rec_stack.pop();
        visited[node] = true;

        None
    }
    /// Validate the task list, returning an error when any task or list-level
    /// constraint is invalid.
    ///
    /// Each task is validated first, then the list checks that names are unique
    /// and that the paths do not form a cycle.
    fn validate(&self) -> io::Result<()> {
        // Validate each task individually, then reject duplicate names, which
        // would make progress and result output ambiguous.
        let mut names = HashSet::new();
        for task in &self.tasks {
            task.validate()?;
            if !names.insert(task.name()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Duplicate task name \"{}\"", task.name()),
                ));
            }
        }

        // Reject cycles in the same dependency graph used for scheduling. This
        // also catches cycles formed through symlinks or nested directories,
        // which would otherwise leave tasks unorderable.
        let dependents = self.task_dependencies();

        // Perform a DFS from each task to detect cycles. The recursion stack is
        // cleared between start nodes; `visited` is shared because a fully
        // processed task never needs to be explored again.
        let mut visited = vec![false; dependents.len()];
        let mut rec_stack: Vec<usize> = Vec::new();
        for start in 0..dependents.len() {
            rec_stack.clear();
            // If a cycle is detected, report the full cycle in order.
            if let Some(cycle) =
                Self::find_dependency_cycle(start, &dependents, &mut visited, &mut rec_stack)
            {
                let mut reported: Vec<&str> = cycle
                    .iter()
                    .map(|&index| self.tasks[index].name())
                    .collect();
                // Close the loop so the report ends where it started.
                if let Some(first) = reported.first().copied() {
                    reported.push(first);
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Detected a cycle in the task list: {}",
                        reported.join(" -> ")
                    ),
                ));
            }
        }

        Ok(())
    }
    /// Group the tasks into layers that can run in parallel.
    ///
    /// A task must run after every task that writes into a directory it reads
    /// from, including nested directories, so files copied by the earlier task
    /// are available to the later one. Each inner vector contains references to
    /// tasks with no dependency on one another; the outer vector is ordered
    /// from the first layer to run to the last, so a task's dependencies always
    /// appear in an earlier layer.
    ///
    /// Tasks keep their configured order within a layer.
    ///
    /// The task list is validated to be acyclic before this is called. A cyclic
    /// list is therefore an invariant violation, and this function panics if it
    /// ever encounters one.
    fn build_running_list(&self) -> Vec<Vec<&Task>> {
        let task_count = self.tasks.len();

        // Get the same dependency graph used by validation: an edge from `i`
        // to `j` means task `i` writes into a directory task `j` reads from,
        // so `i` must run first.
        let dependents = self.task_dependencies();
        let mut indegree = vec![0usize; task_count];
        for dependent_list in &dependents {
            for &dependent in dependent_list {
                indegree[dependent] += 1;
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
                unreachable!(
                    "task list is not acyclic; it should have been rejected by TasksList::validate"
                )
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
                        let task_name = task.name.as_str();
                        join_handles
                            .push((task_name, scope.spawn(move || task.run(bar, task_cancel))));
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
                    outcome.record(name, handle.join());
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
                match task.dry_run(&mut |message| {
                    writeln!(out, "Task `{}`: {message}", task.name).unwrap();
                }) {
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

    use super::*;
    use crate::test_utils::{hidden_bar, hidden_multi_progress, temp_dir, write_file};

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

    // --- Task construction and validation -----------------------------------

    #[test]
    fn validate_rejects_relative_src() {
        let root = temp_dir("validate_relative_src");
        assert!(
            Task::new(
                "t".to_string(),
                Path::new("photos").to_path_buf(),
                root.join("backup").join("photos"),
                true,
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn validate_rejects_relative_dst() {
        let root = temp_dir("validate_relative_dst");
        assert!(
            Task::new(
                "t".to_string(),
                root.join("home").join("user").join("photos"),
                Path::new("backup").to_path_buf(),
                true,
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn validate_rejects_src_with_parent_dir() {
        let root = temp_dir("validate_src_parent_dir");
        assert!(
            Task::new(
                "t".to_string(),
                root.join("home")
                    .join("user")
                    .join("photos")
                    .join("..")
                    .join("other"),
                root.join("backup").join("photos"),
                true,
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn validate_rejects_dst_with_parent_dir() {
        let root = temp_dir("validate_dst_parent_dir");
        assert!(
            Task::new(
                "t".to_string(),
                root.join("home").join("user").join("photos"),
                root.join("backup").join("..").join("photos"),
                true,
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn validate_rejects_identical_paths() {
        let root = temp_dir("validate_identical");
        let path = root.join("home").join("user").join("photos");
        assert!(Task::new("t".to_string(), path.clone(), path, true, false).is_err());
    }

    #[test]
    fn validate_rejects_dst_nested_in_src() {
        let root = temp_dir("validate_dst_nested");
        let src = root.join("home").join("user").join("photos");
        assert!(
            Task::new(
                "t".to_string(),
                src.clone(),
                src.join("backup"),
                true,
                false,
            )
            .is_err()
        );
    }

    #[test]
    fn validate_rejects_src_nested_in_dst() {
        let root = temp_dir("validate_src_nested");
        let dst = root.join("home").join("user").join("photos");
        assert!(Task::new("t".to_string(), dst.join("sub"), dst, true, false).is_err());
    }

    #[test]
    fn validate_accepts_sibling_paths() {
        let root = temp_dir("validate_siblings");
        let src = root.join("home").join("user").join("photos");
        let dst = root.join("backup").join("photos");
        let t = task("t", &src, &dst);
        assert_eq!(t.src(), src.as_path());
        assert_eq!(t.dst(), dst.as_path());
    }

    #[test]
    fn validate_rejects_src_that_is_a_file() {
        let root = temp_dir("validate_src_file");
        let src = root.join("not_a_dir");
        write_file(&src, b"x");

        assert!(Task::new("t".to_string(), src, root.join("backup"), true, false).is_err());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn validate_rejects_dst_that_is_a_file() {
        let root = temp_dir("validate_dst_file");
        let dst = root.join("not_a_dir");
        write_file(&dst, b"x");

        assert!(Task::new("t".to_string(), root.join("photos"), dst, true, false).is_err());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn validate_accepts_missing_directories() {
        let root = temp_dir("validate_missing_dirs");
        fs::create_dir_all(&root).unwrap();

        // Missing paths are allowed so a task on an unmounted drive can be
        // skipped at run time instead of rejecting the whole config.
        let src = root.join("photos");
        let dst = root.join("backup");
        let t = task("t", &src, &dst);
        assert_eq!(t.src(), src.as_path());
        assert_eq!(t.dst(), dst.as_path());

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
        assert!(Task::new("t".to_string(), src, link.join("backup"), true, false,).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn validate_accepts_nested_task_chain() {
        let root = temp_dir("validate_nested_chain");
        let mut list = TasksList::default();
        list.add_task(
            Task::new(
                "producer".to_string(),
                root.join("src"),
                root.join("backup"),
                true,
                false,
            )
            .unwrap(),
        )
        .unwrap();
        list.add_task(
            Task::new(
                "consumer".to_string(),
                root.join("backup").join("photos"),
                root.join("archive"),
                true,
                false,
            )
            .unwrap(),
        )
        .unwrap();

        // A nested read is a valid acyclic dependency.
        assert_eq!(list.tasks().len(), 2);
    }

    #[test]
    fn validate_rejects_nested_dependency_cycle() {
        let root = temp_dir("validate_nested_cycle");
        let mut list = TasksList::default();
        list.add_task(
            Task::new(
                "a-to-b".to_string(),
                root.join("a"),
                root.join("b"),
                true,
                false,
            )
            .unwrap(),
        )
        .unwrap();

        // The first task writes into the second task's source, while the
        // second writes into the first task's source.
        let result = list.add_task(
            Task::new(
                "b-sub-to-a-sub".to_string(),
                root.join("b").join("sub"),
                root.join("a").join("sub"),
                true,
                false,
            )
            .unwrap(),
        );

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(list.tasks().len(), 1);
    }

    #[test]
    fn validate_rejects_duplicate_task_names() {
        let root = temp_dir("validate_duplicate_task_names");
        let mut list = TasksList::default();
        list.add_task(task(
            "photos",
            &root.join("a"),
            &root.join("backup").join("a"),
        ))
        .unwrap();

        let result = list.add_task(task(
            "photos",
            &root.join("b"),
            &root.join("backup").join("b"),
        ));

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        // The rejected task must not be kept.
        assert_eq!(list.tasks().len(), 1);
    }

    #[test]
    fn validate_accepts_distinct_task_names() {
        let root = temp_dir("validate_distinct_task_names");
        let mut list = TasksList::default();
        list.add_task(task(
            "photos",
            &root.join("a"),
            &root.join("backup").join("a"),
        ))
        .unwrap();
        list.add_task(task(
            "docs",
            &root.join("b"),
            &root.join("backup").join("b"),
        ))
        .unwrap();
        assert_eq!(list.tasks().len(), 2);
    }

    // --- compute_files_to_copy ----------------------------------------------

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

    // --- directories_exist --------------------------------------------------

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

    // --- TasksList mutation -------------------------------------------------

    #[test]
    fn add_task_revalidates_task_built_inside_the_module() {
        let dir = temp_dir("add_task_revalidates");
        let invalid = Task {
            name: "relative".to_string(),
            src: PathBuf::from("relative/photos"),
            dst: dir.join("backup"),
            scan_contents: true,
            verify: false,
        };

        let mut list = TasksList::default();
        let result = list.add_task(invalid);

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        // A rejected task must not be kept.
        assert!(list.tasks().is_empty());
    }

    #[test]
    fn set_tasks_revalidates_task_built_inside_the_module() {
        let dir = temp_dir("set_tasks_revalidates");
        let invalid = Task {
            name: "relative".to_string(),
            src: PathBuf::from("relative/photos"),
            dst: dir.join("backup"),
            scan_contents: true,
            verify: false,
        };

        let mut list = TasksList::default();
        let result = list.set_tasks(vec![invalid]);

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(list.tasks().is_empty());
    }

    #[test]
    fn set_tasks_rejects_invalid_list_and_keeps_previous_contents() {
        let dir = temp_dir("set_tasks_invalid");
        let a = dir.join("a");
        let b = dir.join("b");

        let mut list = TasksList::default();
        list.add_task(Task::new("a-to-b".into(), a.clone(), b.clone(), true, false).unwrap())
            .unwrap();

        let cyclic = vec![
            Task::new("a-to-b".into(), a.clone(), b.clone(), true, false).unwrap(),
            Task::new("b-to-a".into(), b, a, true, false).unwrap(),
        ];
        assert!(list.set_tasks(cyclic).is_err());

        // A rejected list must not replace the previous contents.
        assert_eq!(list.tasks().len(), 1);
        assert_eq!(list.tasks()[0].name(), "a-to-b");
    }

    #[test]
    fn remove_task_rejects_out_of_range_index() {
        let dir = temp_dir("remove_out_of_range");
        let mut list = TasksList::default();

        assert!(list.remove_task(0).is_err());

        list.add_task(task("t", &dir.join("a"), &dir.join("b")))
            .unwrap();
        let result = list.remove_task(1);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(list.tasks().len(), 1);

        list.remove_task(0).unwrap();
        assert!(list.tasks().is_empty());
    }

    // --- build_running_list -------------------------------------------------

    /// Extract the task names from each layer, for concise assertions.
    fn layer_names<'a>(layers: &[Vec<&'a Task>]) -> Vec<Vec<&'a str>> {
        layers
            .iter()
            .map(|layer| layer.iter().map(|task| task.name()).collect())
            .collect()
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

    #[cfg(unix)]
    #[test]
    fn build_running_list_orders_tasks_linked_by_a_symlink() {
        let dir = temp_dir("build_running_list_symlink");
        let real = dir.join("real");
        let link = dir.join("link");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let list = TasksList {
            tasks: vec![
                // List the dependent task first to prove that the layers are
                // reordered.
                task("consumer", &real, &dir.join("b")),
                task("producer", &dir.join("a"), &link),
            ],
        };

        let layers = list.build_running_list();

        // The producer's destination and the consumer's source are the same
        // directory once the symlink is resolved, so the consumer must wait.
        assert_eq!(
            layer_names(&layers),
            vec![vec!["producer"], vec!["consumer"]]
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn build_running_list_orders_tasks_reading_a_subdirectory_of_a_destination() {
        let dir = temp_dir("build_running_list_nested_destination");
        let list = TasksList {
            tasks: vec![
                // List the dependent task first to prove that the layers are
                // reordered.
                task(
                    "consumer",
                    &dir.join("backup").join("photos"),
                    &dir.join("archive"),
                ),
                task("producer", &dir.join("src"), &dir.join("backup")),
            ],
        };

        let layers = list.build_running_list();

        // The consumer reads a subdirectory of the producer's destination.
        assert_eq!(
            layer_names(&layers),
            vec![vec!["producer"], vec!["consumer"]]
        );
    }

    #[test]
    fn build_running_list_orders_tasks_reading_a_parent_of_a_destination() {
        let dir = temp_dir("build_running_list_nested_source");
        let list = TasksList {
            tasks: vec![
                // List the dependent task first to prove that the layers are
                // reordered.
                task("consumer", &dir.join("backup"), &dir.join("archive")),
                task(
                    "producer",
                    &dir.join("src"),
                    &dir.join("backup").join("photos"),
                ),
            ],
        };

        let layers = list.build_running_list();

        // The consumer reads the parent of the producer's destination, so it
        // must wait to see the producer's output.
        assert_eq!(
            layer_names(&layers),
            vec![vec!["producer"], vec!["consumer"]]
        );
    }

    #[test]
    #[should_panic(
        expected = "task list is not acyclic; it should have been rejected by TasksList::validate"
    )]
    fn build_running_list_panics_on_cycle() {
        let dir = temp_dir("build_running_list_cycle");
        let list = TasksList {
            tasks: vec![
                task("a", &dir.join("a"), &dir.join("b")),
                task("b", &dir.join("b"), &dir.join("a")),
            ],
        };

        // `build_running_list` will panic when encountering a cyclic list.
        let _ = list.build_running_list();
    }

    // --- Task::run and TasksList::run ---------------------------------------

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

    // --- verify_and_retry ---------------------------------------------------

    /// Run the verification/retry pass directly, starting from `result`.
    fn verify_and_retry_from(
        task: &Task,
        files: &[(PathBuf, u64)],
        cancel: Arc<AtomicBool>,
        mut result: io::Result<FailedFiles>,
    ) -> io::Result<FailedFiles> {
        let bar = hidden_bar();
        task.verify_and_retry(files, &bar, &cancel, &mut result);
        result
    }

    #[test]
    fn verify_and_retry_recopies_differing_files() {
        let dir = temp_dir("verify_retry_differ");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"new content");
        write_file(&dst.join("a.txt"), b"old");

        // Verification finds the differing destination and the retry copy
        // replaces it with the source contents.
        let files = vec![(PathBuf::from("a.txt"), 11)];
        let failures = verify_and_retry_from(
            &verified_task("t", &src, &dst),
            &files,
            not_cancelled(),
            Ok(Vec::new()),
        )
        .unwrap();

        assert!(failures.is_empty());
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"new content");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn verify_and_retry_recopies_missing_files() {
        let dir = temp_dir("verify_retry_missing");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"hello");
        fs::create_dir_all(&dst).unwrap();

        // A missing destination copy is the other verification failure that
        // must be retried.
        let files = vec![(PathBuf::from("a.txt"), 5)];
        let failures = verify_and_retry_from(
            &verified_task("t", &src, &dst),
            &files,
            not_cancelled(),
            Ok(Vec::new()),
        )
        .unwrap();

        assert!(failures.is_empty());
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"hello");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn verify_and_retry_clears_original_failure_after_successful_retry() {
        let dir = temp_dir("verify_retry_clear_failure");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"new content");
        write_file(&dst.join("a.txt"), b"old");

        // The original copy was reported as failed, but the verification retry
        // succeeds; its stale failure entry must be removed.
        let files = vec![(PathBuf::from("a.txt"), 11)];
        let failures = verify_and_retry_from(
            &verified_task("t", &src, &dst),
            &files,
            not_cancelled(),
            Ok(vec![(src.join("a.txt"), "initial copy failed".to_string())]),
        )
        .unwrap();

        assert!(failures.is_empty());
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"new content");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn verify_and_retry_reports_failed_retries() {
        let dir = temp_dir("verify_retry_failed");
        let src = dir.join("src");
        let dst = dir.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();

        // The source disappeared after the copy list was built, so the retry
        // cannot succeed and must be reported as a failed file.
        let files = vec![(PathBuf::from("gone.txt"), 0)];
        let failures = verify_and_retry_from(
            &verified_task("t", &src, &dst),
            &files,
            not_cancelled(),
            Ok(Vec::new()),
        )
        .unwrap();

        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, src.join("gone.txt"));
        assert!(!failures[0].1.is_empty());
        assert!(!dst.join("gone.txt").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn verify_and_retry_skips_when_cancelled() {
        let dir = temp_dir("verify_retry_cancelled");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"new content");
        write_file(&dst.join("a.txt"), b"old");

        let files = vec![(PathBuf::from("a.txt"), 11)];
        let failures = verify_and_retry_from(
            &verified_task("t", &src, &dst),
            &files,
            cancelled(),
            Ok(Vec::new()),
        )
        .unwrap();

        // Verification is skipped entirely, so the differing file is left as is.
        assert!(failures.is_empty());
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"old");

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

    // --- TaskListOutcome ----------------------------------------------------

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

    // --- dry_run ------------------------------------------------------------

    #[test]
    fn dry_run_returns_absolute_paths_of_files_to_copy() {
        let dir = temp_dir("dry_run_files");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("missing.txt"), b"new");
        write_file(&src.join("same.txt"), b"same");
        write_file(&dst.join("same.txt"), b"same");
        write_file(&dst.join("extra.txt"), b"extra");

        let paths = task("t", &src, &dst).dry_run(&mut |_| {}).unwrap();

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
            .dry_run(&mut |_| {})
            .unwrap();
        assert!(paths.is_empty());

        // With content scanning enabled, the differing file is reported.
        let paths = task("t", &src, &dst).dry_run(&mut |_| {}).unwrap();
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
