# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.2.0] - 2026-12-13

### Added

- Interactive `datadock task add` and `datadock task remove` commands, with validation and atomic config saves.
- Optional post-copy verification (`verify = true`) that re-copies files missing from the destination or differing from their source.
- Cooperative Ctrl-C cancellation, including during source and destination scanning.
- Dependency-ordered parallel task execution: a task that reads a directory another task writes runs only after it, and dependency cycles are rejected.
- Validation for duplicate task names, relative paths, `..` components, non-directory paths, and nested source/destination paths.
- Reporting of unreadable entries found during file scanning.

### Changed

- The README now documents the full task format, validation rules, exit codes, logging, and cancellation behavior.
- Task errors and per-file failures are aggregated into a single run result with task-name context.
- The task list is validated when it is loaded and when a task is added; failed saves leave the previous config intact.
- Documentation now states that `datadock` requires a TTY for normal operation and that permission-bit preservation is only guaranteed on Unix-like systems.

### Fixed

- Symlinks are never followed while scanning or copying, and copies through symlinked destination directories are refused.
- Task dependency ordering now canonicalizes paths and orders tasks whose destination overlaps another task's source, including through symlinks.
- Invalid task lists are rejected before they can be saved.
- Interactive commands report prompt errors and exit with code `1` instead of panicking.

## [0.1.0] - 2026-10-31

### Added

- Initial release: incremental directory backups driven by `tasks.toml`, with hidden/ignored file handling, atomic file copies, dry runs, and file logging.
