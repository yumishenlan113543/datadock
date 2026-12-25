//! Task management commands for `datadock task`.

use std::path::PathBuf;

use clap::Subcommand;
use dialoguer::{Confirm, Input, Select};
use log::warn;

use crate::core::task::{Task, TasksList};
use crate::print_divider;

/// Actions for `datadock task`.
#[derive(Subcommand, Debug)]
pub(crate) enum TaskAction {
    /// List the configured tasks.
    List,
    /// Add a task to the config file interactively.
    Add,
    /// Remove a task from the config file interactively.
    Remove,
}

/// Format the configured tasks for display, one line per task.
///
/// Returns the lines to print after the startup divider. An empty task list
/// yields a single explanatory line.
fn format_tasks(tasks_list: &TasksList) -> Vec<String> {
    let tasks = tasks_list.tasks();
    if tasks.is_empty() {
        return vec!["No tasks are configured.".to_string()];
    }

    let mut lines = Vec::with_capacity(tasks.len() + 1);
    lines.push("Configured tasks:".to_string());
    lines.extend(tasks.iter().map(|task| {
        format!(
            "- {}: {} -> {}, scan_contents={}, verify={}",
            task.name(),
            task.src().display(),
            task.dst().display(),
            task.scan_contents(),
            task.verify()
        )
    }));
    lines
}

/// Print the configured tasks to the console.
pub(crate) fn list_tasks(tasks_list: &TasksList) {
    for line in format_tasks(tasks_list) {
        println!("{line}");
    }
}

/// Add a task to the config file interactively.
///
/// Returns an error when a prompt cannot be shown or read (for example, when
/// standard input is not a terminal) or when the task cannot be added or saved.
pub(crate) fn add_task_interactively(tasks_list: &mut TasksList) -> std::io::Result<()> {
    // Ask user for the fields of a new task.
    let name: String = Input::new()
        .with_prompt("Enter the name of the new task")
        .interact_text()?;
    let src = PathBuf::from(
        Input::<String>::new()
            .with_prompt("Enter the source directory")
            .interact_text()?,
    );
    let dst = PathBuf::from(
        Input::<String>::new()
            .with_prompt("Enter the destination directory")
            .interact_text()?,
    );
    let scan_contents: bool = Confirm::new()
        .with_prompt("Scan contents of source directory?")
        .default(false)
        .interact()?;
    let verify: bool = Confirm::new()
        .with_prompt("Verify file contents in destination after copying?")
        .default(false)
        .interact()?;

    // Print a divider before confirming the task addition.
    print_divider();

    // Confirm with the user before adding the task to the list.
    if Confirm::new()
        .with_prompt(format!(
            "Adding task \"{}\" with source \"{}\" and destination \"{}\", {} scanning contents. \
            It will {} verify destination after copying. Continue?",
            name,
            src.display(),
            dst.display(),
            if scan_contents { "" } else { "not" },
            if verify { "" } else { "not" }
        ))
        .default(true)
        .interact()?
    {
        // Add the task directly to the list and persist it.
        tasks_list.add_task(Task::new(name, src, dst, scan_contents, verify)?)?;
        tasks_list.save()?;
        println!("Task added successfully.");
    }

    Ok(())
}

/// Remove a task from the config file interactively.
///
/// Returns an error when a prompt cannot be shown or read (for example, when
/// standard input is not a terminal) or when the task cannot be removed or
/// saved.
pub(crate) fn remove_task_interactively(tasks_list: &mut TasksList) -> std::io::Result<()> {
    // Nothing to remove when no tasks are defined.
    if tasks_list.tasks().is_empty() {
        warn!("No tasks are configured; nothing to remove.");
        println!("No tasks to remove.");
        return Ok(());
    }

    // Label each task with its name and paths.
    let items: Vec<String> = tasks_list
        .tasks()
        .iter()
        .map(|task| {
            format!(
                "{}    ({} -> {})",
                task.name(),
                task.src().display(),
                task.dst().display()
            )
        })
        .collect();

    // Let the user pick the task to remove.
    let selection = Select::new()
        .with_prompt("Select the task to remove")
        .items(&items)
        .default(0)
        .interact()?;

    // Confirm with the user before removing the task from the list.
    if Confirm::new()
        .with_prompt("Confirm removal of the selected task?")
        .default(false)
        .interact()?
    {
        // Remove the task directly and persist the updated list.
        tasks_list.remove_task(selection)?;
        tasks_list.save()?;
        println!("Task removed successfully.");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::temp_dir;

    #[test]
    fn format_tasks_reports_empty_list() {
        let tasks_list = TasksList::default();
        assert_eq!(format_tasks(&tasks_list), vec!["No tasks are configured."]);
    }

    #[test]
    fn format_tasks_includes_task_details() {
        let dir = temp_dir("format_tasks");
        let src = dir.join("src");
        let dst = dir.join("dst");

        let mut tasks_list = TasksList::default();
        tasks_list
            .add_task(Task::new("photos".into(), src.clone(), dst.clone(), true, false).unwrap())
            .unwrap();

        assert_eq!(
            format_tasks(&tasks_list),
            vec![
                "Configured tasks:".to_string(),
                format!(
                    "- photos: {} -> {}, scan_contents=true, verify=false",
                    src.display(),
                    dst.display()
                ),
            ]
        );
    }
}
