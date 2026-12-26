//! Task execution command for `datadock run`.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use colored::Colorize;
use indicatif::MultiProgress;
use log::{error, info, warn};

use crate::core::task::{TaskListOutcome, TasksList};
use crate::print_divider;

/// Run the configured tasks or perform a dry run of them, logging progress and
/// results to the log file and printing a summary to the console.
///
/// When running tasks (as opposed to a dry run), Ctrl-C requests cooperative
/// cancellation through a shared flag. Each running task finishes its current
/// file and then stops; tasks that have not started are skipped. Additional
/// Ctrl-C presses are ignored, and a cancelled run exits with code `130`.
pub(crate) fn run(tasks_list: &TasksList, dry_run: bool) {
    // Nothing to do when no tasks are defined.
    if tasks_list.tasks().is_empty() {
        warn!("No tasks are configured; nothing to run.");
        println!("{}", "No tasks to run.".yellow());
        return;
    }

    // Run the tasks or perform a dry run.
    match dry_run {
        true => {
            // Perform a dry run of every task, printing the results to the console.
            println!("{}", "Performing a dry run of every task...".cyan().bold());
            let scan_failures = tasks_list.dry_run(&mut std::io::stdout());
            if scan_failures > 0 {
                // A task whose scan failed was already reported; make the
                // failure visible to scripts and the caller as well.
                let _ = std::io::stdout().flush();
                std::process::exit(1);
            }
        }
        false => {
            // Share a cancellation flag between the Ctrl-C handler and the task
            // threads. The first Ctrl-C requests cancellation; later signals are
            // ignored while the running tasks finish.
            let cancel = Arc::new(AtomicBool::new(false));
            let cancel_for_signal = Arc::clone(&cancel);
            ctrlc::set_handler(move || {
                if !cancel_for_signal.swap(true, Ordering::SeqCst) {
                    info!("Ctrl-C received; cancelling all tasks");
                }
            })
            .unwrap_or_else(|e| {
                error!("Failed to set Ctrl-C handler: {e}");
                eprintln!("{}", format!("Failed to set Ctrl-C handler: {e}").red());
                std::process::exit(1);
            });

            // Run the tasks.
            println!("{}", "Running the tasks...".cyan().bold());
            let progress = MultiProgress::new();
            let TaskListOutcome {
                succeeded,
                failed,
                cancelled,
                failed_files,
                copy_errors,
                thread_panics,
            } = tasks_list.run(&progress, cancel);
            let failed_file_count = failed_files.len();

            // Clear the progress bars so the final summary prints on a clean line.
            let _ = progress.clear();

            // Print a divider if there were any errors or failed files.
            if !copy_errors.is_empty() || !thread_panics.is_empty() || !failed_files.is_empty() {
                print_divider()
            };

            // Handle task errors.
            for error in copy_errors {
                error!("{error}");
                eprintln!("{}", format!("{error}").red());
            }
            for (task_name, panic) in thread_panics {
                error!("Task `{task_name}`: worker thread panicked: {panic:?}");
                eprintln!(
                    "{}",
                    format!("Task `{task_name}`: worker thread panicked: {panic:?}").red()
                );
            }
            for (failed_file, error_message) in failed_files {
                eprintln!(
                    "{}",
                    format!(
                        "Failed to copy file \"{}\": {error_message}",
                        failed_file.display()
                    )
                    .red()
                )
            }

            // Print a divider and a summary of the run results.
            print_divider();
            info!(
                "Run finished: {succeeded} task(s) succeeded, \
                        {failed} task(s) failed, {failed_file_count} file(s) failed"
            );
            let summary = format!(
                "Run finished: {succeeded} task(s) succeeded, \
                        {failed} task(s) failed, {failed_file_count} file(s) failed."
            );
            let summary = if failed > 0 || failed_file_count > 0 {
                summary.red()
            } else {
                summary.green()
            };
            println!("{summary}");

            // A cancelled run is reported separately and uses the conventional
            // exit code for an interrupt. The count includes running tasks that
            // stopped and tasks skipped because cancellation arrived first.
            if cancelled > 0 {
                info!("Run cancelled: {cancelled} task(s) stopped or skipped");
                println!(
                    "{}",
                    format!("Run cancelled: {cancelled} task(s) stopped or skipped.").yellow()
                );
                let _ = std::io::stdout().flush();
                std::process::exit(130);
            }

            // Any failed task or file must be visible to scripts and the caller,
            // even though the remaining tasks were still attempted.
            if failed > 0 || failed_file_count > 0 {
                let _ = std::io::stdout().flush();
                std::process::exit(1);
            }
        }
    }
}
