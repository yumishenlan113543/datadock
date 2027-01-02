//! Command implementations for `datadock`.

pub(crate) mod run;
pub(crate) mod task;

use clap::Subcommand;
use clap_complete::Shell;

use task::TaskAction;

/// Subcommands for `datadock`.
#[derive(Subcommand, Debug)]
pub(crate) enum Commands {
    /// Run the configured tasks.
    Run {
        /// List the files that would be copied without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Manage the task configuration.
    Task {
        /// The configuration action to perform.
        #[command(subcommand)]
        action: TaskAction,
    },
    /// Generate shell completions.
    Completions {
        /// The shell to generate completions for.
        #[arg(value_enum)]
        shell: Shell,
    },
}
