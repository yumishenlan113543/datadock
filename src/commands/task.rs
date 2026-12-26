//! Task management commands for `datadock task`.

use std::path::{Path, PathBuf};

use clap::Subcommand;
use colored::{ColoredString, Colorize};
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

// ---Styling helpers---------------------------------------------------------------

/// Color a task name consistently across the task commands.
fn styled_task_name(name: impl std::fmt::Display) -> ColoredString {
    name.to_string().cyan().bold()
}

/// Color a source path consistently across the task commands.
fn styled_source(path: impl std::fmt::Display) -> ColoredString {
    path.to_string().green()
}

/// Color a destination path consistently across the task commands.
fn styled_destination(path: impl std::fmt::Display) -> ColoredString {
    path.to_string().magenta()
}

/// Format the `scan_contents` field with its dedicated color.
fn styled_scan_contents(scan_contents: bool) -> ColoredString {
    format!("scan_contents={scan_contents}").blue().bold()
}

/// Format the `verify` field with its dedicated color.
fn styled_verify(verify: bool) -> ColoredString {
    format!("verify={verify}").yellow().bold()
}

// ---Formatting helpers------------------------------------------------------------

/// Build the confirmation prompt shown before adding a task.
fn add_confirmation_string(
    name: &str,
    src: &Path,
    dst: &Path,
    scan_contents: bool,
    verify: bool,
) -> String {
    format!(
        "Adding task {} with source {} and destination {} ({}, {}). Continue?",
        styled_task_name(format!("\"{name}\"")),
        styled_source(format!("\"{}\"", src.display())),
        styled_destination(format!("\"{}\"", dst.display())),
        styled_scan_contents(scan_contents),
        styled_verify(verify)
    )
}

/// Build the confirmation prompt shown before removing a task.
fn remove_confirmation_string(task: &Task) -> String {
    format!(
        "Confirm removal of task {} ({} -> {}, {}, {})?",
        styled_task_name(task.name()),
        styled_source(task.src().display()),
        styled_destination(task.dst().display()),
        styled_scan_contents(task.scan_contents()),
        styled_verify(task.verify())
    )
}

/// Format the configured tasks for display, one line per task.
///
/// Returns the lines to print after the startup divider. An empty task list
/// yields a single explanatory line.
fn format_tasks(tasks_list: &TasksList) -> Vec<String> {
    let tasks = tasks_list.tasks();
    if tasks.is_empty() {
        return vec!["No tasks are configured.".yellow().to_string()];
    }

    let mut lines = Vec::with_capacity(tasks.len() + 1);
    lines.push("Configured tasks:".cyan().bold().to_string());
    lines.extend(tasks.iter().map(|task| {
        format!(
            "{} {}: {} -> {}, {}, {}",
            "-".cyan(),
            styled_task_name(task.name()),
            styled_source(task.src().display()),
            styled_destination(task.dst().display()),
            styled_scan_contents(task.scan_contents()),
            styled_verify(task.verify())
        )
    }));
    lines
}

// ---Task management commands------------------------------------------------------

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
        .with_prompt(format!(
            "Enter the {} of the new task",
            "name".cyan().bold()
        ))
        .interact_text()?;
    let src = PathBuf::from(
        Input::<String>::new()
            .with_prompt(format!("Enter the {} directory", "source".green().bold()))
            .interact_text()?,
    );
    let dst = PathBuf::from(
        Input::<String>::new()
            .with_prompt(format!(
                "Enter the {} directory",
                "destination".magenta().bold()
            ))
            .interact_text()?,
    );
    let scan_contents: bool = Confirm::new()
        .with_prompt(format!(
            "{} contents of source directory?",
            "Scan".blue().bold()
        ))
        .default(false)
        .interact()?;
    let verify: bool = Confirm::new()
        .with_prompt(format!(
            "{} file contents in destination after copying?",
            "Verify".yellow().bold()
        ))
        .default(false)
        .interact()?;

    // Print a divider before confirming the task addition.
    print_divider();

    // Confirm with the user before adding the task to the list.
    let confirmation = add_confirmation_string(&name, &src, &dst, scan_contents, verify);
    if Confirm::new()
        .with_prompt(confirmation)
        .default(true)
        .interact()?
    {
        // Add the task directly to the list and persist it.
        tasks_list.add_task(Task::new(name, src, dst, scan_contents, verify)?)?;
        tasks_list.save()?;
        println!("{}", "Task added successfully.".green());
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
        println!("{}", "No tasks to remove.".yellow());
        return Ok(());
    }

    // Label each task with its name and paths.
    let items: Vec<String> = tasks_list
        .tasks()
        .iter()
        .map(|task| {
            format!(
                "{}    ({} -> {})",
                styled_task_name(task.name()),
                styled_source(task.src().display()),
                styled_destination(task.dst().display())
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
    let confirmation = remove_confirmation_string(&tasks_list.tasks()[selection]);
    if Confirm::new()
        .with_prompt(confirmation)
        .default(false)
        .interact()?
    {
        // Remove the task directly and persist the updated list.
        tasks_list.remove_task(selection)?;
        tasks_list.save()?;
        println!("{}", "Task removed successfully.".green());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::temp_dir;

    /// Remove ANSI escape sequences so tests can compare visible text.
    fn strip_ansi(input: &str) -> String {
        let mut output = String::with_capacity(input.len());
        let mut chars = input.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                for ch in chars.by_ref() {
                    if ch == 'm' {
                        break;
                    }
                }
            } else {
                output.push(c);
            }
        }
        output
    }

    /// Restore the global color setting when dropped.
    struct ColorOverride;

    impl ColorOverride {
        fn enable() -> Self {
            colored::control::set_override(true);
            Self
        }
    }

    impl Drop for ColorOverride {
        fn drop(&mut self) {
            colored::control::unset_override();
        }
    }

    #[test]
    fn format_tasks_reports_empty_list() {
        let tasks_list = TasksList::default();
        let lines: Vec<String> = format_tasks(&tasks_list)
            .iter()
            .map(|line| strip_ansi(line))
            .collect();
        assert_eq!(lines, vec!["No tasks are configured."]);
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

        let lines: Vec<String> = format_tasks(&tasks_list)
            .iter()
            .map(|line| strip_ansi(line))
            .collect();
        assert_eq!(
            lines,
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

    #[test]
    fn task_fields_are_colored_in_list_and_confirmations() {
        let _colors = ColorOverride::enable();
        let dir = temp_dir("colored_task_fields");
        let src = dir.join("src");
        let dst = dir.join("dst");

        let mut tasks_list = TasksList::default();
        tasks_list
            .add_task(Task::new("photos".into(), src.clone(), dst.clone(), true, false).unwrap())
            .unwrap();

        let task_line = &format_tasks(&tasks_list)[1];
        assert!(task_line.contains('\x1b'));
        assert!(strip_ansi(task_line).contains(&format!(
            "- photos: {} -> {}, scan_contents=true, verify=false",
            src.display(),
            dst.display()
        )));

        let add_prompt = add_confirmation_string("photos", &src, &dst, true, false);
        assert!(add_prompt.contains('\x1b'));
        assert_eq!(
            strip_ansi(&add_prompt),
            format!(
                "Adding task \"photos\" with source \"{}\" and destination \"{}\" \
                (scan_contents=true, verify=false). Continue?",
                src.display(),
                dst.display()
            )
        );

        let remove_prompt = remove_confirmation_string(&tasks_list.tasks()[0]);
        assert!(remove_prompt.contains('\x1b'));
        assert_eq!(
            strip_ansi(&remove_prompt),
            format!(
                "Confirm removal of task photos ({} -> {}, scan_contents=true, verify=false)?",
                src.display(),
                dst.display()
            )
        );
    }
}
