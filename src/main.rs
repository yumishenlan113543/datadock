mod commands;
mod config;
mod core;
#[cfg(test)]
mod test_utils;

use clap::{CommandFactory, Parser};
use colored::Colorize;
use log::{error, info};
use terminal_size::{Width, terminal_size};

use commands::Commands;
use commands::run::run;
use commands::task::{TaskAction, add_task_interactively, list_tasks, remove_task_interactively};
use core::task::TasksList;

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
    eprintln!("{}", format!("{console_message}: {err}").red());
    std::process::exit(1);
}

/// Command-line arguments for `datadock`.
#[derive(Parser, Debug)]
#[command(
    name = env!("CARGO_BIN_NAME"),
    version,
    about = "Back up source directories to destination directories."
)]
struct Cli {
    /// The subcommand to run.
    #[command(subcommand)]
    command: Commands,
}

/// Run a `datadock` command: list, add, or remove tasks in the config file, or
/// load the configured tasks and run/dry-run them, logging progress and results
/// to the log file and printing a summary to the console.
fn main() {
    // Parse command-line arguments.
    let cli = Cli::parse();

    // Generate shell completions and exit before loading config or logging.
    if let Commands::Completions { shell } = &cli.command {
        let mut command = Cli::command();
        clap_complete::generate(
            *shell,
            &mut command,
            env!("CARGO_BIN_NAME"),
            &mut std::io::stdout(),
        );
        return;
    }

    // Initialize the file logger.
    if let Err(e) = init_file_logger() {
        eprintln!("{}", format!("Failed to initialize logging: {e}").red());
        std::process::exit(1);
    }

    // Load the tasks list.
    println!("{}", "Loading the tasks...".cyan());
    let mut tasks_list = TasksList::default();
    tasks_list.load().unwrap_or_else(|e| {
        error!("Failed to load tasks: {e}");
        eprintln!("{}", format!("Failed to load tasks: {e}").red());
        std::process::exit(1);
    });
    info!("Successfully loaded {} task(s)", tasks_list.tasks().len());
    println!(
        "{}",
        format!("Successfully loaded {} task(s)", tasks_list.tasks().len()).green()
    );

    // Print a divider.
    print_divider();

    // Handle the subcommand.
    match cli.command {
        // Run the configured tasks or perform a dry run of them.
        Commands::Run { dry_run } => run(&tasks_list, dry_run),
        // List, add, or remove tasks in the config file.
        Commands::Task { action } => match action {
            TaskAction::List => list_tasks(&tasks_list),
            TaskAction::Add => add_task_interactively(&mut tasks_list)
                .unwrap_or_else(|e| exit_with_error("Failed to add task", "Error adding task", e)),
            TaskAction::Remove => remove_task_interactively(&mut tasks_list).unwrap_or_else(|e| {
                exit_with_error("Failed to remove task", "Error removing task", e)
            }),
        },
        // Handled above before loading tasks.
        Commands::Completions { .. } => unreachable!(),
    }
}
