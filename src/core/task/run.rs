//! Task and task-list execution, verification, and dry-run logic.

use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use colored::Colorize;
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use log::{info, warn};

use super::{Task, TaskListOutcome, TaskOutcome, TasksList};
use crate::core::file_utils::{FailedFiles, copy_file_list, files_differ};

/// Running and verification logic for [`Task`].
impl Task {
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
    /// verification is skipped, and the outcome reports `cancelled`. A task
    /// with no files to copy returns immediately without copying or verifying.
    pub(super) fn run(&self, bar: ProgressBar, cancel: Arc<AtomicBool>) -> io::Result<TaskOutcome> {
        // Style the bar and show what the task is doing while its file list is
        // computed. The caller registered `bar`, so clear it on failure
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
                bar.println(message.red().to_string());
            },
            &is_cancelled,
        ) {
            Ok(files) => files,
            Err(error) => {
                bar.finish_and_clear();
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
            bar.finish_and_clear();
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
            // Nothing to copy, so stop the task now instead of entering the
            // copy and verification passes with an empty file list.
            bar.finish_and_clear();
            return Ok(TaskOutcome {
                failed_files: Vec::new(),
                cancelled: false,
            });
        }

        info!(
            "Task `{}`: {} file(s) to copy from \"{}\" to \"{}\"",
            self.name,
            files_to_copy.len(),
            self.src.display(),
            self.dst.display()
        );

        // Size the bar in bytes now that the file list is known.
        bar.set_length(files_to_copy.iter().map(|(_, size)| *size).sum());

        // Copy the files that need to be copied, reporting progress to the bar.
        let mut result = copy_file_list(&self.src, &self.dst, &files_to_copy, &bar, || {
            cancel.load(Ordering::Relaxed)
        });

        // Verify the destination files after copying, and retry any that
        // are missing or differ from their source. A cancelled run skips
        // verification and does not retry any files.
        if self.verify {
            self.verify_and_retry(&files_to_copy, &bar, &cancel, &mut result);
        }

        // Clear the bar immediately when the task finishes so completed or
        // cancelled tasks do not leave stale bars on screen.
        let cancelled = cancel.load(Ordering::Relaxed);
        bar.finish_and_clear();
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

        bar.println(
            format!("Verifying files in {}...", self.dst.display())
                .cyan()
                .to_string(),
        );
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
                    bar.println(
                        format!(
                            "Verification failed: \"{}\" differs from its copy in \"{}\", adding to the retry list...",
                            src_path.display(),
                            self.dst.display()
                        )
                        .yellow()
                        .to_string(),
                    );
                    retry_list.push((src_path.clone(), *size));
                }
                // A missing destination copy means the original copy failed,
                // so retry it as well.
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    bar.println(
                        format!(
                            "Verification failed: \"{}\" is missing from \"{}\", adding to the retry list...",
                            src_path.display(),
                            self.dst.display()
                        )
                        .yellow()
                        .to_string(),
                    );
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
}

/// Running logic for [`TasksList`].
impl TasksList {
    /// Run the tasks layer by layer, waiting for each layer to finish before
    /// starting the next one, and combine their results into a
    /// [`TaskListOutcome`].
    ///
    /// The layers come from [`TasksList::build_running_list`], so a task whose
    /// source is another task's destination runs only after that earlier task
    /// has finished. Tasks within one layer run in parallel.
    ///
    /// One [`ProgressBar`] is added to `mp` per started task, the bars for all
    /// running tasks are rendered together, and each bar is cleared as soon as
    /// its task finishes.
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
                        let _ = mp.println(
                            format!(
                                "Task `{}`: skipped because a cancellation was requested",
                                task.name
                            )
                            .yellow()
                            .to_string(),
                        );
                        continue;
                    }

                    if task.directories_exist() {
                        info!("Task `{}`: starting...", task.name);
                        let _ = mp.println(
                            format!("Task `{}`: starting...", task.name)
                                .cyan()
                                .to_string(),
                        );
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
                        let _ = mp.println(
                            format!(
                                "Task `{}`: at least one folder is missing or not a directory, skipping...",
                                task.name
                            )
                            .yellow()
                            .to_string(),
                        );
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
}

/// Dry-run logic for [`Task`].
impl Task {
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

/// Dry-run logic for [`TasksList`].
impl TasksList {
    /// Perform a dry run of every task in `self`, printing the results to `out`.
    ///
    /// Returns the number of tasks whose scan failed. Tasks skipped because a
    /// directory is missing or is not a directory are not counted.
    pub fn dry_run(&self, out: &mut impl Write) -> usize {
        let mut failures = 0;

        for task in &self.tasks {
            if task.directories_exist() {
                info!("Task `{}`: dry run...", task.name);
                writeln!(
                    out,
                    "{}",
                    format!("Task `{}`: dry run...", task.name).cyan().bold()
                )
                .unwrap();
                match task.dry_run(&mut |message| {
                    writeln!(out, "{}", format!("Task `{}`: {message}", task.name).red()).unwrap();
                }) {
                    Ok(paths) => {
                        info!(
                            "Task `{}`: dry run found {} file(s) to copy",
                            task.name,
                            paths.len()
                        );
                        writeln!(
                            out,
                            "{}",
                            format!(
                                "Task `{}`: dry run found {} file(s) to copy:",
                                task.name,
                                paths.len()
                            )
                            .green()
                        )
                        .unwrap();
                        for path in paths {
                            writeln!(out, "    \"{}\"", path.display()).unwrap();
                        }
                    }
                    Err(e) => {
                        failures += 1;
                        warn!("Task `{}`: dry run failed: {e}", task.name);
                        writeln!(
                            out,
                            "{}",
                            format!("Task `{}`: dry run failed: {e}", task.name).red()
                        )
                        .unwrap();
                    }
                }
            } else {
                info!(
                    "Task `{}`: at least one folder is missing or not a directory, skipping dry run...",
                    task.name
                );
                writeln!(
                    out,
                    "{}",
                    format!(
                        "Task `{}`: at least one folder is missing or not a directory, skipping dry run...",
                        task.name
                    )
                    .yellow()
                )
                .unwrap();
            }
        }

        failures
    }
}

#[cfg(test)]
mod dry_run_tests {
    //! [Task::dry_run] and [TasksList::dry_run] tests.

    use std::fs;

    use super::*;
    use crate::core::task::test_helpers::{task, task_with_scan_contents};
    use crate::test_utils::{temp_dir, write_file};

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

#[cfg(test)]
mod list_run_tests {
    //! [TasksList::run] tests.

    use std::fs;

    use super::*;
    use crate::core::task::test_helpers::{cancelled, not_cancelled, task};
    use crate::test_utils::{hidden_multi_progress, temp_dir, write_file};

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
}

#[cfg(test)]
mod run_tests {
    //! [Task::run] tests.

    use std::fs;

    use crate::core::task::test_helpers::{
        cancelled, not_cancelled, run_task, task, verified_task,
    };
    use crate::test_utils::{temp_dir, write_file};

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
    fn run_finishes_directly_when_there_is_nothing_to_copy() {
        let dir = temp_dir("run_nothing_to_copy");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"same");
        write_file(&dst.join("a.txt"), b"same");

        let outcome = run_task(&verified_task("t", &src, &dst), not_cancelled()).unwrap();

        // An up-to-date task stops before copying or verifying and still counts
        // as a normal successful task, not a cancelled one.
        assert!(!outcome.cancelled);
        assert!(outcome.failed_files.is_empty());
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"same");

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
}

#[cfg(test)]
mod verify_and_retry_tests {
    //! [Task::verify_and_retry] tests.

    use std::fs;

    use super::*;
    use crate::core::task::test_helpers::{cancelled, not_cancelled, verified_task};
    use crate::test_utils::{hidden_bar, temp_dir, write_file};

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
}
