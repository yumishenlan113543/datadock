use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use log::{debug, info, warn};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::core::task::{Task, TasksList};

/// The on-disk representation of a single task in `tasks.toml`.
#[derive(Debug, Deserialize, Serialize)]
struct RawTask {
    /// Human-readable name of the task.
    name: String,
    /// Source path to copy from.
    src: PathBuf,
    /// Destination path to copy to.
    dst: PathBuf,
    /// Whether to compare file contents when deciding what to copy.
    ///
    /// Defaults to `false` when omitted from the config file.
    #[serde(default)]
    scan_contents: bool,
    /// Whether to verify copied files against their source afterwards.
    ///
    /// Defaults to `false` when omitted from the config file.
    #[serde(default)]
    verify: bool,
}

/// The on-disk representation of the `tasks.toml` config file.
#[derive(Debug, Default, Deserialize, Serialize)]
struct RawTasksList {
    /// The configured tasks; an empty or missing list means "nothing to do".
    #[serde(default)]
    tasks: Vec<RawTask>,
}

/// [Task]'s serialization storage logic.
impl Task {
    /// Create a new task from its raw representation ([RawTask]), validating it
    /// before returning.
    fn from_raw(raw: RawTask) -> io::Result<Self> {
        Self::new(raw.name, raw.src, raw.dst, raw.scan_contents, raw.verify)
    }
    /// Convert the task to its raw representation ([RawTask]).
    fn to_raw(&self) -> RawTask {
        RawTask {
            name: self.name().to_owned(),
            src: self.src().to_path_buf(),
            dst: self.dst().to_path_buf(),
            scan_contents: self.scan_contents(),
            verify: self.verify(),
        }
    }
}

/// [TasksList]'s serialization storage logic.
impl TasksList {
    /// Convert the task list to its on-disk representation ([RawTasksList]).
    fn to_raw(&self) -> RawTasksList {
        RawTasksList {
            tasks: self.tasks().iter().map(Task::to_raw).collect(),
        }
    }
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
        let parsed: RawTasksList = toml::from_str(&content).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Failed to parse {}: {e}", config_path.display()),
            )
        })?;

        // Commit the parsed, validated tasks.
        self.set_tasks(
            parsed
                .tasks
                .into_iter()
                .map(Task::from_raw)
                .collect::<Result<Vec<_>, _>>()?,
        )?;

        info!(
            "Loaded {} task(s) from \"{}\"",
            self.tasks().len(),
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
        // Convert the validated tasks to the on-disk representation.
        let tasks = self.to_raw();

        // Serialize first so a serialization failure leaves the file untouched.
        let content = toml::to_string_pretty(&tasks).map_err(|e| {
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
            self.tasks().len(),
            config_path.display()
        );

        Ok(())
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
mod cycles_tests {
    //! Cycles tests.

    use super::*;
    use crate::test_utils::{temp_dir, toml_path};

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
        assert!(list.tasks().is_empty());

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
        assert_eq!(list.tasks().len(), 2);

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
    fn add_task_rejects_cycle_without_writing() {
        let dir = temp_dir("add_rejects_cycle");
        let config_path = dir.join("tasks.toml");
        let a = dir.join("a");
        let b = dir.join("b");

        fs::create_dir_all(&dir).unwrap();

        let mut list = TasksList::default();
        list.add_task(Task::new("a-to-b".into(), a.clone(), b.clone(), true, false).unwrap())
            .unwrap();
        list.save_to(&config_path).unwrap();
        let saved = fs::read_to_string(&config_path).unwrap();

        let result = list.add_task(Task::new("b-to-a".into(), b, a, true, false).unwrap());

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        // The rejected task must not be kept, so saving again is a no-op.
        assert_eq!(list.tasks().len(), 1);
        list.save_to(&config_path).unwrap();
        assert_eq!(fs::read_to_string(&config_path).unwrap(), saved);
        assert!(!saved.contains("b-to-a"));

        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod deserialization_tests {
    //! Deserialization tests.

    use super::*;
    use crate::test_utils::{temp_dir, toml_path};

    #[test]
    fn deserializes_empty_toml() {
        let raw: RawTasksList = toml::from_str("").unwrap();
        assert!(raw.tasks.is_empty());
    }

    #[test]
    fn deserializes_missing_tasks_field() {
        let raw: RawTasksList = toml::from_str("other = 42").unwrap();
        assert!(raw.tasks.is_empty());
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
        let raw: RawTasksList = toml::from_str(&toml).unwrap();
        assert_eq!(raw.tasks.len(), 2);
        assert_eq!(raw.tasks[0].name, "photos");
        assert!(raw.tasks[0].scan_contents);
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
        let raw: RawTasksList = toml::from_str(&toml).unwrap();

        // `verify` is optional and defaults to `false`, and an explicit value
        // survives a round trip through the serializer.
        let serialized = toml::to_string_pretty(&raw).unwrap();
        assert!(serialized.contains("verify = true"));
        assert!(serialized.contains("verify = false"));
    }
}

#[cfg(test)]
mod load_validation_tests {
    //! Load validation tests.

    use super::*;
    use crate::test_utils::{temp_dir, toml_path};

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

        assert_eq!(list.tasks().len(), 1);
        assert!(!list.tasks()[0].scan_contents());
        assert!(!list.tasks()[0].verify());

        let raw = list.to_raw();
        let serialized = toml::to_string(&raw.tasks[0]).unwrap();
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
}

#[cfg(test)]
mod loading_tests {
    //! Loading tests.

    use super::*;
    use crate::test_utils::{temp_dir, toml_path};

    #[test]
    fn load_from_creates_missing_file() {
        let dir = temp_dir("creates_missing_file");
        let config_path = dir.join("tasks.toml");

        let mut list = TasksList::default();
        list.load_from(&config_path).unwrap();

        // Creating the file also creates its missing parent directory.
        assert!(config_path.exists());
        assert!(list.tasks().is_empty());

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
        assert_eq!(list.tasks().len(), 1);

        // Overwrite the file with an empty config and reload; the previous
        // task list must be discarded.
        fs::write(&config_path, "").unwrap();
        list.load_from(&config_path).unwrap();
        assert!(list.tasks().is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod save_errors_tests {
    //! Save errors tests.

    use super::*;
    use crate::test_utils::temp_dir;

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

#[cfg(test)]
mod saving_tests {
    //! Saving tests.

    use super::*;
    use crate::test_utils::{temp_dir, toml_path};

    #[test]
    fn save_creates_parent_directories_and_round_trips() {
        let dir = temp_dir("save_creates_parents");
        let config_path = dir.join("nested").join("deep").join("tasks.toml");
        let src = dir.join("photos");
        let dst = dir.join("backup").join("photos");

        let mut list = TasksList::default();
        list.add_task(Task::new("photos".into(), src.clone(), dst.clone(), true, false).unwrap())
            .unwrap();
        list.save_to(&config_path).unwrap();

        assert!(config_path.exists());
        let content = fs::read_to_string(&config_path).unwrap();
        assert!(content.contains("name = \"photos\""));
        assert!(content.contains("scan_contents = true"));

        // The written file must load back into an equivalent list.
        let mut reloaded = TasksList::default();
        reloaded.load_from(&config_path).unwrap();
        assert_eq!(reloaded.tasks().len(), 1);
        assert_eq!(reloaded.tasks()[0].name(), "photos");
        assert_eq!(reloaded.tasks()[0].src(), src.as_path());
        assert_eq!(reloaded.tasks()[0].dst(), dst.as_path());
        assert_eq!(
            toml::to_string_pretty(&reloaded.to_raw()).unwrap(),
            toml::to_string_pretty(&list.to_raw()).unwrap()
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
        assert!(reloaded.tasks().is_empty());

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
        list.add_task(Task::new("photos".into(), src, dst, false, false).unwrap())
            .unwrap();
        list.save_to(&config_path).unwrap();

        assert_eq!(list.tasks().len(), 2);

        let mut reloaded = TasksList::default();
        reloaded.load_from(&config_path).unwrap();
        assert_eq!(reloaded.tasks().len(), 2);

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
        list.remove_task(0).unwrap();
        list.save_to(&config_path).unwrap();

        assert_eq!(list.tasks().len(), 1);
        assert_eq!(list.tasks()[0].name(), "docs");

        // The written file must remain loadable and contain only the survivor.
        let mut reloaded = TasksList::default();
        reloaded.load_from(&config_path).unwrap();
        assert_eq!(reloaded.tasks().len(), 1);
        assert_eq!(reloaded.tasks()[0].name(), "docs");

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
        list.add_task(Task::new("photos".into(), src, dst, true, false).unwrap())
            .unwrap();
        list.save_to(&config_path).unwrap();
        list.remove_task(0).unwrap();
        list.save_to(&config_path).unwrap();

        assert!(list.tasks().is_empty());

        // An empty task list must still load cleanly.
        let mut reloaded = TasksList::default();
        reloaded.load_from(&config_path).unwrap();
        assert!(reloaded.tasks().is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }
}
