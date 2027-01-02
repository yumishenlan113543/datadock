# datadock

[![crates.io](https://img.shields.io/crates/v/datadock.svg)](https://crates.io/crates/datadock)

`datadock` is a small command-line backup tool written in Rust. It copies files from one or more **source** directories to matching **destination** directories, keeping each destination up to date. Each backup job is a **task**, declared in a single TOML config file and run in dependency-ordered parallel layers, with progress in the terminal and detailed logging in a file. It is incremental, ignore-aware, supports optional post-copy verification, never deletes destination-only files, and writes each file atomically.

> **Positioning:** `datadock` is for simple file backups (like photos and videos). If you need more advanced options, use a dedicated backup tool.

---

## Table of contents

- [Installation](#installation)
- [Quick start](#quick-start)
- [Usage](#usage)
  - [Running tasks](#running-tasks)
  - [Managing tasks](#managing-tasks)
  - [Dry run](#dry-run)
  - [Shell completions](#shell-completions)
  - [Exit codes](#exit-codes)
- [How a task works](#how-a-task-works)
  - [Directories and paths](#directories-and-paths)
  - [What gets copied](#what-gets-copied)
  - [Verification](#verification)
  - [Ignored files](#ignored-files)
  - [Symlinks](#symlinks)
  - [Copy safety](#copy-safety)
  - [Concurrency](#concurrency)
- [Configuration](#configuration)
  - [File locations](#file-locations)
  - [tasks.toml format](#taskstoml-format)
  - [Field reference](#field-reference)
  - [Validation rules](#validation-rules)
- [Logging](#logging)
- [Changelog](#changelog)
- [License](#license)

---

## Installation

> **Platform support:** Automated testing and building for macOS is too expensive, so for now `datadock` only officially supports Windows and Linux.

The methods below are listed from most to least recommended.

### Installing from crates.io

If you have a Rust toolchain, install the latest release from [crates.io](https://crates.io/crates/datadock):

```sh
cargo install datadock
```

This installs the binary into Cargo's binary directory (`~/.cargo/bin` by default). Run the same command again to upgrade.

### Prebuilt binaries

If you don't have a Rust toolchain, download the binary for your platform from the [Releases](https://github.com/yumishenlan113543/datadock/releases) page.

| Platform | Binary |
| --- | --- |
| Linux x86_64 | `datadock-linux-x86_64` |
| Windows x86_64 | `datadock-windows-x86_64.exe` |

Make it executable if needed (`chmod +x datadock-*` on Linux), then run it directly.

---

## Quick start

1. **Make sure the source and destination roots exist.** `datadock` never creates the destination root for you:

   ```sh
   mkdir -p /mnt/backup/Pictures
   ```

2. **Add a task.** This prompts for the source, destination, and options:

   ```sh
   datadock task add
   ```

3. **Preview the copy.** This lists what would be copied without changing anything:

   ```sh
   datadock run --dry-run
   ```

4. **Run the backup:**

   ```sh
   datadock run
   ```

On first use, `datadock` creates an empty `tasks.toml` if it does not exist. See [Configuration](#configuration) for where it lives.

---

## Usage

> **TTY required:** `datadock` works normally only in a terminal (TTY). `datadock task add` and `datadock task remove` require an interactive terminal, and progress and status messages may be hidden when output is redirected. Non-TTY use, such as cron jobs or CI pipelines, is not currently supported.

### Running tasks

```sh
datadock run
```

`datadock run` loads `tasks.toml`, prints how many tasks were loaded, and runs every task whose `src` and `dst` are present, with one progress bar per task. When the run finishes, it prints a summary:

```text
Run finished: 2 task(s) succeeded, 0 task(s) failed, 0 file(s) failed.
```

- The first two counts are **tasks**; the last is **individual files**.
- A task fails when planning its file list fails, when copying returns an error, or when its thread panics. A task still counts as succeeded if individual files fail to copy or verify; those are counted separately.
- Tasks skipped because `src` or `dst` is missing are not counted at all.

Press Ctrl-C to cancel. Each running task stops scanning as soon as possible; if it is already copying a file, that file finishes, then the task stops before starting the next one. Tasks that have not started are skipped, and verification is skipped. Files already copied remain in place. Additional Ctrl-C presses are ignored while the running tasks finish. The run reports how many tasks were stopped or skipped (they are not counted as failures) and exits with code `130`.

Run `datadock <command> --help` for all options or `datadock --version` for the version.

### Managing tasks

```sh
datadock task add
datadock task list
datadock task remove
```

`task list` prints the configured tasks with their name, source and destination paths, and `scan_contents`/`verify` settings. With no tasks configured, it prints a message and exits.

`task add` prompts for the five task fields (see [Field reference](#field-reference)), validates them with the same rules used when loading the config, shows a summary, and asks for confirmation before appending the task to `tasks.toml`.

`task remove` lists the configured tasks with their source and destination paths, lets you select one, and deletes it after confirmation. With no tasks configured, it prints a message and exits.

`task add` and `task remove` rewrite the whole config file: the tasks loaded at startup are preserved, but comments and custom formatting are not. The file is replaced atomically, so a failed save leaves the previous config intact, and cancelling confirmation leaves it unchanged. Do not edit `tasks.toml` in another program while either command is running, or those edits will be overwritten.

### Dry run

Pass `--dry-run` to `run` to preview a run without copying anything:

```sh
datadock run --dry-run
```

For each task whose `src` and `dst` both exist and are directories, it prints the absolute source path of every file that would be copied, using the same rules as a real run (see [What gets copied](#what-gets-copied)). Up-to-date, hidden, and ignored files are omitted; tasks with a missing `src` or `dst` are skipped. A dry run does not create directories, copy or delete files, show progress bars, or print the summary. Startup may still create the config and log locations. `scan_contents` still controls whether changed files are reported, and a task whose scan fails is reported without stopping the remaining tasks.

### Shell completions

Generate a completion script for your shell and write it to stdout:

```sh
datadock completions bash > ~/.local/share/bash-completion/completions/datadock
datadock completions zsh > ~/.zfunc/_datadock
datadock completions fish > ~/.config/fish/completions/datadock.fish
```

Supported shells are `bash`, `elvish`, `fish`, `powershell`, and `zsh`. The command writes only the completion script to stdout: it does not load or create `tasks.toml`, initialize the log file, print status messages, or require a TTY.

### Exit codes

`datadock` exits with code `0` on success, `1` on failure, `2` on invalid command-line usage, and `130` when a run is cancelled with Ctrl-C.

Exit code `1` is returned when:

- the config file fails to load, parse, or validate;
- logging cannot be initialized;
- adding or removing a task fails;
- any task fails;
- any file fails to copy or verify; or
- a task's scan fails during a dry run.

Tasks skipped because `src` or `dst` is missing do not change the exit code. Cancelled runs exit with `130` (see [Running tasks](#running-tasks)). Clap rejects unknown options and invalid subcommands with code `2` before the application starts.

---

## How a task works

For each task, `datadock`:

1. Checks that `src` and `dst` exist and are directories.
2. Recursively scans `src` and `dst` for regular files, applying ignore rules.
3. Computes the files to copy: those missing from `dst`, plus—when `scan_contents` is `true`—those whose `dst` copy differs from `src`.
4. Copies each file to the matching relative location under `dst`, preserving the directory structure.
5. When `verify` is `true`, re-checks every file copied in the run and copies again any that are missing from `dst` or differ from the source.

### Directories and paths

**A task starts only when both `src` and `dst` already exist and are directories.** Otherwise it is **skipped** with a message in the console and log, and is not counted as a failure. `datadock` intentionally does not create the destination root, though it creates any subdirectories it needs while copying. An existing path that is not a directory is rejected when the config is loaded (see [Validation rules](#validation-rules)).

> Why: `src` or `dst` is often a removable drive that is not always connected. Requiring both directories means a backup is never silently missed—a missing drive is surfaced as a visible "skipping" message.

A missing `src` or `dst` does not stop the other tasks; each task is independent. A [dry run](#dry-run) applies the same rule. A task whose configured `src` or `dst` is a symlink is skipped as well (see [Symlinks](#symlinks)).

### What gets copied

`datadock` is incremental and one-directional (source → destination):

- A file is copied when it is **missing** under `dst`. When `scan_contents = true`, it is also copied when its `dst` copy **differs** from `src`; when `scan_contents = false`, an existing `dst` file is left alone even if its contents differ.
- When enabled, "differs" is decided cheaply: sizes are compared first, and only equal-sized files are compared in fixed-size chunks, so large files are never loaded fully into memory.
- Files that exist **only** in `dst` are left untouched—`datadock` never deletes destination-only files.
- Hidden and ignored files are not scanned, so they are never copied (see [Ignored files](#ignored-files)).
- If copying a file's contents **fails**, the error is reported and the file is skipped; the remaining files are still copied. Failure to create a destination parent directory is different: it stops the task, which is counted as failed.

### Verification

When `verify = true`, every file the task set out to copy in the run is compared with its source afterwards. A file that is missing under `dst` or whose contents differ is copied again once. Files that were not part of the run are not verified. Verification errors are reported as failed files while the remaining files are still verified; if a retried copy fails, that file is reported as failed like any other copy failure.

### Ignored files

File discovery uses the [`ignore`](https://crates.io/crates/ignore) crate with its default settings:

- Entries whose name starts with `.` are skipped (on Windows, entries with the hidden attribute are too), such as `.git`, `.cache`, and `.env`.
- `.ignore` files are always honored, including those in parent directories.
- Inside a git repository (a directory containing `.git`), `.gitignore` files (also from parent directories), `.git/info/exclude`, and the user's global git ignore file are honored. A `.gitignore` outside a git repository has no effect.
- Rules apply to both `src` and `dst`, independently. A file ignored under `src` is not backed up. A file ignored under `dst` is treated as missing, so it is copied again on every run if the same relative file exists under `src`.

Ignored entries are not errors; they are simply left out of the scan. Entries the scan cannot read are logged as warnings and skipped.

### Symlinks

Symlinks are **not followed**. A symlink is skipped whether it points to a regular file, a directory, or nothing, so its target is never scanned or copied and the link itself is not reproduced under `dst`. A task whose configured `src` or `dst` is a symlink is skipped, and a copy is refused (and reported as a failed file) if a symlinked directory would have to be traversed under `dst`.

### Copy safety

Each file is streamed in fixed-size chunks to a temporary file in the same directory as its destination. The source file's permission bits are copied to the temporary file, which is atomically renamed into place only after it has been written completely. Copying permission bits is only guaranteed to work properly on Unix-like systems; on Windows, file attributes may not be preserved. A failed copy therefore never truncates or corrupts an existing destination file. An abrupt termination that kills the process (for example, `SIGKILL`) can leave a temporary file behind because copy threads are not allowed to finish.

### Concurrency

Tasks are grouped into dependency-ordered layers: a task whose `src` is another task's `dst`, is nested inside it, or contains it runs only after that earlier task finishes, while tasks within a layer run in parallel on their own background threads. Each thread scans its source and destination, computes its copy list, and copies its files; progress bars for all running tasks are rendered together. A failure in one task does not prevent the others from running. Cancellation is cooperative: Ctrl-C sets a shared flag that every task checks while scanning and before starting each file (see [Running tasks](#running-tasks)).

---

## Configuration

### File locations

`datadock` stores its task list in `tasks.toml` and its log in `app.log`, both under the platform's standard user directories. The config file is created empty on first run if it does not already exist.

| Platform | Config (`tasks.toml`) | Log (`app.log`) |
| --- | --- | --- |
| Linux | `$XDG_CONFIG_HOME/datadock/tasks.toml` (or `~/.config/datadock/tasks.toml`) | `$XDG_DATA_HOME/datadock/app.log` (or `~/.local/share/datadock/app.log`) |
| Windows | `%APPDATA%\datadock\config\tasks.toml` | `%APPDATA%\datadock\data\app.log` |

### tasks.toml format

The config file is TOML. At the top level it recognizes a single `tasks` key, an **array of tables** (one per task). `name`, `src`, and `dst` are required, and unknown fields are ignored.

```toml
[[tasks]]
name          = "photos"
src           = "/home/user/Pictures"
dst           = "/mnt/backup/Pictures"
scan_contents = false
verify        = false

[[tasks]]
name          = "documents"
src           = "/home/user/Documents"
dst           = "/mnt/backup/Documents"
scan_contents = true
verify        = true
```

Invalid TOML is reported as an error; an empty file (or one with no `tasks` key) means "nothing to do".

### Field reference

| Field | Type | Description |
| --- | --- | --- |
| `name` | string | A human-readable label for the task. Used in progress output and logs. |
| `src` | path string | The absolute source directory to copy **from**. |
| `dst` | path string | The absolute destination directory to copy **to**. |
| `scan_contents` | boolean (optional) | When `true`, files whose contents differ are copied over their destination copies. When `false`, only files missing from `dst` are copied. Defaults to `false`. |
| `verify` | boolean (optional) | When `true`, files copied in the run are compared with their source afterwards, and any that are missing or differ are copied again once. Defaults to `false`. |

### Validation rules

Tasks are validated when the config file is loaded and when a task is added (removing a task cannot invalidate the list):

- `src` and `dst` must be absolute paths without `..` components.
- Any path that already exists must be a directory.
- The two must be distinct, with neither nested inside the other (also checked through symlinks).
- Task names must be unique.
- The tasks must not form a cycle, where one task's `dst` overlaps another task's `src` (equal, nested, or containing) and the chain eventually loops back (also checked through symlinks).

Missing directories are allowed—the task is skipped at run time until both exist.

---

## Logging

The log is truncated at the start of each run. The default level is `Info`; set `RUST_LOG` to change it, for example:

```sh
RUST_LOG=debug datadock run
```

---

## Changelog

See [CHANGELOG.md](CHANGELOG.md) for release notes.

---

## License

MIT — see [LICENSE](LICENSE).
