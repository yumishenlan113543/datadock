# datadock

[![crates.io](https://img.shields.io/crates/v/datadock.svg)](https://crates.io/crates/datadock)

`datadock` is a small command-line file-backup tool written in Rust. It copies files from one or more **source** directories to matching **destination** directories, keeping each destination up to date according to its task's settings.

> **Positioning:** `datadock` is a tool for simple file backups (like photos and videos). If you need more advanced options, please look for another backup tool.

Each backup job is called a **task**. Tasks are declared in a single TOML config file. Every task is planned and copied on its own background thread, with progress shown in the terminal and detailed logging written to a file.

- **Incremental** — only files that are missing from the destination are copied, plus—when a task enables `scan_contents`—files that have changed (compared by size first, then by content).
- **Optional verification** — when a task enables `verify`, files copied in the run are compared with their source afterwards, and any that are missing from the destination or differ are copied again.
- **Ignore-aware** — hidden files and directories, plus files excluded by `.ignore`/`.gitignore` rules, are skipped during the scan.
- **Mirrors, but never deletes** — files that exist only in the destination are left untouched; `datadock` never deletes destination-only files.
- **Safe copies** — each file is streamed to a temporary file alongside its destination and atomically renamed into place, so a failed copy never corrupts or truncates an existing file. The source file's permission bits are preserved.
- **Dry run** — pass `--dry-run` to list the files a run would copy without changing the destination.
- **Guided setup** — run `datadock task add` to add a task, or `datadock task remove` to remove one, interactively.

---

## Table of contents

- [Installation](#installation)
  - [Installing from crates.io](#installing-from-cratesio)
  - [Prebuilt binaries](#prebuilt-binaries)
  - [Building from source](#building-from-source)
- [Quick start](#quick-start)
- [Usage](#usage)
  - [Running the tasks](#running-the-tasks)
  - [Adding a task](#adding-a-task)
  - [Removing a task](#removing-a-task)
  - [Task commands rewrite the config file](#task-commands-rewrite-the-config-file)
  - [Dry run](#dry-run)
  - [Exit codes](#exit-codes)
- [How a task works](#how-a-task-works)
  - [Both directories must exist](#both-directories-must-exist)
  - [What gets copied](#what-gets-copied)
  - [Verification](#verification)
  - [Hidden and ignored files](#hidden-and-ignored-files)
  - [Symlinks](#symlinks)
  - [Copy safety](#copy-safety)
  - [Concurrency](#concurrency)
- [Configuration](#configuration)
  - [File locations](#file-locations)
  - [tasks.toml format](#taskstoml-format)
  - [Field reference](#field-reference)
  - [Validation rules](#validation-rules)
- [Logging](#logging)
- [License](#license)

---

## Installation

The methods below are listed from most to least recommended.

### Installing from crates.io

If you have a Rust toolchain (see [Building from source](#building-from-source) for how to get one), install the latest published release from [crates.io](https://crates.io/crates/datadock):

```sh
cargo install datadock
```

This downloads, compiles, and installs the binary into Cargo's binary directory (`~/.cargo/bin` by default), which should already be on your `PATH`. To upgrade later, run the same command again.

### Prebuilt binaries

If you don't have a Rust toolchain, download the binary for your platform from the [Releases](https://github.com/yumishenlan113543/datadock/releases) page. No Rust toolchain is required.

| Platform | Binary |
| --- | --- |
| Linux x86_64 | `datadock-linux-x86_64` |
| macOS (Apple Silicon) | `datadock-macos-aarch64` |
| macOS (Intel) | `datadock-macos-x86_64` |
| Windows x86_64 | `datadock-windows-x86_64.exe` |

Each release provides one executable per platform. Download the file for your system, make it executable if needed (`chmod +x datadock-*` on Linux/macOS), and run it directly.

### Building from source

Use this if you want to build from a checkout, for example to try an unreleased change or to run the test suite.

`datadock` is built with Cargo (Rust's package manager) and requires a stable Rust toolchain (edition 2024).

1. Install Rust if you don't already have it, using [rustup](https://rustup.rs).

2. From the project root, build the release binary:

   ```sh
   cargo build --release
   ```

   The binary is written to `target/release/datadock`.

3. (Optional) Run the test suite to verify the build:

   ```sh
   cargo test
   ```

4. (Optional) Compile and run directly in one step, using a debug build:

   ```sh
   cargo run
   ```

   This is handy during development, but for regular use prefer `cargo install datadock` or the prebuilt binary.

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
   datadock --dry-run
   ```

4. **Run the backup:**

   ```sh
   datadock
   ```

On first use, `datadock` creates an empty `tasks.toml` if it does not exist. See [Configuration](#configuration) for where it lives.

---

## Usage

### Running the tasks

```sh
datadock
```

On startup, `datadock` loads `tasks.toml`, prints how many tasks were loaded, and runs every task whose `src` and `dst` are present. Copy progress is shown as one progress bar per task.

When the run finishes, a summary is printed:

```text
Run finished: 2 task(s) succeeded, 0 task(s) failed, 0 file(s) failed.
```

- The first two counts are **tasks**; the last is **individual files**.
- A task is counted as failed when planning its file list fails, when copying returns an error, or when its thread panics. Cancelled tasks and tasks skipped because cancellation arrived before they started are not included in the failed count; they are reported in a separate cancellation message (see below).
- A task whose individual files fail to copy or fail verification still counts as succeeded, but those files are counted separately.
- Tasks skipped because `src` or `dst` is missing are not counted at all.

Press Ctrl-C to cancel a run. Each running task finishes the file it is currently copying, then stops before starting the next one; tasks that have not started are skipped. Verification is skipped for a cancelled task. Files that were already copied remain in place. The run prints a separate cancellation message reporting how many tasks were stopped or skipped, then exits with code `130`. Press Ctrl-C a second time to exit immediately without waiting for the current files; a temporary file being written at that moment may be left behind.

Useful commands:

| Command | What it does |
| --- | --- |
| `datadock` | Run all configured tasks. |
| `datadock --dry-run` | List what would be copied without changing anything (see [Dry run](#dry-run)). |
| `datadock task add` | Add a task interactively (see [Adding a task](#adding-a-task)). |
| `datadock task remove` | Remove a task interactively (see [Removing a task](#removing-a-task)). |
| `datadock --help` | Show all options. |
| `datadock --version` | Print the version. |

### Adding a task

```sh
datadock task add
```

This prompts for the five task fields, shows a summary of the new task, and asks for confirmation before saving:

| Field | What it means |
| --- | --- |
| `name` | A label for the task, shown in progress output and logs. |
| `src` | The source directory to copy from. |
| `dst` | The destination directory to copy to. |
| `scan_contents` | Whether to also copy files that already exist under `dst` but whose contents differ. |
| `verify` | Whether to check the files copied in the run and copy again any that are missing or differ. |

The task is validated with the same rules used when loading the config file (see [Validation rules](#validation-rules)), then appended to `tasks.toml`.

### Removing a task

```sh
datadock task remove
```

This shows a list of the configured tasks (each labeled with its source and destination paths) and lets you select the one to remove. After you confirm, the task is deleted from `tasks.toml`. When no tasks are configured, it prints a message and exits without removing any task. (Startup may still create the config file and log file if they do not exist.)

### Task commands rewrite the config file

Both `datadock task add` and `datadock task remove` rewrite the whole config file. The tasks loaded at startup are preserved, but any comments or custom formatting in `tasks.toml` are not. The file is replaced atomically, so a failed save leaves the previous config intact. Canceling the confirmation leaves the file unchanged.

Do not edit `tasks.toml` in another program while either command is running: the rewritten file is based on the tasks loaded at startup, so such edits are overwritten.

### Dry run

Pass `--dry-run` to preview a run without copying anything:

```sh
datadock --dry-run
```

For each task whose `src` and `dst` both exist and are directories, it prints the absolute source path of every file that would be copied, using the same rules as a real run (see [What gets copied](#what-gets-copied)). Files that are already up to date, and hidden or ignored files, are omitted. Tasks whose `src` or `dst` is missing are skipped with a message, just like a normal run.

A dry run does not create destination directories, copy or delete files, show progress bars, or print the `Run finished` summary. (As with any run, startup may still create the config and log locations if they do not exist.) `scan_contents` still controls whether changed files are reported, and a task whose scan fails is reported without stopping the remaining tasks.

### Exit codes

`datadock` exits with code `0` on success, `1` on failure, and `130` when a run is cancelled with Ctrl-C.

Exit code `1` is returned when:

- the config file fails to load, parse, or validate;
- logging cannot be initialized;
- adding or removing a task fails;
- any task fails;
- any file fails to copy or verify; or
- a task's scan fails during a dry run.

Exit code `130` is returned when a run is cancelled with Ctrl-C. The cancellation message reports how many tasks were stopped or skipped because of the cancellation; they are not included in the failed count. Files that were not copied before the cancellation are left for the next run.

Tasks skipped because `src` or `dst` is missing do not change the exit code.

---

## How a task works

For each task, `datadock`:

1. Checks that `src` and `dst` exist and are directories (see [Both directories must exist](#both-directories-must-exist)).
2. Recursively scans `src` and `dst` to build a list of regular files. Hidden files and directories, as well as files excluded by ignore rules, are left out of the scan (see [Hidden and ignored files](#hidden-and-ignored-files)).
3. Computes the files that must be copied: those missing from `dst`, plus—when `scan_contents` is `true`—those whose `dst` copy differs from `src`.
4. Copies each such file to the matching relative location under `dst`, preserving the directory structure.
5. When `verify` is `true`, compares every file copied in the run with its source and copies again any that are missing from `dst` or whose contents differ (see [Verification](#verification)).

If the run is cancelled with Ctrl-C, step 4 stops before the next file and step 5 is skipped; tasks that had not started are skipped as well. Files that were not copied are left for the next run.

### Both directories must exist

**A task only starts when both `src` and `dst` already exist and are directories. This is by design.**

If either the source directory or the destination directory is missing, the task is **skipped** (a message is printed to the console and the log) rather than run. An existing path that is not a directory is instead rejected when the config is loaded (see [Validation rules](#validation-rules)). `datadock` intentionally does **not** create the destination root directory for you, and a skipped task is **not** counted as a failure.

> Why: `src` or `dst` is often a removable drive (an external disk, USB stick, or SD card) that is not always connected or mounted. `datadock` requires both directories to be present before starting so a backup is never silently missed — a missing drive is instead surfaced as a visible "skipping" message, prompting you to plug it in.

So, before running a task, make sure both directories exist (for example, mount the removable drive you pointed `src` or `dst` at). The destination can be empty — `datadock` will create any *sub*directories it needs while copying — but the destination root itself must be present:

```sh
mkdir -p /mnt/backup/Pictures   # destination root must exist
datadock                        # source /home/user/Pictures must also exist
```

A missing `src` or `dst` does **not** stop the other tasks from running: each task is independent, and a task whose directories are missing is skipped (and not counted in the final summary) while the remaining tasks continue. A [dry run](#dry-run) applies the same rule and skips tasks whose directories are missing. A task whose configured `src` or `dst` is a symlink is skipped as well, because symlinks are not followed (see [Symlinks](#symlinks)).

### What gets copied

`datadock` is incremental and one-directional (source → destination):

- A file is copied when it is **missing** under `dst`. When `scan_contents = true`, a file is also copied when its `dst` copy **differs** from `src`.
- When `scan_contents = false`, an existing file under `dst` is left alone even if its contents differ from `src`; only whether the file is present under `dst` is considered.
- When enabled, "differs" is decided cheaply: sizes are compared first, and only when sizes are equal are the contents compared in fixed-size chunks (so large files are never loaded fully into memory).
- Files that exist **only** in `dst` are left untouched — `datadock` never deletes destination-only files.
- Hidden files and files excluded by ignore rules are not scanned, so they are never copied (see [Hidden and ignored files](#hidden-and-ignored-files)).
- If the copy of a file's contents **fails**, it is reported to the console and skipped; the remaining files in the task are still copied. A failure to create a destination parent directory is not skipped, however: it stops that task and the task is counted as failed.

### Verification

When `verify = true`, every file the task set out to copy in the run is compared with its source afterwards. A file that is missing under `dst` or whose contents differ is copied again once. Files that were not part of the run (already up to date, or left alone because `scan_contents = false`) are not verified.

Verification errors are reported as failed files, and the remaining files are still verified. If a retried copy fails, that file is reported as failed like any other copy failure.

### Hidden and ignored files

File discovery uses the [`ignore`](https://crates.io/crates/ignore) crate with its default settings, so a scan is not a plain "every file" walk:

- Entries whose name starts with `.` are skipped (on Windows, entries with the hidden attribute are skipped too). This covers things such as `.git`, `.cache`, and `.env`.
- `.ignore` files are always honored, including those in parent directories.
- Inside a git repository (a directory containing `.git`), `.gitignore` files (also from parent directories), `.git/info/exclude`, and the user's global git ignore file are honored as well. A `.gitignore` outside a git repository has no effect.
- The rules apply to both `src` and `dst`, and each directory is evaluated independently. A file ignored under `src` is not backed up. A file ignored under `dst` is treated as missing from the destination, so it is copied again on every run if the same relative file exists under `src`.

Ignored entries are not errors; they are simply left out of the scan. If a file should be backed up, do not hide or ignore it. Entries that the scan cannot read are logged as warnings and skipped.

### Symlinks

Symlinks are **not followed**. A symlink is skipped whether it points to a regular file, a directory, or nothing at all, so its target is never scanned or copied and the link itself is not reproduced under `dst`. A task whose configured `src` or `dst` is itself a symlink is skipped, and a copy is refused (and reported as a failed file) if a symlinked directory would have to be traversed under `dst`.

### Copy safety

Each file is streamed in fixed-size chunks to a temporary file in the same directory as its destination. The source file's permission bits are copied to the temporary file, and the temporary file is atomically renamed into place only after it has been written completely. A failed copy therefore never truncates or corrupts an existing destination file. A second Ctrl-C, or any other immediate termination, can leave a temporary file behind because the copy threads are not allowed to finish.

### Concurrency

Tasks are scheduled one at a time on the main thread. Each started task then runs on its own background thread, where its source and destination are scanned, its copy list is computed, and its files are copied; progress bars for all running tasks are rendered together. A failure in one task does not prevent the others from running.

Cancellation is cooperative. Ctrl-C sets a shared flag that every task checks before starting each file, so a running task finishes the file in progress and then stops before the next one. Verification is skipped for a cancelled task, which means a cancellation cannot be undone by the verification retry pass. Tasks that have not started when the cancellation arrives are skipped before they are scheduled and are reported in the cancellation message. A second Ctrl-C exits immediately without waiting for the current files to finish.

---

## Configuration

### File locations

`datadock` stores its task list in `tasks.toml` and its log in `app.log`, both under the platform's standard user directories. The config file is created empty on first run if it does not already exist.

| Platform | Config (`tasks.toml`) | Log (`app.log`) |
| --- | --- | --- |
| Linux | `$XDG_CONFIG_HOME/datadock/tasks.toml` (or `~/.config/datadock/tasks.toml`) | `$XDG_DATA_HOME/datadock/app.log` (or `~/.local/share/datadock/app.log`) |
| macOS | `~/Library/Application Support/datadock/tasks.toml` | `~/Library/Application Support/datadock/app.log` |
| Windows | `%APPDATA%\datadock\config\tasks.toml` | `%APPDATA%\datadock\data\app.log` |

### tasks.toml format

The config file is TOML. At the top level it recognizes a single `tasks` key, whose value is an **array of tables** (one table per task). `name`, `src`, and `dst` are required, and unknown fields are ignored.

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

A file that cannot be parsed as TOML is reported as an error; a completely empty file (or one with no `tasks` key) simply means "nothing to do".

### Field reference

| Field | Type | Description |
| --- | --- | --- |
| `name` | string | A human-readable label for the task. Used in progress output and logs. |
| `src` | path string | The absolute source directory to copy **from**. |
| `dst` | path string | The absolute destination directory to copy **to**. |
| `scan_contents` | boolean (optional) | When `true`, files whose contents differ are copied over their destination copies. When `false`, only files missing from `dst` are copied. Defaults to `false` when omitted. |
| `verify` | boolean (optional) | When `true`, files copied in the run are compared with their source afterwards, and any that are missing from `dst` or whose contents differ are copied again once. Defaults to `false` when omitted. |

### Validation rules

Tasks are validated when the config file is loaded and when a task is added (removing a task cannot make the list invalid):

- `src` and `dst` must be absolute paths without `..` components.
- Any path that already exists must be a directory.
- The two must be distinct, with neither nested inside the other (also checked through symlinks).
- The tasks must not form a cycle, where one task's `dst` is another task's `src` and the chain eventually loops back (also checked through symlinks).

Missing directories are allowed — the task is skipped at run time until both exist (see [Both directories must exist](#both-directories-must-exist)).

---

## Logging

The log is truncated at the start of each run. The default level is `Info`; set the `RUST_LOG` environment variable to change it, for example:

```sh
RUST_LOG=debug datadock
```

---

## License

MIT — see [LICENSE](LICENSE).
