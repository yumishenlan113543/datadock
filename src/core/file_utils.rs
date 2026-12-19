use std::collections::HashSet;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use ignore::Walk;
use indicatif::ProgressBar;
use log::{debug, info, warn};
use tempfile::NamedTempFile;

/// Size of the buffer used for content comparisons and file copies.
const IO_BUFFER_SIZE: usize = 256 * 1024;

/// The files that failed to copy or verify, each paired with its error message.
pub(super) type FailedFiles = Vec<(PathBuf, String)>;

/// Recursively collect every regular file under `root`.
///
/// Discovery uses the `ignore` crate with default settings: hidden entries and
/// ignored files (`.ignore`, `.gitignore`, `.git/info/exclude`, and the global
/// git ignore) are skipped, with git rules only applying inside a repository.
/// Symlinks are not followed: they are skipped whether they point to a file or
/// a directory, so a link can never pull content in from outside the scanned
/// tree. Other entry types are skipped too.
///
/// Unreadable entries are logged, passed to `report` so they can be shown to
/// the user, and skipped. A missing `root` yields an empty set rather than an
/// error. Collection stops early when `is_cancelled` returns `true`.
pub(super) fn collect_files(
    root: &Path,
    report: &mut dyn FnMut(String),
    is_cancelled: &dyn Fn() -> bool,
) -> HashSet<PathBuf> {
    let mut files = HashSet::new();

    debug!("Collecting files under \"{}\"", root.display());

    // Do not follow a symlink used as the root either.
    if fs::symlink_metadata(root).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        debug!(
            "Skipping symlinked root \"{}\" because symlinks are not followed",
            root.display()
        );
        return files;
    }

    for entry in Walk::new(root) {
        // Check between entries so a cancellation does not wait for the whole
        // tree to be scanned.
        if is_cancelled() {
            debug!(
                "Stopping file collection under \"{}\" because a cancellation was requested",
                root.display()
            );
            return files;
        }

        match entry {
            // Insert the path of every regular file into the set. The entry's
            // own file type is used (rather than `Path::is_file`, which follows
            // symlinks), so symlinks are skipped instead of being followed.
            Ok(entry) => {
                if entry
                    .file_type()
                    .is_some_and(|file_type| file_type.is_file())
                {
                    files.insert(entry.into_path());
                }
            }
            // Log and report any entry that cannot be read.
            Err(error) => {
                let message = format!("Failed to read entry under \"{}\": {error}", root.display());
                warn!("{message}");
                report(message);
            }
        }
    }

    debug!(
        "Collected {} file(s) under \"{}\"",
        files.len(),
        root.display()
    );

    files
}

/// Compare `file_a` and `file_b`, returning `Ok(true)` when they differ.
///
/// Sizes are compared first, then contents in fixed-size chunks only when the
/// sizes match, so large files are not fully loaded into memory.
pub(super) fn files_differ(file_a: &Path, file_b: &Path) -> io::Result<bool> {
    // Compare sizes first: a cheap way to reject most changed files without
    // reading their contents.
    if fs::metadata(file_a)?.len() != fs::metadata(file_b)?.len() {
        return Ok(true);
    }

    // Sizes are equal; compare the contents chunk by chunk. A larger buffer
    // than `BufReader`'s default reduces the number of read syscalls.
    let mut a = BufReader::with_capacity(IO_BUFFER_SIZE, fs::File::open(file_a)?);
    let mut b = BufReader::with_capacity(IO_BUFFER_SIZE, fs::File::open(file_b)?);

    loop {
        let buf_a = a.fill_buf()?;
        let buf_b = b.fill_buf()?;
        let n = buf_a.len().min(buf_b.len());

        // Both readers are exhausted (sizes were equal and the same number
        // of bytes were consumed from each), so the files are identical.
        if n == 0 {
            return Ok(false);
        }
        if buf_a[..n] != buf_b[..n] {
            return Ok(true);
        }

        a.consume(n);
        b.consume(n);
    }
}

/// Copy every file in `files` from under `src` to the matching path under
/// `dst`, preserving the relative directory structure.
///
/// Each entry is a `(path, size)` pair, where `path` is relative to `src`.
/// Parent directories are created as needed, and progress is reported to `bar`
/// in bytes.
///
/// A file that fails to copy is skipped (any existing destination is left
/// intact) and its absolute source path and error message are collected; the
/// remaining files are still copied.
///
/// Copying stops early when `is_cancelled` returns `true`. Cancellation is
/// observed between files, so the file currently being copied is finished
/// first; the failures collected so far are returned.
pub(super) fn copy_file_list(
    src: &Path,
    dst: &Path,
    files: &[(PathBuf, u64)],
    bar: &ProgressBar,
    is_cancelled: impl Fn() -> bool,
) -> io::Result<FailedFiles> {
    info!(
        "Copying {} file(s) from \"{}\" to \"{}\"",
        files.len(),
        src.display(),
        dst.display()
    );
    let mut failures = Vec::new();
    let mut cancelled = false;
    // Destination directories already checked and known to exist, keyed by
    // their full path, so repeated files do not repeat the same syscalls.
    let mut verified_dirs = HashSet::new();

    for (rel, _size) in files {
        // Stop before starting another file once a cancellation was requested.
        if is_cancelled() {
            cancelled = true;
            break;
        }

        // Source path = src / relative path, target = dst / relative path.
        let src_path = src.join(rel);
        let target = dst.join(rel);

        // Refuse to copy through a symlinked destination directory: creating
        // the parent and renaming the file into place would follow the link and
        // write outside `dst`.
        if let Some(link) = prepare_target_parent(dst, rel, target.parent(), &mut verified_dirs)? {
            let message = format!(
                "destination path component \"{}\" is a symlink",
                link.display()
            );
            warn!(
                "Failed to copy \"{}\": {message}; skipping it",
                src_path.display()
            );
            failures.push((src_path, message));
            continue;
        }

        // Copy file
        debug!(
            "Copying \"{}\" -> \"{}\"",
            src_path.display(),
            target.display()
        );
        bar.set_message(
            rel.file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| rel.display().to_string()),
        );
        if let Err(error) = copy_file_stream(&src_path, &target, bar) {
            // The file failed to copy: record it and continue with the rest.
            // The copy is written to a temporary file and only moved into
            // place on success, so an existing destination is left intact.
            let abs = src.join(rel);
            warn!("Failed to copy \"{}\": {error}; skipping it", abs.display());
            // Push the failed file path and its error message to `failures`.
            failures.push((abs, error.to_string()));
        }
    }

    if cancelled {
        info!(
            "Stopped copying to \"{}\" because a cancellation was requested",
            dst.display()
        );
    } else {
        info!("Finished copying to \"{}\"", dst.display());
    }
    Ok(failures)
}

/// Copy a single file from `src` to `dst` in fixed-size chunks, reporting each
/// chunk's byte count to `bar`.
///
/// Unlike `fs::copy`, this streams the file so progress can be measured, and it
/// preserves the source file's permission bits.
///
/// The copy is written to a temporary file and atomically renamed into place on
/// success, so a failed copy never truncates an existing destination.
fn copy_file_stream(src: &Path, dst: &Path, bar: &ProgressBar) -> io::Result<()> {
    let mut reader = fs::File::open(src)?;

    // The temporary file lives next to `dst` (same directory) so the final
    // rename is atomic; it is removed automatically if anything goes wrong.
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let mut tmp = NamedTempFile::new_in(parent)?;
    let mut buf = vec![0u8; IO_BUFFER_SIZE];

    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        tmp.write_all(&buf[..n])?;
        bar.inc(n as u64);
    }

    // `fs::copy` also copies the permission bits; mirror that here (on the
    // temporary file, before it is moved into place). Reuse the open source
    // handle and the temporary file handle to avoid extra path lookups.
    tmp.as_file()
        .set_permissions(reader.metadata()?.permissions())?;

    // Atomically replace `dst` with the fully-written temporary file.
    tmp.persist(dst).map_err(|e| e.error)?;

    Ok(())
}

/// Yield each directory path between `root` and `rel`'s parent, excluding
/// `root` itself.
fn parent_dir_paths(root: &Path, rel: &Path) -> impl Iterator<Item = PathBuf> {
    let mut path = root.to_path_buf();
    rel.parent()
        .into_iter()
        .flat_map(|parent| parent.components())
        .map(move |component| {
            path.push(component);
            path.clone()
        })
}

/// Return the first existing symlink among the directories leading to `rel`
/// under `root`, if any.
///
/// Used to refuse copying through a symlinked destination directory: path
/// resolution would otherwise follow the link and write outside `root`.
///
/// Directories already checked are recorded in `verified_dirs` so later files
/// do not repeat the same metadata syscalls.
fn first_symlink_in_parent(
    root: &Path,
    rel: &Path,
    verified_dirs: &mut HashSet<PathBuf>,
) -> io::Result<Option<PathBuf>> {
    for path in parent_dir_paths(root, rel) {
        if verified_dirs.contains(&path) {
            continue;
        }
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => return Ok(Some(path)),
            Ok(metadata) if metadata.is_dir() => {
                verified_dirs.insert(path);
            }
            Ok(_) => {}
            // A missing component means the remaining ones cannot exist yet.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
    }

    Ok(None)
}

/// Record every directory on the way to `rel` as verified after the target
/// parent has been created successfully.
fn mark_parent_dirs_verified(root: &Path, rel: &Path, verified_dirs: &mut HashSet<PathBuf>) {
    verified_dirs.insert(root.to_path_buf());
    verified_dirs.extend(parent_dir_paths(root, rel));
}

/// Check that the directory components between `root` and `rel`'s parent
/// contain no symlinks, and create `target_parent` if it does not exist yet.
///
/// `target_parent` is the already-computed `root.join(rel).parent()` (if any).
/// Directories already recorded in `verified_dirs` are skipped, and directories
/// checked or created here are added to it.
///
/// Returns the first symlinked directory component found, if any; otherwise
/// `Ok(None)`.
fn prepare_target_parent(
    root: &Path,
    rel: &Path,
    target_parent: Option<&Path>,
    verified_dirs: &mut HashSet<PathBuf>,
) -> io::Result<Option<PathBuf>> {
    if target_parent.is_some_and(|parent| verified_dirs.contains(parent)) {
        return Ok(None);
    }

    if let Some(link) = first_symlink_in_parent(root, rel, verified_dirs)? {
        return Ok(Some(link));
    }

    // An existing parent was already recorded as verified by the check above.
    if let Some(parent) = target_parent
        && !verified_dirs.contains(parent)
    {
        fs::create_dir_all(parent)?;
        mark_parent_dirs_verified(root, rel, verified_dirs);
    }

    Ok(None)
}

#[cfg(test)]
mod collect_files_tests {
    //! [collect_files] tests.

    use super::*;
    use crate::test_utils::{temp_dir, write_file};

    #[test]
    fn collect_files_returns_empty_for_empty_dir() {
        let dir = temp_dir("collect_empty");
        fs::create_dir_all(&dir).unwrap();

        let files = collect_files(&dir, &mut |_| {}, &|| false);
        assert!(files.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collect_files_collects_files_recursively() {
        let dir = temp_dir("collect_recursive");
        write_file(&dir.join("a.txt"), b"a");
        write_file(&dir.join("sub").join("b.txt"), b"b");
        write_file(&dir.join("sub").join("deep").join("c.txt"), b"c");

        let mut files: Vec<PathBuf> = collect_files(&dir, &mut |_| {}, &|| false)
            .into_iter()
            .collect();
        files.sort();

        assert_eq!(
            files,
            vec![
                dir.join("a.txt"),
                dir.join("sub").join("b.txt"),
                dir.join("sub").join("deep").join("c.txt"),
            ]
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collect_files_returns_empty_for_missing_root() {
        let dir = temp_dir("collect_missing");
        assert!(collect_files(&dir, &mut |_| {}, &|| false).is_empty());
    }

    #[test]
    fn collect_files_stops_when_cancelled() {
        let dir = temp_dir("collect_cancelled");
        write_file(&dir.join("a.txt"), b"a");
        write_file(&dir.join("b.txt"), b"b");

        // The first check happens before the first entry is processed; request
        // cancellation on the next check to prove that the walk stops early.
        let checks = std::cell::Cell::new(0);
        let is_cancelled = || {
            let check = checks.get();
            checks.set(check + 1);
            check > 0
        };

        let files = collect_files(&dir, &mut |_| {}, &is_cancelled);

        assert!(files.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collect_files_skips_hidden_files_and_directories() {
        let dir = temp_dir("collect_hidden");
        write_file(&dir.join("visible.txt"), b"visible");
        write_file(&dir.join(".hidden.txt"), b"hidden");
        write_file(&dir.join(".hidden_dir").join("nested.txt"), b"nested");

        let files = collect_files(&dir, &mut |_| {}, &|| false);
        assert_eq!(files.len(), 1);
        assert!(files.contains(&dir.join("visible.txt")));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collect_files_respects_ignore_file() {
        let dir = temp_dir("collect_ignore");
        write_file(&dir.join(".ignore"), b"ignored.txt\nignored_dir/\n");
        write_file(&dir.join("visible.txt"), b"visible");
        write_file(&dir.join("ignored.txt"), b"ignored");
        write_file(&dir.join("ignored_dir").join("nested.txt"), b"nested");

        let files = collect_files(&dir, &mut |_| {}, &|| false);
        assert_eq!(files.len(), 1);
        assert!(files.contains(&dir.join("visible.txt")));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn collect_files_respects_gitignore_inside_git_repository() {
        let dir = temp_dir("collect_gitignore");
        fs::create_dir_all(dir.join(".git")).unwrap();
        write_file(&dir.join(".gitignore"), b"ignored.txt\n");
        write_file(&dir.join("visible.txt"), b"visible");
        write_file(&dir.join("ignored.txt"), b"ignored");

        let files = collect_files(&dir, &mut |_| {}, &|| false);
        assert_eq!(files.len(), 1);
        assert!(files.contains(&dir.join("visible.txt")));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn collect_files_skips_all_symlinks() {
        let dir = temp_dir("collect_symlinks");
        write_file(&dir.join("real.txt"), b"real");
        std::os::unix::fs::symlink(dir.join("real.txt"), dir.join("link.txt")).unwrap();
        write_file(&dir.join("real_dir").join("nested.txt"), b"nested");
        std::os::unix::fs::symlink(dir.join("real_dir"), dir.join("link_dir")).unwrap();
        std::os::unix::fs::symlink(dir.join("missing.txt"), dir.join("broken_link.txt")).unwrap();

        let files = collect_files(&dir, &mut |_| {}, &|| false);
        assert_eq!(files.len(), 2);
        assert!(files.contains(&dir.join("real.txt")));
        assert!(files.contains(&dir.join("real_dir").join("nested.txt")));
        // Symlinks are neither collected nor followed, whether they point to a
        // file, a directory, or nothing at all.
        assert!(!files.contains(&dir.join("link.txt")));
        assert!(!files.contains(&dir.join("link_dir")));
        assert!(!files.contains(&dir.join("link_dir").join("nested.txt")));
        assert!(!files.contains(&dir.join("broken_link.txt")));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn collect_files_skips_symlinked_root() {
        let dir = temp_dir("collect_symlink_root");
        write_file(&dir.join("real").join("a.txt"), b"a");
        let root = dir.join("link");
        std::os::unix::fs::symlink(dir.join("real"), &root).unwrap();

        let files = collect_files(&root, &mut |_| {}, &|| false);
        assert!(files.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn collect_files_reports_unreadable_directory() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("collect_unreadable");
        let locked = dir.join("locked");
        write_file(&locked.join("nested.txt"), b"nested");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

        // Root and some filesystems ignore the permission, so only assert when
        // the directory really cannot be read.
        let unreadable = fs::read_dir(&locked).is_err();

        let mut reported = Vec::new();
        let files = collect_files(&dir, &mut |message| reported.push(message), &|| false);

        // Restore access so the test directory can be removed.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir_all(&dir).unwrap();

        if unreadable {
            assert!(files.is_empty());
            assert!(reported.iter().any(|message| message.contains("locked")));
        }
    }
}

#[cfg(test)]
mod copy_file_list_tests {
    //! [copy_file_list] tests.

    use super::*;
    use crate::test_utils::{hidden_bar, temp_dir, write_file};

    #[test]
    fn copy_file_list_preserves_relative_structure() {
        let dir = temp_dir("copy_list");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"a");
        write_file(&src.join("sub").join("b.txt"), b"b");

        let files = vec![
            (PathBuf::from("a.txt"), 1),
            (PathBuf::from("sub").join("b.txt"), 1),
        ];
        copy_file_list(&src, &dst, &files, &hidden_bar(), || false).unwrap();

        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(dst.join("sub").join("b.txt")).unwrap(), b"b");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn copy_file_list_reuses_existing_destination_directories() {
        let dir = temp_dir("copy_list_existing_dirs");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("nested").join("a.txt"), b"a");
        write_file(&src.join("nested").join("b.txt"), b"b");
        fs::create_dir_all(dst.join("nested")).unwrap();

        let files = vec![
            (PathBuf::from("nested").join("a.txt"), 1),
            (PathBuf::from("nested").join("b.txt"), 1),
        ];
        let failures = copy_file_list(&src, &dst, &files, &hidden_bar(), || false).unwrap();

        assert!(failures.is_empty());
        assert_eq!(fs::read(dst.join("nested").join("a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(dst.join("nested").join("b.txt")).unwrap(), b"b");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn copy_file_list_stops_before_copying_when_cancelled() {
        let dir = temp_dir("copy_list_cancel");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"a");
        write_file(&src.join("sub").join("b.txt"), b"b");

        let files = vec![
            (PathBuf::from("a.txt"), 1),
            (PathBuf::from("sub").join("b.txt"), 1),
        ];
        let failures = copy_file_list(&src, &dst, &files, &hidden_bar(), || true).unwrap();

        // A cancellation observed before the first file leaves the destination
        // untouched and reports no copy failures.
        assert!(failures.is_empty());
        assert!(!dst.join("a.txt").exists());
        assert!(!dst.join("sub").join("b.txt").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn copy_file_list_stops_after_current_file_when_cancelled() {
        let dir = temp_dir("copy_list_cancel_mid");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("a.txt"), b"a");
        write_file(&src.join("sub").join("b.txt"), b"b");

        let files = vec![
            (PathBuf::from("a.txt"), 1),
            (PathBuf::from("sub").join("b.txt"), 1),
        ];
        // Allow the first file to copy, then request cancellation before the
        // second one starts.
        let checks = std::cell::Cell::new(0);
        let is_cancelled = || {
            let call = checks.get();
            checks.set(call + 1);
            call > 0
        };
        let failures = copy_file_list(&src, &dst, &files, &hidden_bar(), is_cancelled).unwrap();

        // The file being copied is finished, the next one is not started, and
        // no copy failure is reported.
        assert!(failures.is_empty());
        assert_eq!(fs::read(dst.join("a.txt")).unwrap(), b"a");
        assert!(!dst.join("sub").join("b.txt").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn copy_file_list_records_failed_files_and_continues() {
        let dir = temp_dir("copy_list_fail");
        let src = dir.join("src");
        let dst = dir.join("dst");
        write_file(&src.join("good.txt"), b"ok");
        fs::create_dir_all(&dst).unwrap();

        // The second entry's source does not exist, so that copy fails, but the
        // remaining files are still copied. The bar is finished by the caller
        // (`Task::run`), not by `copy_file_list`.
        let files = vec![
            (PathBuf::from("good.txt"), 2),
            (PathBuf::from("missing.txt"), 0),
        ];
        let bar = hidden_bar();
        let failures = copy_file_list(&src, &dst, &files, &bar, || false).unwrap();

        // The good file is copied and the missing one is recorded as a failure
        // together with its error message.
        assert_eq!(fs::read(dst.join("good.txt")).unwrap(), b"ok");
        assert_eq!(failures.len(), 1);
        let (failed_path, error_message) = &failures[0];
        assert_eq!(failed_path, &src.join("missing.txt"));
        assert!(!error_message.is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn copy_file_list_does_not_follow_destination_directory_symlink() {
        let dir = temp_dir("copy_list_dst_dir_symlink");
        let src = dir.join("src");
        let dst = dir.join("dst");
        let outside = dir.join("outside");
        write_file(&src.join("sub").join("a.txt"), b"a");
        fs::create_dir_all(&dst).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dst.join("sub")).unwrap();

        let files = vec![(PathBuf::from("sub").join("a.txt"), 1)];
        let failures = copy_file_list(&src, &dst, &files, &hidden_bar(), || false).unwrap();

        // The file is reported as failed and nothing is written through the
        // link, which itself is left intact.
        assert_eq!(failures.len(), 1);
        let (failed_path, error_message) = &failures[0];
        assert_eq!(failed_path, &src.join("sub").join("a.txt"));
        assert!(error_message.contains("symlink"));
        assert!(!outside.join("a.txt").exists());
        assert!(
            fs::symlink_metadata(dst.join("sub"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn copy_file_list_rechecks_symlink_below_verified_parent() {
        let dir = temp_dir("copy_list_cached_symlink");
        let src = dir.join("src");
        let dst = dir.join("dst");
        let outside = dir.join("outside");
        write_file(&src.join("safe").join("one.txt"), b"one");
        write_file(&src.join("safe").join("link").join("two.txt"), b"two");
        fs::create_dir_all(dst.join("safe")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, dst.join("safe").join("link")).unwrap();

        // The first file verifies and caches `dst/safe`; the second must still
        // detect the symlink in the component below it.
        let files = vec![
            (PathBuf::from("safe").join("one.txt"), 3),
            (PathBuf::from("safe").join("link").join("two.txt"), 3),
        ];
        let failures = copy_file_list(&src, &dst, &files, &hidden_bar(), || false).unwrap();

        assert_eq!(failures.len(), 1);
        let (failed_path, error_message) = &failures[0];
        assert_eq!(failed_path, &src.join("safe").join("link").join("two.txt"));
        assert!(error_message.contains("symlink"));
        assert_eq!(fs::read(dst.join("safe").join("one.txt")).unwrap(), b"one");
        assert!(!outside.join("two.txt").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn copy_file_list_preserves_destination_on_failed_copy() {
        let dir = temp_dir("copy_list_preserve");
        let src = dir.join("src");
        let dst = dir.join("dst");
        // A directory passed as a "file" opens successfully on Unix but fails
        // on read (EISDIR), after the temporary file has been created.
        fs::create_dir_all(src.join("dir_a")).unwrap();
        fs::create_dir_all(&dst).unwrap();
        // A pre-existing destination that must survive the failed copy intact.
        write_file(&dst.join("dir_a"), b"original");

        let files = vec![(PathBuf::from("dir_a"), 0)];
        let bar = hidden_bar();
        let failures = copy_file_list(&src, &dst, &files, &bar, || false).unwrap();

        // The failed copy is recorded (path and error message), and the
        // existing destination is intact.
        assert_eq!(failures.len(), 1);
        let (failed_path, error_message) = &failures[0];
        assert_eq!(failed_path, &src.join("dir_a"));
        assert!(!error_message.is_empty());
        assert_eq!(fs::read(dst.join("dir_a")).unwrap(), b"original");

        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod copy_file_stream_tests {
    //! [copy_file_stream] tests.

    use super::*;
    use crate::test_utils::{hidden_bar, temp_dir, write_file};

    #[test]
    fn copy_file_stream_copies_contents() {
        let dir = temp_dir("copy_stream");
        let src = dir.join("src.txt");
        let dst = dir.join("dst.txt");
        write_file(&src, b"hello world");

        copy_file_stream(&src, &dst, &hidden_bar()).unwrap();

        assert_eq!(fs::read(&dst).unwrap(), b"hello world");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn copy_file_stream_copies_large_files() {
        let dir = temp_dir("copy_stream_large");
        let src = dir.join("src.bin");
        let dst = dir.join("dst.bin");

        // Larger than the copy buffer, forcing several read/write loops.
        let content = vec![0xABu8; IO_BUFFER_SIZE * 2 + 1];
        write_file(&src, &content);

        copy_file_stream(&src, &dst, &hidden_bar()).unwrap();

        assert_eq!(fs::read(&dst).unwrap(), content);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn copy_file_stream_errors_on_missing_source() {
        let dir = temp_dir("copy_stream_missing");
        fs::create_dir_all(&dir).unwrap();

        assert!(copy_file_stream(&dir.join("nope"), &dir.join("dst"), &hidden_bar()).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn copy_file_stream_preserves_existing_destination_on_failure() {
        let dir = temp_dir("copy_stream_preserve");
        let src = dir.join("src");
        let dst = dir.join("dst");
        // A directory passed as a "file" opens successfully on Unix but fails
        // on read (EISDIR), after the temporary file has been created.
        fs::create_dir_all(src.join("dir_a")).unwrap();
        // A pre-existing destination that must survive the failed copy intact.
        write_file(&dst, b"original");

        let bar = hidden_bar();
        let result = copy_file_stream(&src.join("dir_a"), &dst, &bar);

        assert!(result.is_err());
        assert_eq!(fs::read(&dst).unwrap(), b"original");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn copy_file_stream_does_not_write_through_destination_symlink() {
        let dir = temp_dir("copy_stream_dst_symlink");
        let src = dir.join("src.txt");
        let target = dir.join("target.txt");
        let dst = dir.join("dst.txt");
        write_file(&src, b"new");
        write_file(&target, b"original");
        std::os::unix::fs::symlink(&target, &dst).unwrap();

        copy_file_stream(&src, &dst, &hidden_bar()).unwrap();

        // The symlink itself is replaced by the copied file; its target is
        // left untouched instead of being written through.
        assert_eq!(fs::read(&dst).unwrap(), b"new");
        assert!(!fs::symlink_metadata(&dst).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&target).unwrap(), b"original");

        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod files_differ_tests {
    //! [files_differ] tests.

    use super::*;
    use crate::test_utils::{temp_dir, write_file};

    #[test]
    fn files_differ_identical_contents_is_false() {
        let dir = temp_dir("differ_same");
        let a = dir.join("a");
        let b = dir.join("b");
        write_file(&a, b"same content");
        write_file(&b, b"same content");

        assert!(!files_differ(&a, &b).unwrap());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_differ_empty_files_are_identical() {
        let dir = temp_dir("differ_empty");
        let a = dir.join("a");
        let b = dir.join("b");
        write_file(&a, b"");
        write_file(&b, b"");

        assert!(!files_differ(&a, &b).unwrap());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_differ_different_size_is_true() {
        let dir = temp_dir("differ_size");
        let a = dir.join("a");
        let b = dir.join("b");
        write_file(&a, b"short");
        write_file(&b, b"a much longer content");

        assert!(files_differ(&a, &b).unwrap());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_differ_different_content_same_size_is_true() {
        let dir = temp_dir("differ_content");
        let a = dir.join("a");
        let b = dir.join("b");
        write_file(&a, b"aaaa");
        write_file(&b, b"bbbb");

        assert!(files_differ(&a, &b).unwrap());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_differ_large_files_differing_at_the_end() {
        let dir = temp_dir("differ_large");
        let a = dir.join("a");
        let b = dir.join("b");

        // Larger than the comparison buffer, so the comparison loops over
        // multiple chunks; the files differ only in the last byte.
        let mut content_a = vec![b'x'; IO_BUFFER_SIZE * 2 + 1];
        let mut content_b = content_a.clone();
        *content_a.last_mut().unwrap() = b'a';
        *content_b.last_mut().unwrap() = b'b';
        write_file(&a, &content_a);
        write_file(&b, &content_b);

        assert!(files_differ(&a, &b).unwrap());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_differ_errors_on_missing_file() {
        let dir = temp_dir("differ_missing");
        let a = dir.join("a");
        write_file(&a, b"x");

        assert!(files_differ(&a, &dir.join("nope")).is_err());

        fs::remove_dir_all(&dir).unwrap();
    }
}
