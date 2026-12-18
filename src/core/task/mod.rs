//! Task and task-list models, public APIs, and outcome types.

mod run;
mod scan;
mod validate;

use std::io;
use std::path::{Path, PathBuf};
use std::thread;

use crate::core::file_utils::FailedFiles;

/// A single backup/copy task.
///
/// A task is built through [`Task::new`], which validates its configuration.
/// Task behavior is split by feature across submodules in `core::task`;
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

impl TaskListOutcome {
    /// Create an empty outcome, ready to record task results.
    pub(super) fn new() -> Self {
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
    pub(super) fn record(&mut self, name: &str, result: thread::Result<io::Result<TaskOutcome>>) {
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

#[cfg(test)]
mod outcome_tests {
    //! [TaskListOutcome] tests.

    use std::path::PathBuf;

    use super::*;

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
}

#[cfg(test)]
mod tasks_list_mutation_tests {
    //! TasksList mutation tests.

    use super::*;
    use crate::core::task::test_helpers::task;
    use crate::test_utils::temp_dir;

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
}

#[cfg(test)]
mod test_helpers {
    //! Shared helpers for the task unit-test modules.

    use std::io;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    use indicatif::ProgressBar;

    use super::{Task, TaskOutcome};
    use crate::test_utils::hidden_multi_progress;

    /// Build a [`Task`] pointing at the given source and destination paths,
    /// with content scanning enabled.
    pub(crate) fn task(name: &str, src: &Path, dst: &Path) -> Task {
        task_with_scan_contents(name, src, dst, true)
    }

    /// Build a validated [`Task`] pointing at the given source and destination
    /// paths, with content scanning set explicitly.
    pub(crate) fn task_with_scan_contents(
        name: &str,
        src: &Path,
        dst: &Path,
        scan_contents: bool,
    ) -> Task {
        Task::new(
            name.to_string(),
            src.to_path_buf(),
            dst.to_path_buf(),
            scan_contents,
            false,
        )
        .expect("test task should be valid")
    }

    /// Build a validated [`Task`] with both content scanning and post-copy
    /// verification enabled.
    pub(crate) fn verified_task(name: &str, src: &Path, dst: &Path) -> Task {
        Task::new(
            name.to_string(),
            src.to_path_buf(),
            dst.to_path_buf(),
            true,
            true,
        )
        .expect("test task should be valid")
    }

    /// Run `task` on a hidden progress bar.
    pub(crate) fn run_task(task: &Task, cancel: Arc<AtomicBool>) -> io::Result<TaskOutcome> {
        let mp = hidden_multi_progress();
        task.run(mp.add(ProgressBar::new(0)), cancel)
    }

    /// A cancellation flag that has not been set.
    pub(crate) fn not_cancelled() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    /// A cancellation flag that has already been set.
    pub(crate) fn cancelled() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(true))
    }
}
