use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use log::{debug, info, warn};
use tempfile::NamedTempFile;

use crate::core::task::{Task, TasksList};

impl Task {
    /// Validate this task's configuration, returning an error when it is
    /// invalid.
    ///
    /// A task is rejected when either path is relative or contains a `..`
    /// component, when a path that exists is not a directory, or when the
    /// source and destination are identical or nested (which would back a
    /// directory up into itself).
    fn validate(&self) -> io::Result<()> {
        let name = self.name();
        let src = self.src();
        let dst = self.dst();

        // Reject relative paths, which are ambiguous about the intended root.
        if !src.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task \"{}\": source path \"{}\" must be absolute",
                    name,
                    src.display()
                ),
            ));
        }
        if !dst.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task \"{}\": destination path \"{}\" must be absolute",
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
                    "Task \"{}\": source path \"{}\" must not contain \"..\"",
                    name,
                    src.display()
                ),
            ));
        }
        if dst.components().any(|c| c == Component::ParentDir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task \"{}\": destination path \"{}\" must not contain \"..\"",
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
                    "Task \"{}\": source path \"{}\" is not a directory",
                    name,
                    src.display()
                ),
            ));
        }
        if dst.exists() && !dst.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Task \"{}\": destination path \"{}\" is not a directory",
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
                    "Task \"{}\": source \"{}\" and destination \"{}\" must not be identical or nested",
                    name,
                    src.display(),
                    dst.display()
                ),
            ));
        }

        Ok(())
    }
}

impl TasksList {
    /// Reload the tasks from the user's `tasks.toml` config file, replacing the
    /// current contents.
    ///
    /// A missing config file is created empty and is not an error.
    pub fn load(&mut self) -> io::Result<()> {
        let config_path = Self::default_config_path()?;
        self.load_from(&config_path)
    }
    /// Write the current task list to the user's `tasks.toml` config file.
    ///
    /// The whole list is serialized as TOML and written atomically, replacing
    /// the file's contents.
    pub fn save(&self) -> io::Result<()> {
        let config_path = Self::default_config_path()?;
        self.save_to(&config_path)
    }
    /// Load tasks from `config_path`, replacing the current contents.
    ///
    /// A missing config file is created empty and is not an error.
    fn load_from(&mut self, config_path: &Path) -> io::Result<()> {
        debug!("Using config file at {}", config_path.display());

        // Ensure the config directory and file exist.
        if let Some(parent) = config_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if !config_path.exists() {
            warn!(
                "Config file not found at \"{}\"; creating an empty one.",
                config_path.display()
            );
            fs::write(config_path, "")?;
        }

        // Read and parse the config file.
        let content = fs::read_to_string(config_path)?;
        let parsed: TasksList = toml::from_str(&content).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Failed to parse {}: {e}", config_path.display()),
            )
        })?;

        // Reject invalid tasks (relative or nested/identical paths) before
        // committing them, so a bad config never replaces a previously-loaded
        // one.
        parsed.validate()?;

        // Commit the parsed, validated tasks.
        *self = parsed;

        info!(
            "Loaded {} task(s) from \"{}\"",
            self.tasks.len(),
            config_path.display()
        );

        Ok(())
    }
    /// Write the current task list to `config_path` as TOML.
    ///
    /// Missing parent directories are created, so this also works before the
    /// config file has ever been loaded. The file is written atomically so a
    /// failed write never truncates the existing config.
    fn save_to(&self, config_path: &Path) -> io::Result<()> {
        // Refuse to persist an invalid list so a bad in-memory state cannot
        // corrupt the config file.
        self.validate()?;

        // Serialize first so a serialization failure leaves the file untouched.
        let content = toml::to_string_pretty(self).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Failed to serialize {}: {e}", config_path.display()),
            )
        })?;

        // Ensure the config directory exists so saving also works before the
        // file has ever been loaded.
        let parent = config_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;

        // Write to a temporary file next to the config and atomically replace
        // it, so a partial write cannot corrupt the existing config.
        let mut tmp = NamedTempFile::new_in(parent)?;
        tmp.write_all(content.as_bytes())?;
        tmp.persist(config_path).map_err(|e| e.error)?;

        debug!(
            "Saved {} task(s) to \"{}\"",
            self.tasks.len(),
            config_path.display()
        );

        Ok(())
    }
    /// Validate the current task list, returning an error if any task is invalid.
    fn validate(&self) -> io::Result<()> {
        // Validate each task individually and reject duplicate names, which
        // would make progress and result output ambiguous.
        let mut names = HashSet::new();
        for task in &self.tasks {
            task.validate()?;
            if !names.insert(task.name()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Duplicate task name \"{}\"", task.name()),
                ));
            }
        }

        // Canonicalize each path (falling back to the raw path when it does not
        // exist yet) so a cycle introduced through a symlink is also caught,
        // matching the nesting check in `Task::validate`.
        let canonical: Vec<(PathBuf, PathBuf)> = self
            .tasks
            .iter()
            .map(|task| {
                (
                    fs::canonicalize(task.src()).unwrap_or_else(|_| task.src().to_path_buf()),
                    fs::canonicalize(task.dst()).unwrap_or_else(|_| task.dst().to_path_buf()),
                )
            })
            .collect();

        // Build a directed graph of task paths, with each task's source pointing
        // to its destination. A cycle means tasks would copy into each other's
        // sources.
        let mut graph: HashMap<&Path, Vec<&Path>> = HashMap::new();
        for (src, dst) in &canonical {
            graph.entry(src.as_path()).or_default().push(dst.as_path());
            graph.entry(dst.as_path()).or_default();
        }

        // Perform a DFS from each node in the graph to detect cycles. The
        // recursion stack is cleared between start nodes; `visited` is shared
        // because a fully processed node never needs to be explored again.
        let mut visited: HashSet<&Path> = HashSet::new();
        let mut rec_stack: Vec<&Path> = Vec::new();
        for &start_node in graph.keys() {
            rec_stack.clear();
            // If a cycle is detected, report the full cycle in order.
            if let Some(cycle) = Self::has_cycle(start_node, &graph, &mut visited, &mut rec_stack) {
                let mut reported: Vec<String> = cycle
                    .iter()
                    .map(|node| node.display().to_string())
                    .collect();
                // Close the loop so the report ends where it started.
                if let Some(first) = reported.first().cloned() {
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
    /// Return the cycle found by a DFS from `node`, if one exists.
    ///
    /// The returned paths follow the directed edges of `graph` in cycle order,
    /// starting at the node the back edge points to and ending at its
    /// predecessor (the caller closes the loop when reporting).
    fn has_cycle<'a>(
        node: &'a Path, // The current node being visited in the DFS.
        graph: &HashMap<&'a Path, Vec<&'a Path>>,
        visited: &mut HashSet<&'a Path>, // Tracks nodes that have been fully processed.
        rec_stack: &mut Vec<&'a Path>, // The current DFS path, used to detect and report back edges.
    ) -> Option<Vec<&'a Path>> {
        // If the node is already on the current path, the path since its first
        // occurrence is a cycle.
        if let Some(start) = rec_stack.iter().position(|&on_stack| on_stack == node) {
            return Some(rec_stack[start..].to_vec());
        }

        // If the node has already been visited and fully processed, skip it.
        if visited.contains(node) {
            return None;
        }

        // Mark the current node as visited and add it to the recursion stack.
        rec_stack.push(node);

        // Recursively visit all the neighbors of the current node.
        if let Some(neighbors) = graph.get(node) {
            for &neighbor in neighbors {
                if let Some(cycle) = Self::has_cycle(neighbor, graph, visited, rec_stack) {
                    return Some(cycle);
                }
            }
        }

        // Remove the node from the recursion stack and mark it as fully processed.
        rec_stack.pop();
        visited.insert(node);

        None
    }
    /// Resolve the platform-specific path to the `tasks.toml` config file.
    fn default_config_path() -> io::Result<std::path::PathBuf> {
        // Resolve the platform-specific config directory for this application.
        let dirs = directories::ProjectDirs::from("", "", env!("CARGO_CRATE_NAME")).ok_or(
            io::Error::new(io::ErrorKind::NotFound, "Can't find the project directory."),
        )?;
        Ok(dirs.config_dir().join("tasks.toml"))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// Build a unique, per-test temp directory that is safe to write to and
    /// clean up afterwards.
    fn temp_dir(test_name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "datadock_test_{}_{}",
            std::process::id(),
            test_name
        ));
        // Start from a clean slate in case a previous run left files behind.
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    /// Render `path` for embedding in a TOML basic string.
    ///
    /// Windows paths contain backslashes, which are escape characters in TOML,
    /// so use forward slashes instead; `PathBuf` accepts them on every
    /// platform.
    fn toml_path(path: &std::path::Path) -> String {
        path.to_string_lossy().replace('\\', "/")
    }

    /// Create a file at `path` (and its parent directories) with `contents`.
    fn write_file(path: &std::path::Path, contents: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    /// Build a [`Task`] pointing at the given source and destination paths.
    fn task(name: &str, src: &std::path::Path, dst: &std::path::Path) -> Task {
        Task::new(
            name.to_string(),
            src.to_path_buf(),
            dst.to_path_buf(),
            true,
            false,
        )
    }

    #[test]
    fn default_has_no_tasks() {
        let list = TasksList::default();
        assert!(list.tasks.is_empty());
    }

    #[test]
    fn validate_rejects_relative_src() {
        let root = temp_dir("validate_relative_src");
        let t = task(
            "t",
            Path::new("photos"),
            &root.join("backup").join("photos"),
        );
        assert!(t.validate().is_err());
    }

    #[test]
    fn validate_rejects_relative_dst() {
        let root = temp_dir("validate_relative_dst");
        let t = task(
            "t",
            &root.join("home").join("user").join("photos"),
            Path::new("backup"),
        );
        assert!(t.validate().is_err());
    }

    #[test]
    fn validate_rejects_src_with_parent_dir() {
        let root = temp_dir("validate_src_parent_dir");
        let t = task(
            "t",
            &root
                .join("home")
                .join("user")
                .join("photos")
                .join("..")
                .join("other"),
            &root.join("backup").join("photos"),
        );
        assert!(t.validate().is_err());
    }

    #[test]
    fn validate_rejects_dst_with_parent_dir() {
        let root = temp_dir("validate_dst_parent_dir");
        let t = task(
            "t",
            &root.join("home").join("user").join("photos"),
            &root.join("backup").join("..").join("photos"),
        );
        assert!(t.validate().is_err());
    }

    #[test]
    fn validate_rejects_identical_paths() {
        let root = temp_dir("validate_identical");
        let path = root.join("home").join("user").join("photos");
        let t = task("t", &path, &path);
        assert!(t.validate().is_err());
    }

    #[test]
    fn validate_rejects_dst_nested_in_src() {
        let root = temp_dir("validate_dst_nested");
        let src = root.join("home").join("user").join("photos");
        let t = task("t", &src, &src.join("backup"));
        assert!(t.validate().is_err());
    }

    #[test]
    fn validate_rejects_src_nested_in_dst() {
        let root = temp_dir("validate_src_nested");
        let dst = root.join("home").join("user").join("photos");
        let t = task("t", &dst.join("sub"), &dst);
        assert!(t.validate().is_err());
    }

    #[test]
    fn validate_accepts_sibling_paths() {
        let root = temp_dir("validate_siblings");
        let t = task(
            "t",
            &root.join("home").join("user").join("photos"),
            &root.join("backup").join("photos"),
        );
        assert!(t.validate().is_ok());
    }

    #[test]
    fn validate_rejects_src_that_is_a_file() {
        let root = temp_dir("validate_src_file");
        let src = root.join("not_a_dir");
        write_file(&src, b"x");

        let t = task("t", &src, &root.join("backup"));
        assert!(t.validate().is_err());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn validate_rejects_dst_that_is_a_file() {
        let root = temp_dir("validate_dst_file");
        let dst = root.join("not_a_dir");
        write_file(&dst, b"x");

        let t = task("t", &root.join("photos"), &dst);
        assert!(t.validate().is_err());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn validate_accepts_missing_directories() {
        let root = temp_dir("validate_missing_dirs");
        fs::create_dir_all(&root).unwrap();

        // Missing paths are allowed so a task on an unmounted drive can be
        // skipped at run time instead of rejecting the whole config.
        let t = task("t", &root.join("photos"), &root.join("backup"));
        assert!(t.validate().is_ok());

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
        let t = task("t", &src, &link.join("backup"));
        assert!(t.validate().is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn validate_rejects_duplicate_task_names() {
        let root = temp_dir("validate_duplicate_task_names");
        let list = TasksList {
            tasks: vec![
                task("photos", &root.join("a"), &root.join("backup").join("a")),
                task("photos", &root.join("b"), &root.join("backup").join("b")),
            ],
        };
        assert!(list.validate().is_err());
    }

    #[test]
    fn validate_accepts_distinct_task_names() {
        let root = temp_dir("validate_distinct_task_names");
        let list = TasksList {
            tasks: vec![
                task("photos", &root.join("a"), &root.join("backup").join("a")),
                task("docs", &root.join("b"), &root.join("backup").join("b")),
            ],
        };
        assert!(list.validate().is_ok());
    }

    #[test]
    fn deserializes_empty_toml() {
        let list: TasksList = toml::from_str("").unwrap();
        assert!(list.tasks.is_empty());
    }

    #[test]
    fn deserializes_missing_tasks_field() {
        let list: TasksList = toml::from_str("other = 42").unwrap();
        assert!(list.tasks.is_empty());
    }

    #[test]
    fn deserializes_multiple_tasks() {
        let dir = temp_dir("deserializes_multiple_tasks");
        let toml = format!(
            r#"
            [[tasks]]
            name = "photos"
            src = "{}"
            dst = "{}"
            scan_contents = true

            [[tasks]]
            name = "docs"
            src = "{}"
            dst = "{}"
            scan_contents = false
        "#,
            toml_path(&dir.join("photos")),
            toml_path(&dir.join("backup").join("photos")),
            toml_path(&dir.join("docs")),
            toml_path(&dir.join("backup").join("docs")),
        );
        let list: TasksList = toml::from_str(&toml).unwrap();
        assert_eq!(list.tasks.len(), 2);
    }

    #[test]
    fn deserializes_verify_flag_and_defaults_to_false() {
        let dir = temp_dir("deserializes_verify_flag");
        let toml = format!(
            r#"
            [[tasks]]
            name = "verified"
            src = "{}"
            dst = "{}"
            verify = true

            [[tasks]]
            name = "unverified"
            src = "{}"
            dst = "{}"
        "#,
            toml_path(&dir.join("photos")),
            toml_path(&dir.join("backup").join("photos")),
            toml_path(&dir.join("docs")),
            toml_path(&dir.join("backup").join("docs")),
        );
        let list: TasksList = toml::from_str(&toml).unwrap();

        // `verify` is optional and defaults to `false`, and an explicit value
        // survives a round trip through the serializer.
        let serialized = toml::to_string_pretty(&list).unwrap();
        assert!(serialized.contains("verify = true"));
        assert!(serialized.contains("verify = false"));
    }

    #[test]
    fn load_from_creates_missing_file() {
        let dir = temp_dir("creates_missing_file");
        let config_path = dir.join("tasks.toml");

        let mut list = TasksList::default();
        list.load_from(&config_path).unwrap();

        assert!(config_path.exists());
        assert!(list.tasks.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_from_creates_parent_directories() {
        let dir = temp_dir("creates_parent_directories");
        let config_path = dir.join("nested").join("deep").join("tasks.toml");

        let mut list = TasksList::default();
        list.load_from(&config_path).unwrap();

        assert!(config_path.exists());
        assert!(list.tasks.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_creates_parent_directories_and_round_trips() {
        let dir = temp_dir("save_creates_parents");
        let config_path = dir.join("nested").join("deep").join("tasks.toml");
        let src = dir.join("photos");
        let dst = dir.join("backup").join("photos");

        let mut list = TasksList::default();
        list.tasks.push(Task::new(
            "photos".into(),
            src.clone(),
            dst.clone(),
            true,
            false,
        ));
        list.save_to(&config_path).unwrap();

        assert!(config_path.exists());
        let content = fs::read_to_string(&config_path).unwrap();
        assert!(content.contains("name = \"photos\""));
        assert!(content.contains("scan_contents = true"));

        // The written file must load back into an equivalent list.
        let mut reloaded = TasksList::default();
        reloaded.load_from(&config_path).unwrap();
        assert_eq!(reloaded.tasks.len(), 1);
        assert_eq!(reloaded.tasks[0].name(), "photos");
        assert_eq!(reloaded.tasks[0].src(), src.as_path());
        assert_eq!(reloaded.tasks[0].dst(), dst.as_path());
        assert_eq!(
            toml::to_string_pretty(&reloaded).unwrap(),
            toml::to_string_pretty(&list).unwrap()
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_overwrites_existing_file_and_saves_empty_list() {
        let dir = temp_dir("save_overwrites");
        let config_path = dir.join("tasks.toml");

        fs::create_dir_all(&dir).unwrap();
        fs::write(&config_path, "not [ valid toml").unwrap();

        let list = TasksList::default();
        list.save_to(&config_path).unwrap();

        // An empty list must load cleanly after replacing the invalid file.
        let mut reloaded = TasksList::default();
        reloaded.load_from(&config_path).unwrap();
        assert!(reloaded.tasks.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_rejects_invalid_task_without_writing() {
        let dir = temp_dir("save_rejects_invalid");
        let config_path = dir.join("tasks.toml");

        fs::create_dir_all(&dir).unwrap();
        let original = "# untouched\n";
        fs::write(&config_path, original).unwrap();

        let mut list = TasksList::default();
        list.tasks.push(Task::new(
            "photos".into(),
            PathBuf::from("relative/photos"),
            dir.join("backup"),
            true,
            false,
        ));

        let result = list.save_to(&config_path);

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read_to_string(&config_path).unwrap(), original);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_from_reads_existing_tasks() {
        let dir = temp_dir("reads_existing_tasks");
        let config_path = dir.join("tasks.toml");

        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &config_path,
            format!(
                r#"
                [[tasks]]
                name = "photos"
                src = "{}"
                dst = "{}"
                scan_contents = true
            "#,
                toml_path(&dir.join("photos")),
                toml_path(&dir.join("backup").join("photos")),
            ),
        )
        .unwrap();

        let mut list = TasksList::default();
        list.load_from(&config_path).unwrap();

        assert_eq!(list.tasks.len(), 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_from_replaces_previous_contents() {
        let dir = temp_dir("replaces_previous_contents");
        let config_path = dir.join("tasks.toml");
        fs::create_dir_all(&dir).unwrap();

        fs::write(
            &config_path,
            format!(
                r#"
                [[tasks]]
                name = "photos"
                src = "{}"
                dst = "{}"
                scan_contents = true
            "#,
                toml_path(&dir.join("a")),
                toml_path(&dir.join("b")),
            ),
        )
        .unwrap();

        let mut list = TasksList::default();
        list.load_from(&config_path).unwrap();
        assert_eq!(list.tasks.len(), 1);

        // Overwrite the file with an empty config and reload; the previous
        // task list must be discarded.
        fs::write(&config_path, "").unwrap();
        list.load_from(&config_path).unwrap();
        assert!(list.tasks.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_writes_new_task() {
        let dir = temp_dir("save_new_task");
        let config_path = dir.join("tasks.toml");
        let src = dir.join("photos");
        let dst = dir.join("backup").join("photos");

        let mut list = TasksList::default();
        list.load_from(&config_path).unwrap();
        list.tasks.push(Task::new(
            "photos".into(),
            src.clone(),
            dst.clone(),
            true,
            false,
        ));
        list.save_to(&config_path).unwrap();

        assert_eq!(list.tasks.len(), 1);

        let content = fs::read_to_string(&config_path).unwrap();
        assert!(content.contains("name = \"photos\""));
        assert!(content.contains("scan_contents = true"));

        // The written file must remain loadable.
        let mut reloaded = TasksList::default();
        reloaded.load_from(&config_path).unwrap();
        assert_eq!(reloaded.tasks.len(), 1);
        assert_eq!(reloaded.tasks[0].src(), src.as_path());
        assert_eq!(reloaded.tasks[0].dst(), dst.as_path());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_preserves_existing_tasks_when_adding() {
        let dir = temp_dir("save_preserves_existing");
        let config_path = dir.join("tasks.toml");
        fs::create_dir_all(&dir).unwrap();

        let existing_src = dir.join("docs");
        let existing_dst = dir.join("backup").join("docs");
        fs::write(
            &config_path,
            format!(
                r#"
                [[tasks]]
                name = "docs"
                src = "{}"
                dst = "{}"
                scan_contents = true
            "#,
                toml_path(&existing_src),
                toml_path(&existing_dst),
            ),
        )
        .unwrap();

        let src = dir.join("photos");
        let dst = dir.join("backup").join("photos");
        let mut list = TasksList::default();
        list.load_from(&config_path).unwrap();
        list.tasks
            .push(Task::new("photos".into(), src, dst, false, false));
        list.save_to(&config_path).unwrap();

        assert_eq!(list.tasks.len(), 2);

        let mut reloaded = TasksList::default();
        reloaded.load_from(&config_path).unwrap();
        assert_eq!(reloaded.tasks.len(), 2);

        let content = fs::read_to_string(&config_path).unwrap();
        assert!(content.contains("name = \"docs\""));
        assert!(content.contains("name = \"photos\""));
        assert!(content.contains("scan_contents = false"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_after_removing_task_keeps_other_tasks() {
        let dir = temp_dir("remove_only_selected");
        let config_path = dir.join("tasks.toml");
        fs::create_dir_all(&dir).unwrap();

        let first_src = dir.join("photos");
        let first_dst = dir.join("backup").join("photos");
        let second_src = dir.join("docs");
        let second_dst = dir.join("backup").join("docs");
        fs::write(
            &config_path,
            format!(
                r#"
                [[tasks]]
                name = "photos"
                src = "{}"
                dst = "{}"
                scan_contents = true

                [[tasks]]
                name = "docs"
                src = "{}"
                dst = "{}"
                scan_contents = false
            "#,
                toml_path(&first_src),
                toml_path(&first_dst),
                toml_path(&second_src),
                toml_path(&second_dst),
            ),
        )
        .unwrap();

        let mut list = TasksList::default();
        list.load_from(&config_path).unwrap();
        list.tasks.remove(0);
        list.save_to(&config_path).unwrap();

        assert_eq!(list.tasks.len(), 1);
        assert_eq!(list.tasks[0].name(), "docs");

        // The written file must remain loadable and contain only the survivor.
        let mut reloaded = TasksList::default();
        reloaded.load_from(&config_path).unwrap();
        assert_eq!(reloaded.tasks.len(), 1);
        assert_eq!(reloaded.tasks[0].name(), "docs");

        let content = fs::read_to_string(&config_path).unwrap();
        assert!(!content.contains("name = \"photos\""));
        assert!(content.contains("name = \"docs\""));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_after_removing_last_task_writes_empty_list() {
        let dir = temp_dir("remove_last");
        let config_path = dir.join("tasks.toml");
        let src = dir.join("photos");
        let dst = dir.join("backup").join("photos");

        let mut list = TasksList::default();
        list.load_from(&config_path).unwrap();
        list.tasks.push(Task::new(
            "photos".into(),
            src.clone(),
            dst.clone(),
            true,
            false,
        ));
        list.save_to(&config_path).unwrap();
        list.tasks.remove(0);
        list.save_to(&config_path).unwrap();

        assert!(list.tasks.is_empty());

        // An empty task list must still load cleanly.
        let mut reloaded = TasksList::default();
        reloaded.load_from(&config_path).unwrap();
        assert!(reloaded.tasks.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_from_errors_on_invalid_toml() {
        let dir = temp_dir("errors_on_invalid_toml");
        let config_path = dir.join("tasks.toml");

        fs::create_dir_all(&dir).unwrap();
        fs::write(&config_path, "not [ valid toml").unwrap();

        let mut list = TasksList::default();
        let result = list.load_from(&config_path);

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_from_rejects_missing_required_fields() {
        let dir = temp_dir("rejects_missing_required_fields");
        fs::create_dir_all(&dir).unwrap();
        let src = toml_path(&dir.join("photos"));
        let dst = toml_path(&dir.join("backup").join("photos"));

        let cases = [
            (
                "name",
                format!(
                    r#"
                    [[tasks]]
                    src = "{src}"
                    dst = "{dst}"
                "#
                ),
            ),
            (
                "src",
                format!(
                    r#"
                    [[tasks]]
                    name = "photos"
                    dst = "{dst}"
                "#
                ),
            ),
            (
                "dst",
                format!(
                    r#"
                    [[tasks]]
                    name = "photos"
                    src = "{src}"
                "#
                ),
            ),
        ];

        for (field, toml) in cases {
            let config_path = dir.join(format!("missing_{field}.toml"));
            fs::write(&config_path, toml).unwrap();

            let mut list = TasksList::default();
            let result = list.load_from(&config_path);

            assert!(result.is_err(), "missing `{field}` should be rejected");
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_from_defaults_missing_optional_fields() {
        let dir = temp_dir("defaults_missing_optional_fields");
        let config_path = dir.join("tasks.toml");
        let src = toml_path(&dir.join("photos"));
        let dst = toml_path(&dir.join("backup").join("photos"));

        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &config_path,
            format!(
                r#"
                [[tasks]]
                name = "photos"
                src = "{src}"
                dst = "{dst}"
            "#
            ),
        )
        .unwrap();

        let mut list = TasksList::default();
        list.load_from(&config_path).unwrap();

        assert_eq!(list.tasks.len(), 1);
        let serialized = toml::to_string(&list.tasks[0]).unwrap();
        assert!(serialized.contains("scan_contents = false"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_from_rejects_relative_path() {
        let dir = temp_dir("rejects_relative_path");
        let config_path = dir.join("tasks.toml");

        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &config_path,
            format!(
                r#"
                [[tasks]]
                name = "photos"
                src = "photos"
                dst = "{}"
                scan_contents = true
            "#,
                toml_path(&dir.join("backup").join("photos")),
            ),
        )
        .unwrap();

        let mut list = TasksList::default();
        let result = list.load_from(&config_path);

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_from_rejects_nested_paths() {
        let dir = temp_dir("rejects_nested_paths");
        let config_path = dir.join("tasks.toml");

        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &config_path,
            format!(
                r#"
                [[tasks]]
                name = "photos"
                src = "{}"
                dst = "{}"
                scan_contents = true
            "#,
                toml_path(&dir.join("photos")),
                toml_path(&dir.join("photos").join("backup")),
            ),
        )
        .unwrap();

        let mut list = TasksList::default();
        let result = list.load_from(&config_path);

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_from_rejects_cycles() {
        let dir = temp_dir("rejects_cycles");
        let config_path = dir.join("tasks.toml");
        let a = toml_path(&dir.join("a"));
        let b = toml_path(&dir.join("b"));

        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &config_path,
            format!(
                r#"
                [[tasks]]
                name = "a-to-b"
                src = "{a}"
                dst = "{b}"

                [[tasks]]
                name = "b-to-a"
                src = "{b}"
                dst = "{a}"
            "#
            ),
        )
        .unwrap();

        let mut list = TasksList::default();
        let result = list.load_from(&config_path);

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        // A rejected config must not replace the previous contents.
        assert!(list.tasks.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_from_accepts_task_chain() {
        let dir = temp_dir("accepts_task_chain");
        let config_path = dir.join("tasks.toml");
        let a = toml_path(&dir.join("a"));
        let b = toml_path(&dir.join("b"));
        let c = toml_path(&dir.join("c"));

        fs::create_dir_all(&dir).unwrap();
        fs::write(
            &config_path,
            format!(
                r#"
                [[tasks]]
                name = "a-to-b"
                src = "{a}"
                dst = "{b}"

                [[tasks]]
                name = "b-to-c"
                src = "{b}"
                dst = "{c}"
            "#
            ),
        )
        .unwrap();

        let mut list = TasksList::default();
        list.load_from(&config_path).unwrap();

        // A chain is not a cycle, so it must load successfully.
        assert_eq!(list.tasks.len(), 2);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn load_from_rejects_cycle_through_symlink() {
        let dir = temp_dir("rejects_symlink_cycle");
        let config_path = dir.join("tasks.toml");
        let real_a = dir.join("real_a");
        let real_b = dir.join("real_b");
        let link_b = dir.join("link_b");

        fs::create_dir_all(&real_a).unwrap();
        fs::create_dir_all(&real_b).unwrap();
        std::os::unix::fs::symlink(&real_b, &link_b).unwrap();

        // `link_b` resolves to `real_b`, so these two tasks form a cycle only
        // after canonicalization.
        fs::write(
            &config_path,
            format!(
                r#"
                [[tasks]]
                name = "a-to-b"
                src = "{}"
                dst = "{}"

                [[tasks]]
                name = "b-to-a"
                src = "{}"
                dst = "{}"
            "#,
                toml_path(&real_a),
                toml_path(&link_b),
                toml_path(&real_b),
                toml_path(&real_a),
            ),
        )
        .unwrap();

        let mut list = TasksList::default();
        let result = list.load_from(&config_path);

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_rejects_cycle_without_writing() {
        let dir = temp_dir("save_rejects_cycle");
        let config_path = dir.join("tasks.toml");
        let a = dir.join("a");
        let b = dir.join("b");

        fs::create_dir_all(&dir).unwrap();
        let original = "# untouched\n";
        fs::write(&config_path, original).unwrap();

        let list = TasksList {
            tasks: vec![
                Task::new("a-to-b".into(), a.clone(), b.clone(), true, false),
                Task::new("b-to-a".into(), b, a, true, false),
            ],
        };

        let result = list.save_to(&config_path);

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read_to_string(&config_path).unwrap(), original);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_persist_failure_leaves_destination_unchanged() {
        let dir = temp_dir("save_persist_failure");
        let config_path = dir.join("tasks.toml");

        // Make the destination a directory so the atomic replace cannot
        // overwrite it with the config file.
        fs::create_dir_all(&config_path).unwrap();

        let list = TasksList::default();
        let result = list.save_to(&config_path);

        assert!(result.is_err());
        assert!(config_path.is_dir());

        fs::remove_dir_all(&dir).unwrap();
    }
}
