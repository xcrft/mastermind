//! Race-safe allocation of canonical `.mastermind/tasks/<id>-<slug>/spec.md` files.

use crate::bounded_fs::{
    inspect_absent_path, inspect_path_kind_with_capability,
    open_locked_regular_file_with_capability, read_directory_names_with_capability,
    read_regular_file_with_capability, write_atomic_regular_file_expected_with_capability,
    AtomicWriteExpectation, BoundedPathKind, BoundedReadError, ReadControl, RootCapability,
};
use std::path::{Path, PathBuf};

const TASK_ENTRY_LIMIT: usize = 100_000;
const SCAFFOLD_FILE_LIMIT: u64 = 4 * 1024 * 1024;

/// Backups kept under `.mastermind/` when a write replaces project-owned text.
/// `oldest` is the first backup and is never overwritten. `latest` is the
/// file from the previous overwrite, when there was already an oldest copy.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ScaffoldBackup {
    pub oldest: PathBuf,
    pub latest: Option<PathBuf>,
}

impl ScaffoldBackup {
    /// A short line that names every copy that was kept.
    pub fn preserved_message(&self, name: &str) -> String {
        match &self.latest {
            None => format!("preserved existing {name} → {}", self.oldest.display()),
            Some(latest) => format!(
                "preserved existing {name} → {} (oldest) and {} (latest)",
                self.oldest.display(),
                latest.display()
            ),
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct ScaffoldFileOutcome {
    pub written: bool,
    pub backup: Option<ScaffoldBackup>,
}

fn into_io_error(error: BoundedReadError) -> std::io::Error {
    match error {
        BoundedReadError::Io(error) => error,
        error => std::io::Error::other(error),
    }
}

fn validate_slug(slug: &str) -> std::io::Result<()> {
    let valid = !slug.is_empty()
        && slug.len() <= 40
        && !slug.starts_with('-')
        && !slug.ends_with('-')
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "task slug must contain 1-40 lowercase ASCII letters, digits, or interior hyphens",
        ))
    }
}

fn next_task_number(names: &[std::ffi::OsString]) -> std::io::Result<u32> {
    let current = names
        .iter()
        .filter_map(|name| name.to_str())
        .filter_map(|name| name.split('-').next())
        .filter_map(|prefix| prefix.parse::<u32>().ok())
        .max()
        .unwrap_or(0);
    current.checked_add(1).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "task number space is exhausted",
        )
    })
}

enum PublishedPath {
    Missing,
    ValidRegular,
    EmptyRegular,
    Unusable(String),
}

fn path_kind_error(error: BoundedReadError) -> std::io::Error {
    match error {
        BoundedReadError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => error,
        error => into_io_error(error),
    }
}

fn inspect_published_path(root: &RootCapability, path: &Path) -> std::io::Result<PublishedPath> {
    match inspect_path_kind_with_capability(root, path, ReadControl::default()) {
        Ok(BoundedPathKind::RegularFile) => {
            let file = read_regular_file_with_capability(
                root,
                path,
                SCAFFOLD_FILE_LIMIT,
                SCAFFOLD_FILE_LIMIT,
                ReadControl::default(),
            )
            .map_err(|error| match error {
                BoundedReadError::TooLarge { .. } => {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
                }
                error => into_io_error(error),
            })?;
            if file.bytes.is_empty() {
                Ok(PublishedPath::EmptyRegular)
            } else {
                Ok(PublishedPath::ValidRegular)
            }
        }
        Ok(BoundedPathKind::Directory) => Ok(PublishedPath::Unusable(format!(
            "refusing to use {} as a backup: it is a directory",
            path.display()
        ))),
        Ok(BoundedPathKind::Other) => Ok(PublishedPath::Unusable(format!(
            "refusing to use {} as a backup: it is a symlink or other special path",
            path.display()
        ))),
        Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(PublishedPath::Missing)
        }
        Err(error) => Err(into_io_error(error)),
    }
}

fn unusable_backup_error(message: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

/// Publish a new regular file through a temporary in the same directory and
/// a no-clobber rename. An existing symlink, directory, empty file or other
/// special path is an error, never a successful no-clobber.
fn create_file_no_clobber(root: &RootCapability, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    match inspect_published_path(root, path)? {
        PublishedPath::Missing => {}
        PublishedPath::ValidRegular => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("file already exists: {}", path.display()),
            ));
        }
        PublishedPath::EmptyRegular => {
            return Err(unusable_backup_error(format!(
                "refusing to use {} as a backup: it is empty or incomplete",
                path.display()
            )));
        }
        PublishedPath::Unusable(message) => return Err(unusable_backup_error(message)),
    }
    let absent = inspect_absent_path(root, path, ReadControl::default())
        .map_err(path_kind_error)?
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("file already exists: {}", path.display()),
            )
        })?;
    write_atomic_regular_file_expected_with_capability(
        root,
        path,
        bytes,
        false,
        AtomicWriteExpectation::Missing(absent),
    )
    .map_err(into_io_error)
}

fn backup_stem(root: &RootCapability, path: &Path) -> std::io::Result<String> {
    let relative = root.repository_relative(path).map_err(into_io_error)?;
    let encoded = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().replace('%', "%25"))
        .collect::<Vec<_>>()
        .join("%2F");
    if encoded.is_empty() {
        Ok("scaffold".into())
    } else {
        Ok(encoded)
    }
}

fn backup_paths_for(root: &RootCapability, path: &Path) -> std::io::Result<(PathBuf, PathBuf)> {
    let stem = backup_stem(root, path)?;
    let backup_dir = root.requested_root().join(".mastermind");
    Ok((
        backup_dir.join(format!("{stem}.mastermind-backup")),
        backup_dir.join(format!("{stem}.mastermind-backup.latest")),
    ))
}

fn create_backup(
    root: &RootCapability,
    path: &Path,
    bytes: &[u8],
) -> std::io::Result<ScaffoldBackup> {
    let backup_dir = root.requested_root().join(".mastermind");
    root.ensure_directory(&backup_dir).map_err(into_io_error)?;
    let (oldest, latest) = backup_paths_for(root, path)?;
    match inspect_published_path(root, &oldest)? {
        PublishedPath::Missing => {
            create_file_no_clobber(root, &oldest, bytes)?;
            Ok(ScaffoldBackup {
                oldest,
                latest: None,
            })
        }
        PublishedPath::ValidRegular => match inspect_published_path(root, &latest)? {
            PublishedPath::Missing | PublishedPath::ValidRegular => {
                write_atomic_regular_file_expected_with_capability(
                    root,
                    &latest,
                    bytes,
                    false,
                    AtomicWriteExpectation::Any,
                )
                .map_err(into_io_error)?;
                Ok(ScaffoldBackup {
                    oldest,
                    latest: Some(latest),
                })
            }
            PublishedPath::EmptyRegular => Err(unusable_backup_error(format!(
                "refusing to use {} as a backup: it is empty or incomplete",
                latest.display()
            ))),
            PublishedPath::Unusable(message) => Err(unusable_backup_error(message)),
        },
        PublishedPath::EmptyRegular => Err(unusable_backup_error(format!(
            "refusing to use {} as a backup: it is empty or incomplete",
            oldest.display()
        ))),
        PublishedPath::Unusable(message) => Err(unusable_backup_error(message)),
    }
}

/// Create a repository directory without following any path component.
/// A symlink or a file at that path is a clear error, not a directory to use.
pub fn ensure_repository_directory(repo_root: &Path, path: &Path) -> std::io::Result<bool> {
    let root = RootCapability::open(repo_root).map_err(into_io_error)?;
    match inspect_path_kind_with_capability(&root, path, ReadControl::default()) {
        Ok(BoundedPathKind::Directory) => Ok(false),
        Ok(BoundedPathKind::RegularFile) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{} must be a real directory, not a file", path.display()),
        )),
        Ok(BoundedPathKind::Other) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{} must be a real directory, not a symlink or other special path",
                path.display()
            ),
        )),
        Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            root.ensure_directory(path).map_err(into_io_error)?;
            Ok(true)
        }
        Err(error) => Err(into_io_error(error)),
    }
}

/// Whether an entry under `.mastermind/tasks` can be a task. Names that start
/// with `_` or `.` hold drafts, archives and shared files such as
/// `_lessons.md`, so no command treats them as tasks.
pub fn is_task_entry(name: &str) -> bool {
    !name.starts_with('_') && !name.starts_with('.')
}

/// Whether a name in a `.mastermind/tasks` listing can be a task directory.
/// Loose `*.md` notes beside the task directories are never tasks.
pub fn is_task_directory_entry(name: &str) -> bool {
    is_task_entry(name) && !name.ends_with(".md")
}

/// Enumerate canonical task contracts without following repository links or
/// retaining an unbounded directory listing. `None` means the task directory
/// is absent; an existing linked or non-directory path is an error.
pub fn discover_canonical_task_specs(repo_root: &Path) -> std::io::Result<Option<Vec<PathBuf>>> {
    let root = RootCapability::open(repo_root).map_err(into_io_error)?;
    let tasks_dir = root.requested_root().join(".mastermind/tasks");
    match inspect_path_kind_with_capability(&root, &tasks_dir, ReadControl::default()) {
        Ok(BoundedPathKind::Directory) => {}
        Ok(_) => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                ".mastermind/tasks must be a real directory",
            ));
        }
        Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(into_io_error(error)),
    }
    let names = read_directory_names_with_capability(
        &root,
        &tasks_dir,
        TASK_ENTRY_LIMIT,
        ReadControl::default(),
    )
    .map_err(into_io_error)?;
    let mut specs = Vec::new();
    for name in names {
        if name.to_str().is_some_and(|name| !is_task_entry(name)) {
            continue;
        }
        let task_dir = tasks_dir.join(name);
        match inspect_path_kind_with_capability(&root, &task_dir, ReadControl::default()) {
            Ok(BoundedPathKind::Directory) => {}
            Ok(BoundedPathKind::RegularFile) => continue,
            Ok(BoundedPathKind::Other) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "task entry must be a real directory or regular file: {}",
                        task_dir.display()
                    ),
                ));
            }
            Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            Err(error) => return Err(into_io_error(error)),
        }
        let spec = task_dir.join("spec.md");
        match inspect_path_kind_with_capability(&root, &spec, ReadControl::default()) {
            Ok(BoundedPathKind::RegularFile) => specs.push(spec),
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("task spec must be a real regular file: {}", spec.display()),
                ));
            }
            Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(into_io_error(error)),
        }
    }
    specs.sort();
    Ok(Some(specs))
}

/// Return legacy flat task specs for migration diagnostics through the same
/// bounded, no-follow task-directory capability.
#[doc(hidden)]
pub fn discover_legacy_flat_specs(repo_root: &Path) -> std::io::Result<Vec<String>> {
    let root = RootCapability::open(repo_root).map_err(into_io_error)?;
    let tasks_dir = root.requested_root().join(".mastermind/tasks");
    let names = read_directory_names_with_capability(
        &root,
        &tasks_dir,
        TASK_ENTRY_LIMIT,
        ReadControl::default(),
    )
    .map_err(into_io_error)?;
    let mut specs = Vec::new();
    for name in names {
        let Some(name) = name.to_str() else {
            continue;
        };
        // A legacy spec's own report and audit sit beside it as `<stem>.*.md`.
        if !name.ends_with(".md")
            || !is_task_entry(name)
            || name.ends_with(".executor-report.md")
            || name.ends_with(".audit.md")
        {
            continue;
        }
        let path = tasks_dir.join(name);
        match inspect_path_kind_with_capability(&root, &path, ReadControl::default()) {
            Ok(BoundedPathKind::RegularFile) => specs.push(name.to_string()),
            Ok(_) => {}
            Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(into_io_error(error)),
        }
    }
    specs.sort();
    Ok(specs)
}

/// Write a generated project file under the shared scaffold lock. Existing
/// files are preserved unless `force` is set. A forced replacement first
/// copies the observed version under `.mastermind/`. The first copy is
/// `<relative-path>.mastermind-backup` and is never overwritten. A later
/// overwrite also writes `<relative-path>.mastermind-backup.latest` with the
/// previous file. Slashes in the relative path are encoded so two files with
/// the same basename keep separate backups.
pub fn write_project_file(
    repo_root: &Path,
    path: &Path,
    contents: &str,
    force: bool,
) -> std::io::Result<ScaffoldFileOutcome> {
    // Without `force` an existing file is kept unread, whatever its size.
    rewrite_project_file(repo_root, path, !force, |_| {
        Ok(Some((contents.to_string(), true)))
    })
}

/// Rewrite one project file from its current text under the scaffold lock.
/// `compose` receives the current bytes, or `None` for an absent file, and
/// returns `None` to leave the file unchanged, or the new text and whether
/// to keep a backup of the previous file. A backup is the oldest copy under
/// `.mastermind/`, plus a latest copy when that oldest file is already there.
/// A file over the scaffold limit fails with `InvalidData`.
pub fn update_project_file(
    repo_root: &Path,
    path: &Path,
    compose: impl FnOnce(Option<&[u8]>) -> std::io::Result<Option<(String, bool)>>,
) -> std::io::Result<ScaffoldFileOutcome> {
    rewrite_project_file(repo_root, path, false, compose)
}

fn rewrite_project_file(
    repo_root: &Path,
    path: &Path,
    keep_existing: bool,
    compose: impl FnOnce(Option<&[u8]>) -> std::io::Result<Option<(String, bool)>>,
) -> std::io::Result<ScaffoldFileOutcome> {
    let root = RootCapability::open(repo_root).map_err(into_io_error)?;
    let mastermind_dir = root.requested_root().join(".mastermind");
    root.ensure_directory(&mastermind_dir)
        .map_err(into_io_error)?;
    let lock_path = mastermind_dir.join(".scaffold.lock");
    let lock =
        open_locked_regular_file_with_capability(&root, &lock_path).map_err(into_io_error)?;
    let result = (|| {
        let relative = root.repository_relative(path).map_err(into_io_error)?;
        if let Some(parent) = relative
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            root.ensure_directory(&root.requested_root().join(parent))
                .map_err(into_io_error)?;
        }
        let existing = match inspect_path_kind_with_capability(&root, path, ReadControl::default())
        {
            Ok(BoundedPathKind::RegularFile) if keep_existing => {
                return Ok(ScaffoldFileOutcome {
                    written: false,
                    backup: None,
                })
            }
            Ok(BoundedPathKind::RegularFile) => Some(
                read_regular_file_with_capability(
                    &root,
                    path,
                    SCAFFOLD_FILE_LIMIT,
                    SCAFFOLD_FILE_LIMIT,
                    ReadControl::default(),
                )
                .map_err(|error| match error {
                    BoundedReadError::TooLarge { .. } => {
                        std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
                    }
                    error => into_io_error(error),
                })?,
            ),
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("scaffold target is not a regular file: {}", path.display()),
                ))
            }
            Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                None
            }
            Err(error) => return Err(into_io_error(error)),
        };
        let Some((contents, backup)) =
            compose(existing.as_ref().map(|file| file.bytes.as_slice()))?
        else {
            return Ok(ScaffoldFileOutcome {
                written: false,
                backup: None,
            });
        };
        if contents.len() as u64 > SCAFFOLD_FILE_LIMIT {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "generated scaffold has {} bytes, limit is {SCAFFOLD_FILE_LIMIT}",
                    contents.len()
                ),
            ));
        }
        let Some(existing) = existing else {
            create_file_no_clobber(&root, path, contents.as_bytes())?;
            return Ok(ScaffoldFileOutcome {
                written: true,
                backup: None,
            });
        };
        let backup = if backup {
            Some(create_backup(&root, path, &existing.bytes)?)
        } else {
            None
        };
        write_atomic_regular_file_expected_with_capability(
            &root,
            path,
            contents.as_bytes(),
            false,
            AtomicWriteExpectation::File(existing.identity),
        )
        .map_err(into_io_error)?;
        Ok(ScaffoldFileOutcome {
            written: true,
            backup,
        })
    })();
    let unlock = lock.unlock();
    match (result, unlock) {
        (Err(error), _) => Err(error),
        (Ok(outcome), Ok(())) => Ok(outcome),
        (Ok(_), Err(error)) => Err(error),
    }
}

/// Allocate one task number while holding the repository's scaffold lock, then
/// publish its spec through a no-follow `create_new` handle. Concurrent
/// `new-spec` processes cannot reuse an id or overwrite an existing spec.
pub fn create_numbered_spec(
    repo_root: &Path,
    slug: &str,
    render: impl FnOnce(u32) -> String,
) -> std::io::Result<PathBuf> {
    validate_slug(slug)?;
    let root = RootCapability::open(repo_root).map_err(into_io_error)?;
    let mastermind_dir = root.requested_root().join(".mastermind");
    let tasks_dir = mastermind_dir.join("tasks");
    root.ensure_directory(&tasks_dir).map_err(into_io_error)?;

    let lock_path = mastermind_dir.join(".new-spec.lock");
    let lock =
        open_locked_regular_file_with_capability(&root, &lock_path).map_err(into_io_error)?;
    let result = (|| {
        let names = read_directory_names_with_capability(
            &root,
            &tasks_dir,
            TASK_ENTRY_LIMIT,
            ReadControl::default(),
        )
        .map_err(into_io_error)?;
        let number = next_task_number(&names)?;
        let task_dir = tasks_dir.join(format!("{number:03}-{slug}"));
        if inspect_absent_path(&root, &task_dir, ReadControl::default())
            .map_err(into_io_error)?
            .is_none()
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("task path already exists: {}", task_dir.display()),
            ));
        }
        root.ensure_directory(&task_dir).map_err(into_io_error)?;

        let spec_path = task_dir.join("spec.md");
        let body = render(number);
        create_file_no_clobber(&root, &spec_path, body.as_bytes())?;
        Ok(spec_path)
    })();
    let unlock = lock.unlock();
    match (result, unlock) {
        (Err(error), _) => Err(error),
        (Ok(path), Ok(())) => Ok(path),
        (Ok(_), Err(error)) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Barrier};

    #[test]
    fn task_discovery_returns_only_real_canonical_and_legacy_specs() {
        let root = tempfile::tempdir().unwrap();
        let tasks = root.path().join(".mastermind/tasks");
        std::fs::create_dir_all(tasks.join("002-real")).unwrap();
        std::fs::create_dir_all(tasks.join("001-no-spec")).unwrap();
        std::fs::write(tasks.join("002-real/spec.md"), "# Real\n").unwrap();
        std::fs::write(tasks.join("003-legacy.md"), "# Legacy\n").unwrap();
        std::fs::write(tasks.join("_ignored.md"), "# Ignored\n").unwrap();
        std::fs::write(tasks.join("004-not-a-directory"), "file\n").unwrap();

        assert_eq!(
            discover_canonical_task_specs(root.path()).unwrap(),
            Some(vec![tasks.join("002-real/spec.md")])
        );
        assert_eq!(
            discover_legacy_flat_specs(root.path()).unwrap(),
            vec!["003-legacy.md"]
        );
    }

    #[test]
    fn entries_that_start_with_an_underscore_or_a_dot_are_not_tasks() {
        let root = tempfile::tempdir().unwrap();
        let tasks = root.path().join(".mastermind/tasks");
        for task in ["001-real", "_draft", ".archive"] {
            std::fs::create_dir_all(tasks.join(task)).unwrap();
            std::fs::write(tasks.join(task).join("spec.md"), "# Spec\n").unwrap();
        }
        // The lessons writer keeps its lock beside the lessons file.
        std::fs::write(tasks.join("_lessons.md.lock"), "").unwrap();
        assert_eq!(
            discover_canonical_task_specs(root.path()).unwrap(),
            Some(vec![tasks.join("001-real/spec.md")])
        );
        assert!(!is_task_directory_entry("_lessons.md.lock"));
        assert!(is_task_entry("001-real"));
        assert!(!is_task_entry("_draft") && !is_task_entry(".archive"));
    }

    #[test]
    fn a_legacy_flat_spec_is_counted_once_beside_its_own_report_and_audit() {
        let root = tempfile::tempdir().unwrap();
        let tasks = root.path().join(".mastermind/tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        for file in ["050-a.md", "050-a.audit.md", "050-a.executor-report.md"] {
            std::fs::write(tasks.join(file), "# Spec\n").unwrap();
        }
        assert_eq!(
            discover_legacy_flat_specs(root.path()).unwrap(),
            vec!["050-a.md"]
        );
    }

    #[test]
    fn repeated_allocations_get_distinct_numbers_and_preserve_specs() {
        let root = tempfile::tempdir().unwrap();
        let first = create_numbered_spec(root.path(), "first", |number| {
            format!("id: {number:03}\nfirst\n")
        })
        .unwrap();
        let second = create_numbered_spec(root.path(), "second", |number| {
            format!("id: {number:03}\nsecond\n")
        })
        .unwrap();

        assert!(first.ends_with("001-first/spec.md"));
        assert!(second.ends_with("002-second/spec.md"));
        assert_eq!(std::fs::read_to_string(first).unwrap(), "id: 001\nfirst\n");
        assert_eq!(
            std::fs::read_to_string(second).unwrap(),
            "id: 002\nsecond\n"
        );
    }

    #[test]
    fn concurrent_allocations_never_reuse_a_task_number() {
        const WORKERS: usize = 8;
        let root = tempfile::tempdir().unwrap();
        let root = Arc::new(root.path().to_path_buf());
        let barrier = Arc::new(Barrier::new(WORKERS));
        let workers = (0..WORKERS)
            .map(|worker| {
                let root = Arc::clone(&root);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    create_numbered_spec(&root, &format!("worker-{worker}"), |number| {
                        format!("id: {number:03}\n")
                    })
                    .unwrap()
                })
            })
            .collect::<Vec<_>>();
        let paths = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>();
        let numbers = paths
            .iter()
            .map(|path| {
                path.parent()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()[..3]
                    .to_string()
            })
            .collect::<BTreeSet<_>>();

        assert_eq!(numbers.len(), WORKERS);
        assert_eq!(numbers.first().map(String::as_str), Some("001"));
        assert_eq!(numbers.last().map(String::as_str), Some("008"));
    }

    fn listed_backups(root: &Path, file_name: &str) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        let prefixes = [
            format!("{file_name}.mastermind-backup"),
            format!("{file_name}.mastermind-backup."),
        ];
        for dir in [root, &root.join(".mastermind")] {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("");
                if name == prefixes[0] || name.starts_with(&prefixes[1]) {
                    paths.push(path);
                }
            }
        }
        paths.sort();
        paths
    }

    #[test]
    fn forced_project_writes_keep_oldest_and_latest_backups() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("CONTEXT.md");
        std::fs::write(&path, "first\n").unwrap();

        let first = write_project_file(root.path(), &path, "second\n", true).unwrap();
        let second = write_project_file(root.path(), &path, "third\n", true).unwrap();

        assert!(first.written);
        assert!(second.written);
        let oldest = root.path().join(".mastermind/CONTEXT.md.mastermind-backup");
        let latest = root
            .path()
            .join(".mastermind/CONTEXT.md.mastermind-backup.latest");
        assert_eq!(
            first.backup,
            Some(ScaffoldBackup {
                oldest: oldest.clone(),
                latest: None,
            })
        );
        assert_eq!(
            second.backup,
            Some(ScaffoldBackup {
                oldest: oldest.clone(),
                latest: Some(latest.clone()),
            })
        );
        assert_eq!(std::fs::read_to_string(&oldest).unwrap(), "first\n");
        assert_eq!(std::fs::read_to_string(&latest).unwrap(), "second\n");
        assert_eq!(
            listed_backups(root.path(), "CONTEXT.md"),
            vec![oldest, latest]
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "third\n");
    }

    #[test]
    fn a_stale_oldest_backup_is_left_and_the_previous_file_goes_to_latest() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("CONTEXT.md");
        let oldest = root.path().join(".mastermind/CONTEXT.md.mastermind-backup");
        std::fs::create_dir_all(oldest.parent().unwrap()).unwrap();
        std::fs::write(&oldest, "first kept\n").unwrap();
        std::fs::write(&path, "second\n").unwrap();

        let outcome = write_project_file(root.path(), &path, "third\n", true).unwrap();

        let latest = root
            .path()
            .join(".mastermind/CONTEXT.md.mastermind-backup.latest");
        assert_eq!(
            outcome.backup,
            Some(ScaffoldBackup {
                oldest: oldest.clone(),
                latest: Some(latest.clone()),
            })
        );
        assert_eq!(std::fs::read_to_string(oldest).unwrap(), "first kept\n");
        assert_eq!(std::fs::read_to_string(latest).unwrap(), "second\n");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "third\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_planted_symlink_backup_fails_without_following_or_reporting_preserved() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("CONTEXT.md");
        let outside = root.path().join("outside.md");
        let oldest = root.path().join(".mastermind/CONTEXT.md.mastermind-backup");
        std::fs::create_dir_all(oldest.parent().unwrap()).unwrap();
        std::fs::write(&outside, "do not overwrite\n").unwrap();
        symlink(&outside, &oldest).unwrap();
        std::fs::write(&path, "project\n").unwrap();

        let error = write_project_file(root.path(), &path, "replacement\n", true).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("symlink"),
            "unexpected error: {error}"
        );
        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "do not overwrite\n"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "project\n");
        assert!(!root
            .path()
            .join(".mastermind/CONTEXT.md.mastermind-backup.latest")
            .exists());
    }

    #[test]
    fn a_directory_or_empty_backup_fails_without_overwriting_the_original() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("CONTEXT.md");
        std::fs::write(&path, "project\n").unwrap();

        let oldest = root.path().join(".mastermind/CONTEXT.md.mastermind-backup");
        std::fs::create_dir_all(&oldest).unwrap();
        let error = write_project_file(root.path(), &path, "replacement\n", true).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("directory"),
            "unexpected error: {error}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "project\n");

        std::fs::remove_dir(&oldest).unwrap();
        std::fs::write(&oldest, "").unwrap();
        let error = write_project_file(root.path(), &path, "replacement\n", true).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("empty or incomplete"),
            "unexpected error: {error}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "project\n");
        assert_eq!(std::fs::read_to_string(&oldest).unwrap(), "");
    }

    #[test]
    fn an_empty_or_incomplete_latest_backup_fails_without_overwriting_the_original() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("CONTEXT.md");
        std::fs::write(&path, "project\n").unwrap();
        let oldest = root.path().join(".mastermind/CONTEXT.md.mastermind-backup");
        let latest = root
            .path()
            .join(".mastermind/CONTEXT.md.mastermind-backup.latest");
        std::fs::create_dir_all(oldest.parent().unwrap()).unwrap();
        std::fs::write(&oldest, "first\n").unwrap();
        std::fs::write(&latest, "").unwrap();
        let error = write_project_file(root.path(), &path, "replacement\n", true).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("empty or incomplete"),
            "unexpected error: {error}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "project\n");
        assert_eq!(std::fs::read_to_string(&oldest).unwrap(), "first\n");
        assert_eq!(std::fs::read_to_string(&latest).unwrap(), "");
    }

    #[test]
    fn a_hard_link_at_the_oldest_path_is_kept_and_its_target_is_not_rewritten() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("CONTEXT.md");
        std::fs::write(&path, "project\n").unwrap();
        let target = root.path().join("outside-oldest.txt");
        std::fs::write(&target, "linked oldest\n").unwrap();
        std::fs::create_dir_all(root.path().join(".mastermind")).unwrap();
        let oldest = root.path().join(".mastermind/CONTEXT.md.mastermind-backup");
        std::fs::hard_link(&target, &oldest).unwrap();
        write_project_file(root.path(), &path, "replacement\n", true).unwrap();
        assert_eq!(std::fs::read_to_string(&oldest).unwrap(), "linked oldest\n");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "linked oldest\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "replacement\n");
        let latest = root
            .path()
            .join(".mastermind/CONTEXT.md.mastermind-backup.latest");
        assert_eq!(std::fs::read_to_string(latest).unwrap(), "project\n");
    }

    #[test]
    fn backups_for_the_same_basename_in_different_directories_do_not_collide() {
        let root = tempfile::tempdir().unwrap();
        let top = root.path().join("CLAUDE.md");
        let nested = root.path().join("docs/CLAUDE.md");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&top, "top\n").unwrap();
        std::fs::write(&nested, "nested\n").unwrap();

        write_project_file(root.path(), &top, "top-new\n", true).unwrap();
        write_project_file(root.path(), &nested, "nested-new\n", true).unwrap();

        let top_backup = root.path().join(".mastermind/CLAUDE.md.mastermind-backup");
        let nested_backup = root
            .path()
            .join(".mastermind/docs%2FCLAUDE.md.mastermind-backup");
        assert_eq!(std::fs::read_to_string(top_backup).unwrap(), "top\n");
        assert_eq!(std::fs::read_to_string(nested_backup).unwrap(), "nested\n");
        assert_eq!(std::fs::read_to_string(top).unwrap(), "top-new\n");
        assert_eq!(std::fs::read_to_string(nested).unwrap(), "nested-new\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_or_file_mastermind_directory_fails_clearly() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), root.path().join(".mastermind")).unwrap();
        let error =
            ensure_repository_directory(root.path(), &root.path().join(".mastermind")).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("symlink"),
            "unexpected error: {error}"
        );
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(".mastermind");
        std::fs::write(&path, "not a directory\n").unwrap();
        let error = ensure_repository_directory(root.path(), &path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            error.to_string().contains("not a file"),
            "unexpected error: {error}"
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), "not a directory\n");
    }

    #[test]
    fn a_managed_block_only_rewrite_writes_no_backup() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("CLAUDE.md");
        std::fs::write(&path, "header\n<!-- begin -->old<!-- end -->\ntail\n").unwrap();

        let outcome = update_project_file(root.path(), &path, |current| {
            let text = std::str::from_utf8(current.unwrap()).unwrap();
            Ok(Some((text.replace("old", "new").to_string(), false)))
        })
        .unwrap();

        assert!(outcome.written);
        assert!(outcome.backup.is_none());
        assert!(listed_backups(root.path(), "CLAUDE.md").is_empty());
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "header\n<!-- begin -->new<!-- end -->\ntail\n"
        );
    }

    #[test]
    fn a_legacy_rewrite_keeps_oldest_and_latest_backups() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("AGENTS.md");
        std::fs::write(
            &path,
            "old unmarked section
",
        )
        .unwrap();

        let first = update_project_file(root.path(), &path, |_| {
            Ok(Some((
                "new managed block
"
                .into(),
                true,
            )))
        })
        .unwrap();
        let second = update_project_file(root.path(), &path, |_| {
            Ok(Some((
                "newer managed block
"
                .into(),
                true,
            )))
        })
        .unwrap();

        let oldest = root.path().join(".mastermind/AGENTS.md.mastermind-backup");
        let latest = root
            .path()
            .join(".mastermind/AGENTS.md.mastermind-backup.latest");
        assert!(first.written && second.written);
        assert_eq!(
            first.backup,
            Some(ScaffoldBackup {
                oldest: oldest.clone(),
                latest: None,
            })
        );
        assert_eq!(
            second.backup,
            Some(ScaffoldBackup {
                oldest: oldest.clone(),
                latest: Some(latest.clone()),
            })
        );
        assert_eq!(
            std::fs::read_to_string(&oldest).unwrap(),
            "old unmarked section
"
        );
        assert_eq!(
            std::fs::read_to_string(&latest).unwrap(),
            "new managed block
"
        );
        assert_eq!(
            listed_backups(root.path(), "AGENTS.md"),
            vec![oldest, latest]
        );
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            "newer managed block
"
        );
    }

    #[test]
    fn a_hand_edited_managed_block_is_backed_up_before_refresh() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("CLAUDE.md");
        let current = crate::templates::new_instructions_file();
        let edited = current.replace("Use the lightest mode", "Use my own mode");
        std::fs::write(&path, &edited).unwrap();

        let outcome = update_project_file(root.path(), &path, |current| {
            let text = std::str::from_utf8(current.unwrap()).unwrap();
            let backup = matches!(
                crate::templates::workflow_block_state(text).unwrap(),
                crate::templates::WorkflowBlock::Outdated
                    | crate::templates::WorkflowBlock::Missing { legacy: true }
            );
            Ok(crate::templates::with_workflow_block(text)
                .unwrap()
                .map(|contents| (contents, backup)))
        })
        .unwrap();

        assert!(outcome.written);
        let oldest = root.path().join(".mastermind/CLAUDE.md.mastermind-backup");
        assert_eq!(
            outcome.backup,
            Some(ScaffoldBackup {
                oldest: oldest.clone(),
                latest: None,
            })
        );
        assert!(std::fs::read_to_string(oldest)
            .unwrap()
            .contains("Use my own mode"));
        assert!(std::fs::read_to_string(path)
            .unwrap()
            .contains("Use the lightest mode"));
    }

    #[test]
    fn non_forced_project_writes_never_replace_existing_content() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("CLAUDE.md");
        std::fs::write(&path, "owned\n").unwrap();

        let outcome = write_project_file(root.path(), &path, "generated\n", false).unwrap();

        assert!(!outcome.written);
        assert!(outcome.backup.is_none());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "owned\n");
    }

    #[test]
    fn non_forced_project_writes_skip_oversized_existing_files_without_reading() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("CONTEXT.md");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(SCAFFOLD_FILE_LIMIT + 1).unwrap();
        drop(file);

        let outcome = write_project_file(root.path(), &path, "generated\n", false).unwrap();

        assert!(!outcome.written);
        assert!(outcome.backup.is_none());
        assert_eq!(
            std::fs::metadata(path).unwrap().len(),
            SCAFFOLD_FILE_LIMIT + 1
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_mastermind_directory_cannot_redirect_a_spec() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), root.path().join(".mastermind")).unwrap();

        assert!(create_numbered_spec(root.path(), "escaped", |_| "outside\n".into()).is_err());
        assert!(std::fs::read_dir(outside.path()).unwrap().next().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn task_discovery_rejects_a_symlinked_tasks_directory() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".mastermind")).unwrap();
        symlink(outside.path(), root.path().join(".mastermind/tasks")).unwrap();

        assert!(discover_canonical_task_specs(root.path()).is_err());
        assert!(discover_legacy_flat_specs(root.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn project_writes_do_not_follow_a_symlinked_target() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim.md");
        std::fs::write(&victim, "outside\n").unwrap();
        symlink(&victim, root.path().join("CONTEXT.md")).unwrap();

        assert!(write_project_file(
            root.path(),
            &root.path().join("CONTEXT.md"),
            "replacement\n",
            true,
        )
        .is_err());
        assert_eq!(std::fs::read_to_string(victim).unwrap(), "outside\n");
    }
}
