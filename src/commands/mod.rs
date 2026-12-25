//! Command implementations for `datadock`.

pub(crate) mod task;

use clap::Subcommand;

use task::TaskAction;

/// Subcommands for `datadock`.
#[derive(Subcommand, Debug)]
pub(crate) enum Commands {
    /// Manage the task configuration.
    Task {
        /// The configuration action to perform.
        #[command(subcommand)]
        action: TaskAction,
    },
}
