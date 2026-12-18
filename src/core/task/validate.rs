//! Task and task-list validation and dependency-ordering logic.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, PathBuf};

use super::{Task, TasksList};

/// Validation logic for [`Task`].
impl Task {
    /// Validate this task's configuration, returning an error when it is
    /// invalid.
    ///
    /// A task is rejected when either path is relative or contains a `..`
    /// component, when a path that exists is not a directory, or when the
    /// source and destination are identical or nested (which would back a
    /// directory up into itself).
    pub(super) fn validate(&self) -> io::Result<()> {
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
}

/// Validation, dependency ordering, and scheduling logic for [`TasksList`].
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
    /// Validate the task list, returning an error when any list-level
    /// constraint is invalid.
    ///
    /// Individual tasks are validated when they are constructed, so this checks
    /// only that names are unique and that the paths do not form a cycle.
    pub(super) fn validate(&self) -> io::Result<()> {
        // Reject duplicate names, which would make progress and result output
        // ambiguous.
        let mut names = HashSet::new();
        for task in &self.tasks {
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
    pub(super) fn build_running_list(&self) -> Vec<Vec<&Task>> {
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
}

#[cfg(test)]
mod build_running_list_tests {
    //! [TasksList::build_running_list] tests.

    use super::*;
    use crate::core::task::test_helpers::task;
    use crate::test_utils::temp_dir;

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
}

#[cfg(test)]
mod task_validation_tests {
    //! [Task]'s construction and validation tests.

    use std::path::Path;

    use super::*;
    use crate::core::task::test_helpers::task;
    use crate::test_utils::{temp_dir, write_file};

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
}

#[cfg(test)]
mod tasks_list_validation_tests {
    //! [TasksList] validation tests.

    use super::*;
    use crate::core::task::test_helpers::task;
    use crate::test_utils::temp_dir;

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
}
