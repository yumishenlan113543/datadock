mod commands;
mod config;
mod core;
#[cfg(test)]
mod test_utils;

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::Parser;
use indicatif::MultiProgress;
use log::{error, info, warn};
use terminal_size::{Width, terminal_size};

use commands::Commands;
use commands::task::{TaskAction, add_task_interactively, list_tasks, remove_task_interactively};
use core::task::{TaskListOutcome, TasksList};

/// Configure a file-only logger that writes to `app.log` in the platform user
/// data directory (e.g. `~/.local/share/datadock/app.log` on Linux).
///
/// The log file is truncated each run. The level defaults to `Info` and can be
/// overridden with `RUST_LOG`.
fn init_file_logger() -> std::io::Result<()> {
    // Resolve the application's platform-specific directories.
    let dirs = directories::ProjectDirs::from("", "", env!("CARGO_CRATE_NAME"))
        .ok_or_else(|| std::io::Error::other("Unable to determine the application directory."))?;
    // The data directory is where the log file is written.
    let dir = dirs.data_dir();
    std::fs::create_dir_all(dir)?;

    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dir.join("app.log"))?;

    env_logger::Builder::new()
        .filter_level(log::LevelFilter::Info)
        .parse_default_env()
        .target(env_logger::Target::Pipe(Box::new(file)))
        .init();

    info!(
        "File logger initialized at {}",
        dir.join("app.log").display()
    );
    Ok(())
}

/// Print a full-width divider, falling back to 80 columns if the terminal
/// width is unavailable.
fn print_divider() {
    let width = terminal_size()
        .map(|(Width(w), _)| w as usize)
        .unwrap_or(80);
    println!("{}", "─".repeat(width));
}

/// Log and print an error, then exit with code `1`.
fn exit_with_error(log_message: &str, console_message: &str, err: impl std::fmt::Display) -> ! {
    log::error!("{log_message}: {err}");
    eprintln!("{console_message}: {err}");
    std::process::exit(1);
}

/// Run the configured tasks or perform a dry run of them, logging progress and
/// results to the log file and printing a summary to the console.
///
/// When running tasks (as opposed to a dry run), Ctrl-C requests cooperative
/// cancellation through a shared flag. Each running task finishes its current
/// file and then stops; tasks that have not started are skipped. Additional
/// Ctrl-C presses are ignored, and a cancelled run exits with code `130`.
fn run(tasks_list: &TasksList, dry_run: bool) {
    // Nothing to do when no tasks are defined.
    if tasks_list.tasks().is_empty() {
        warn!("No tasks are configured; nothing to run.");
        println!("No tasks to run.");
        return;
    }

    // Run the tasks or perform a dry run.
    match dry_run {
        true => {
            // Perform a dry run of every task, printing the results to the console.
            println!("Performing a dry run of every task...");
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
                eprintln!("Failed to set Ctrl-C handler: {e}");
                std::process::exit(1);
            });

            // Run the tasks.
            println!("Running the tasks...");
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
                eprintln!("{error}");
            }
            for (task_name, panic) in thread_panics {
                error!("Task `{task_name}`: worker thread panicked: {panic:?}");
                eprintln!("Task `{task_name}`: worker thread panicked: {panic:?}");
            }
            for (failed_file, error_message) in failed_files {
                eprintln!(
                    "Failed to copy file \"{}\": {error_message}",
                    failed_file.display()
                )
            }

            // Print a divider and a summary of the run results.
            print_divider();
            info!(
                "Run finished: {succeeded} task(s) succeeded, \
                        {failed} task(s) failed, {failed_file_count} file(s) failed"
            );
            println!(
                "Run finished: {succeeded} task(s) succeeded, \
                        {failed} task(s) failed, {failed_file_count} file(s) failed."
            );

            // A cancelled run is reported separately and uses the conventional
            // exit code for an interrupt. The count includes running tasks that
            // stopped and tasks skipped because cancellation arrived first.
            if cancelled > 0 {
                info!("Run cancelled: {cancelled} task(s) stopped or skipped");
                println!("Run cancelled: {cancelled} task(s) stopped or skipped.");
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

/// Command-line arguments for `datadock`.
#[derive(Parser, Debug)]
#[command(
    name = env!("CARGO_CRATE_NAME"),
    version,
    about = "Back up source directories to destination directories."
)]
struct Cli {
    /// The subcommand to run.
    #[command(subcommand)]
    command: Option<Commands>,
    /// List the files that would be copied without changing anything.
    #[arg(long)]
    dry_run: bool,
}

/// Run a `datadock` command: list, add, or remove tasks in the config file, or
/// load the configured tasks and run/dry-run them, logging progress and results
/// to the log file and printing a summary to the console.
fn main() {
    // Parse command-line arguments.
    let cli = Cli::parse();

    // Initialize the file logger.
    if let Err(e) = init_file_logger() {
        eprintln!("Failed to initialize logging: {e}");
        std::process::exit(1);
    }

    // Load the tasks list.
    println!("Loading the tasks...");
    let mut tasks_list = TasksList::default();
    tasks_list.load().unwrap_or_else(|e| {
        error!("Failed to load tasks: {e}");
        eprintln!("Failed to load tasks: {e}");
        std::process::exit(1);
    });
    info!("Successfully loaded {} task(s)", tasks_list.tasks().len());
    println!("Successfully loaded {} task(s)", tasks_list.tasks().len());

    // Print a divider.
    print_divider();

    // Handle the subcommand or run the tasks.
    match cli.command {
        // List, add, or remove tasks in the config file.
        Some(Commands::Task { action }) => match action {
            TaskAction::List => list_tasks(&tasks_list),
            TaskAction::Add => add_task_interactively(&mut tasks_list)
                .unwrap_or_else(|e| exit_with_error("Failed to add task", "Error adding task", e)),
            TaskAction::Remove => remove_task_interactively(&mut tasks_list).unwrap_or_else(|e| {
                exit_with_error("Failed to remove task", "Error removing task", e)
            }),
        },
        // Run the configured tasks or perform a dry run of them if there is no subcommand specified.
        None => run(&tasks_list, cli.dry_run),
    }
}
