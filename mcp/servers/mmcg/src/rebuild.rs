//! Rebuild of a repository's own index after an extractor contract change.
//!
//! The rebuild never writes the live index while it indexes. It copies
//! `ROOT/.mastermind/mmcg.db` into `mmcg.db.rebuild` in the same folder,
//! re-indexes the copy and, only when that run is complete, copies it back
//! with one SQLite backup step. That step is one write transaction on the live
//! index, so a failed, interrupted or killed rebuild leaves the old index as
//! it was. A file rename is not used because the live index runs in WAL mode
//! and an old `-wal` file must never pair with a new database file.

use crate::indexer::{IndexError, Indexer};
use crate::store::{InterruptSource, Store, WorkBudget};
use std::path::{Path, PathBuf};

const INDEX_NAME: &str = "mmcg.db";
const TEMP_NAME: &str = "mmcg.db.rebuild";
/// Held for the whole rebuild, so two rebuilds never share the temporary
/// database. The operating system drops the lock when the process dies.
const LOCK_NAME: &str = "mmcg.db.rebuild.lock";
const TEMP_SIDECARS: &[&str] = &["", "-wal", "-shm", "-journal"];

#[derive(Debug)]
pub enum RebuildError {
    /// Another process holds the index or runs a rebuild. Retrying later works.
    Busy,
    /// The rebuild did not fit the work budget.
    BudgetExceeded,
    Failed(String),
}

impl std::fmt::Display for RebuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => f.write_str("another process is writing the index"),
            Self::BudgetExceeded => f.write_str("the rebuild did not fit the work budget"),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for RebuildError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rebuilt {
    pub files_indexed: u32,
}

/// Removes the temporary database and its sidecars, after a success, an
/// error or a panic. A killed run leaves them, and the next rebuild removes
/// them while it holds the lock.
struct TempFiles(PathBuf);

impl TempFiles {
    fn remove(&self) {
        for suffix in TEMP_SIDECARS {
            let mut path = self.0.clone().into_os_string();
            path.push(suffix);
            let path = PathBuf::from(path);
            // `remove_file` unlinks a symlink itself, never its target.
            if std::fs::symlink_metadata(&path).is_ok() {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

impl Drop for TempFiles {
    fn drop(&mut self) {
        self.remove();
    }
}

fn failed(error: impl std::fmt::Display) -> RebuildError {
    RebuildError::Failed(error.to_string())
}

fn sqlite_error(error: rusqlite::Error) -> RebuildError {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            RebuildError::Busy
        }
        _ => failed(error),
    }
}

fn lock(path: &Path) -> Result<std::fs::File, RebuildError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(failed)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(RebuildError::Busy),
        Err(std::fs::TryLockError::Error(error)) => Err(failed(error)),
    }
}

/// Rebuild `root/.mastermind/mmcg.db` under `budget`. `root` must be the
/// canonical repository root the index belongs to. `Ok(None)` means the copy
/// was already current, as when another process rebuilt it first, so nothing
/// was written.
pub fn rebuild_managed_index(
    root: &Path,
    budget: WorkBudget,
) -> Result<Option<Rebuilt>, RebuildError> {
    let state = root.join(".mastermind");
    if !std::fs::symlink_metadata(&state).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(failed(
            "the .mastermind folder is missing or is not a plain directory",
        ));
    }
    let _lock = lock(&state.join(LOCK_NAME))?;
    let temp = TempFiles(state.join(TEMP_NAME));
    temp.remove();
    let mut current =
        Store::open_existing_without_migration(state.join(INDEX_NAME)).map_err(sqlite_error)?;
    let version = current.data_version().map_err(sqlite_error)?;
    let mut fresh = Store::open(&temp.0).map_err(sqlite_error)?;
    fresh.replace_from(&current).map_err(sqlite_error)?;

    let expired = fresh.push_work_budget(budget);
    let indexed = (!expired).then(|| Indexer::new(root).index_all(&mut fresh, false));
    let out_of_budget =
        expired || matches!(fresh.take_interrupt_source(), Some(InterruptSource::Budget));
    fresh.pop_work_budget();
    // The deadline can stop a write that the indexer then reports as a plain
    // error or as a finished run, so the budget marker decides first.
    let stats = match indexed {
        _ if out_of_budget => return Err(RebuildError::BudgetExceeded),
        Some(Ok(stats)) if stats.complete() => stats,
        Some(Ok(stats)) => {
            return Err(failed(format!(
                "{} files failed to index",
                stats.files_failed - stats.files_unindexable
            )))
        }
        Some(Err(IndexError::Busy)) => return Err(RebuildError::Busy),
        Some(Err(IndexError::DeadlineExceeded | IndexError::Cancelled)) => {
            return Err(RebuildError::BudgetExceeded)
        }
        Some(Err(error)) => return Err(failed(error)),
        None => return Err(RebuildError::BudgetExceeded),
    };
    if !stats.extractor_contract_rebuilt {
        return Ok(None);
    }
    if current.data_version().map_err(sqlite_error)? != version {
        return Err(failed("the index changed while it was rebuilt"));
    }
    current.replace_from(&fresh).map_err(sqlite_error)?;
    Ok(Some(Rebuilt {
        files_indexed: stats.files_indexed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::indexer::EXTRACTOR_CONTRACT_META_KEY;

    fn git(root: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .current_dir(root)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// A committed repository whose own index was built by an older
    /// extractor, with every file indexed and a recorded commit.
    fn outdated_repository() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::write(root.join("a.py"), "def alpha():\n    return 1\n").unwrap();
        std::fs::write(root.join("b.py"), "def beta():\n    return 2\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "start"]);
        let mut store = Store::open(root.join(".mastermind/mmcg.db")).unwrap();
        Indexer::new(&root).index_all(&mut store, false).unwrap();
        store
            .set_meta(EXTRACTOR_CONTRACT_META_KEY, "mmcg-extractors-v1")
            .unwrap();
        assert!(store.meta_value("indexed_commit").unwrap().is_some());
        (directory, root)
    }

    /// Everything a reader of the index sees: meta, files and symbols.
    fn snapshot(root: &Path) -> Vec<String> {
        let connection = rusqlite::Connection::open(root.join(".mastermind/mmcg.db")).unwrap();
        let mut rows = Vec::new();
        for sql in [
            "SELECT key || '=' || value FROM meta ORDER BY key",
            "SELECT path FROM files ORDER BY path",
            "SELECT name || ' ' || kind || ' ' || file_path FROM symbols ORDER BY 1",
        ] {
            let mut statement = connection.prepare(sql).unwrap();
            rows.extend(
                statement
                    .query_map([], |row| row.get::<_, String>(0))
                    .unwrap()
                    .map(Result::unwrap),
            );
        }
        rows
    }

    fn no_temp_files(root: &Path) {
        for suffix in TEMP_SIDECARS {
            let path = root.join(format!(".mastermind/{TEMP_NAME}{suffix}"));
            assert!(std::fs::symlink_metadata(&path).is_err(), "{path:?}");
        }
    }

    #[test]
    fn a_complete_rebuild_replaces_the_index_and_removes_the_copy() {
        let (_directory, root) = outdated_repository();

        let rebuilt = rebuild_managed_index(&root, WorkBudget::UNLIMITED).unwrap();

        assert_eq!(rebuilt.map(|rebuilt| rebuilt.files_indexed), Some(2));
        let store = Store::open_read_only(root.join(".mastermind/mmcg.db")).unwrap();
        assert!(store.extractor_contract_current().unwrap());
        assert!(store.meta_value("indexed_commit").unwrap().is_some());
        no_temp_files(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_rebuild_that_fails_after_it_started_writing_leaves_the_old_index() {
        use std::os::unix::fs::PermissionsExt;
        let (_directory, root) = outdated_repository();
        // A new file makes the run write rows before it reaches the file it
        // cannot read.
        std::fs::write(root.join("a.py"), "def alpha_two():\n    return 3\n").unwrap();
        let unreadable = root.join("b.py");
        std::fs::write(&unreadable, "def beta_two():\n    return 4\n").unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&unreadable).is_ok() {
            // Running as root, so no file is unreadable.
            return;
        }
        let before = snapshot(&root);

        let error = rebuild_managed_index(&root, WorkBudget::UNLIMITED).unwrap_err();

        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(error, RebuildError::Failed(_)), "{error}");
        assert_eq!(snapshot(&root), before);
        no_temp_files(&root);
    }

    #[test]
    fn a_copy_left_by_a_killed_rebuild_is_replaced() {
        let (directory, root) = outdated_repository();
        #[cfg(not(unix))]
        let _ = &directory;
        let state = root.join(".mastermind");
        std::fs::write(state.join(TEMP_NAME), b"half written").unwrap();
        std::fs::write(state.join(format!("{TEMP_NAME}-wal")), b"stale wal").unwrap();
        #[cfg(unix)]
        let target = {
            let target = directory.path().join("outside");
            std::fs::write(&target, b"keep").unwrap();
            std::os::unix::fs::symlink(&target, state.join(format!("{TEMP_NAME}-shm"))).unwrap();
            target
        };

        let rebuilt = rebuild_managed_index(&root, WorkBudget::UNLIMITED).unwrap();

        assert!(rebuilt.is_some());
        no_temp_files(&root);
        #[cfg(unix)]
        assert_eq!(std::fs::read(target).unwrap(), b"keep");
    }

    #[test]
    fn a_running_rebuild_makes_another_one_busy() {
        let (_directory, root) = outdated_repository();
        let _held = lock(&root.join(".mastermind").join(LOCK_NAME)).unwrap();
        let before = snapshot(&root);

        let error = rebuild_managed_index(&root, WorkBudget::UNLIMITED).unwrap_err();

        assert!(matches!(error, RebuildError::Busy), "{error}");
        assert_eq!(snapshot(&root), before);
    }

    #[test]
    fn an_already_current_copy_writes_nothing() {
        let (_directory, root) = outdated_repository();
        rebuild_managed_index(&root, WorkBudget::UNLIMITED).unwrap();
        let before = snapshot(&root);

        assert_eq!(
            rebuild_managed_index(&root, WorkBudget::UNLIMITED).unwrap(),
            None
        );

        assert_eq!(snapshot(&root), before);
        no_temp_files(&root);
    }
}
