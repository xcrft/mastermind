//! Rebuild of a repository's own index after an extractor or concept
//! contract change.
//!
//! The rebuild never writes the live index while it indexes. It copies
//! `ROOT/.mastermind/mmcg.db` into `mmcg.db.rebuild` in the same folder,
//! re-indexes the copy and, only when that run is complete, copies it back
//! with one SQLite backup step. That step is one write transaction on the live
//! index, so a failed, interrupted or killed rebuild leaves the old index as
//! it was. A file rename is not used because the live index runs in WAL mode
//! and an old `-wal` file must never pair with a new database file.
//!
//! The copy back runs under the live index's writer lock, the lock every
//! index writer takes, so a write that lands while the copy is being indexed
//! either changes `data_version` before the check, which stops the copy back,
//! or waits for the copy back to finish. A raw SQL write that skips the writer
//! lock is only caught until the check.
//!
//! Locks are taken in one order: `mmcg.db.rebuild.lock`, then the copy's own
//! writer lock while it is indexed, released before the live writer lock.
//! The rebuild lock is a try-lock, so a writer that holds the live writer lock
//! never waits for a rebuild.

use crate::indexer::{IndexError, IndexLimits, Indexer};
use crate::store::{InterruptSource, Store, WorkBudget, WRITER_LOCK_SUFFIX};
use std::path::{Path, PathBuf};

const INDEX_NAME: &str = "mmcg.db";
const TEMP_NAME: &str = "mmcg.db.rebuild";
/// Held for the whole rebuild, so two rebuilds never share the temporary
/// database. The operating system drops the lock when the process dies. The
/// file stays: removing it would let a process that opened it before the
/// removal and one that creates it afresh both hold "the" lock.
const LOCK_NAME: &str = "mmcg.db.rebuild.lock";
/// The copy and its sidecars, including its writer lock. Only a rebuild
/// writes the copy, and only under [`LOCK_NAME`], so removing them while
/// holding that lock races with nothing.
const TEMP_SIDECARS: &[&str] = &["", "-wal", "-shm", "-journal", WRITER_LOCK_SUFFIX];

#[derive(Debug)]
pub enum RebuildError {
    /// Another process holds the index or runs a rebuild. Retrying later works.
    Busy,
    /// The rebuild did not fit the work budget.
    BudgetExceeded,
    /// The request that ran the rebuild was cancelled.
    Cancelled,
    /// The run finished, but some files failed to index.
    Incomplete {
        failed: u32,
    },
    /// The repository is larger than the run may index.
    LimitExceeded {
        dimension: &'static str,
        cap: u64,
    },
    /// Another writer wrote the live index while the copy was indexed, so the
    /// copy was not copied back. That writer may have made the index current.
    Changed,
    Failed(String),
}

impl std::fmt::Display for RebuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => f.write_str("another process is writing the index"),
            Self::BudgetExceeded => f.write_str("the rebuild did not fit the work budget"),
            Self::Cancelled => f.write_str("the rebuild was cancelled"),
            Self::Incomplete { failed } => write!(f, "{failed} files failed to index"),
            Self::LimitExceeded { dimension, cap } => write!(f, "{dimension} exceeds {cap}"),
            Self::Changed => f.write_str("the index changed while it was rebuilt"),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for RebuildError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rebuilt {
    pub files_indexed: u32,
    /// The extractor contract was outdated, not only the concept contract.
    pub extractor_contract: bool,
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

fn state_directory(root: &Path) -> Result<PathBuf, RebuildError> {
    let state = root.join(".mastermind");
    if !std::fs::symlink_metadata(&state).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(failed(
            "the .mastermind folder is missing or is not a plain directory",
        ));
    }
    Ok(state)
}

/// Rebuild `root/.mastermind/mmcg.db` under `budget`. `root` must be the
/// canonical repository root the index belongs to. `Ok(None)` means the copy
/// was already current, as when another process rebuilt it first, so nothing
/// was written.
pub fn rebuild_managed_index(
    root: &Path,
    budget: WorkBudget,
) -> Result<Option<Rebuilt>, RebuildError> {
    let state = state_directory(root)?;
    let mut live =
        Store::open_existing_without_migration(state.join(INDEX_NAME)).map_err(sqlite_error)?;
    rebuild_into(&mut live, root, budget, IndexLimits::MANUAL)
}

/// Rebuild `live`, the open `root/.mastermind/mmcg.db` of the canonical
/// repository root `root`, on a copy and copy the result back. The copy
/// shares the cancel and budget marker of `live`, so the caller reads why a
/// rebuild stopped from `live` as it would after an in-place index.
pub(crate) fn rebuild_into(
    live: &mut Store,
    root: &Path,
    budget: WorkBudget,
    limits: IndexLimits,
) -> Result<Option<Rebuilt>, RebuildError> {
    let state = state_directory(root)?;
    let _lock = lock(&state.join(LOCK_NAME))?;
    let temp = TempFiles(state.join(TEMP_NAME));
    temp.remove();
    let version = live.data_version().map_err(sqlite_error)?;
    let mut fresh = Store::open(&temp.0).map_err(sqlite_error)?;
    fresh.share_interrupt_source(live).map_err(sqlite_error)?;
    fresh.replace_from(live).map_err(sqlite_error)?;

    let expired = fresh.push_work_budget(budget);
    let indexed =
        (!expired).then(|| Indexer::new(root).index_all_with_limits(&mut fresh, false, limits));
    let interrupted = fresh.interrupt_source();
    fresh.pop_work_budget();
    // The deadline can stop a write that the indexer then reports as a plain
    // error or as a finished run, so the interrupt marker decides first.
    let stats = match indexed {
        _ if interrupted == Some(InterruptSource::Cancel) => return Err(RebuildError::Cancelled),
        _ if expired || interrupted == Some(InterruptSource::Budget) => {
            return Err(RebuildError::BudgetExceeded)
        }
        Some(Ok(stats)) if stats.complete() => stats,
        Some(Ok(stats)) => {
            return Err(RebuildError::Incomplete {
                failed: stats.files_failed - stats.files_unindexable,
            })
        }
        Some(Err(IndexError::Busy)) => return Err(RebuildError::Busy),
        Some(Err(IndexError::Cancelled)) => return Err(RebuildError::Cancelled),
        Some(Err(IndexError::DeadlineExceeded)) | None => return Err(RebuildError::BudgetExceeded),
        Some(Err(IndexError::LimitExceeded { dimension, cap })) => {
            return Err(RebuildError::LimitExceeded { dimension, cap })
        }
        Some(Err(error)) => return Err(failed(error)),
    };
    if !stats.extractor_contract_rebuilt && !stats.concept_contract_rebuilt {
        return Ok(None);
    }
    #[cfg(test)]
    take_hook(&BEFORE_WRITER_LOCK);
    copy_back(live, &fresh, version)?;
    Ok(Some(Rebuilt {
        files_indexed: stats.files_indexed,
        extractor_contract: stats.extractor_contract_rebuilt,
    }))
}

/// Replace `live` with `fresh` unless another writer changed `live` since
/// `version`. The writer lock is held from the check to the end of the copy,
/// so no index writer can slip in between and have its write replaced.
fn copy_back(live: &mut Store, fresh: &Store, version: u64) -> Result<(), RebuildError> {
    let _writer = live.lock_writer().map_err(sqlite_error)?;
    if live.data_version().map_err(sqlite_error)? != version {
        return Err(RebuildError::Changed);
    }
    #[cfg(test)]
    take_hook(&BEFORE_COPY_BACK);
    let copied = live.replace_from(fresh).map_err(sqlite_error);
    #[cfg(test)]
    take_hook(&AFTER_COPY_BACK);
    copied
}

#[cfg(test)]
type Hook = std::cell::Cell<Option<Box<dyn FnOnce()>>>;

#[cfg(test)]
fn take_hook(hook: &'static std::thread::LocalKey<Hook>) {
    if let Some(hook) = hook.with(Hook::take) {
        hook();
    }
}

#[cfg(test)]
pub(crate) fn set_hook(hook: &'static std::thread::LocalKey<Hook>, run: impl FnOnce() + 'static) {
    hook.with(|slot| slot.set(Some(Box::new(run))));
}

#[cfg(test)]
thread_local! {
    /// Runs once the copy is indexed, before the live writer lock.
    pub(crate) static BEFORE_WRITER_LOCK: Hook = const { std::cell::Cell::new(None) };
    /// Runs after the version check, inside the window a lost update needs.
    pub(crate) static BEFORE_COPY_BACK: Hook = const { std::cell::Cell::new(None) };
    /// Runs as soon as the backup step returns.
    pub(crate) static AFTER_COPY_BACK: Hook = const { std::cell::Cell::new(None) };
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
        let copy_writer_lock = format!(".mastermind/{TEMP_NAME}{WRITER_LOCK_SUFFIX}");
        assert!(!root.join(copy_writer_lock).exists());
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
        assert!(
            matches!(error, RebuildError::Incomplete { failed: 1 }),
            "{error}"
        );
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

    fn indexed_commit(root: &Path) -> Option<String> {
        Store::open_read_only(root.join(".mastermind/mmcg.db"))
            .unwrap()
            .meta_value("indexed_commit")
            .unwrap()
    }

    #[test]
    fn a_write_after_the_version_check_waits_for_the_copy_back_and_is_kept() {
        use std::sync::mpsc;
        let (_directory, root) = outdated_repository();
        let index = root.join(".mastermind/mmcg.db");
        let writer = std::rc::Rc::new(std::cell::Cell::new(None));
        let hook_writer = std::rc::Rc::clone(&writer);
        BEFORE_COPY_BACK.with(|hook| {
            hook.set(Some(Box::new(move || {
                let (written, was_written) = mpsc::channel();
                hook_writer.set(Some(std::thread::spawn(move || {
                    // An index writer: it takes the writer lock, then writes.
                    let store = Store::open_existing_without_migration(&index).unwrap();
                    let _lock = store.lock_writer().unwrap();
                    store
                        .set_meta("indexed_commit", "written-meanwhile")
                        .unwrap();
                    let _ = written.send(());
                })));
                // Without the lock the write lands well inside this wait and the
                // copy back then replaces it.
                let _ = was_written.recv_timeout(std::time::Duration::from_secs(1));
            })));
        });

        let rebuilt = rebuild_managed_index(&root, WorkBudget::UNLIMITED).unwrap();

        writer.take().unwrap().join().unwrap();
        assert!(rebuilt.is_some());
        assert_eq!(indexed_commit(&root).as_deref(), Some("written-meanwhile"));
        let store = Store::open_read_only(root.join(".mastermind/mmcg.db")).unwrap();
        assert!(store.extractor_contract_current().unwrap());
    }

    #[test]
    fn a_full_disk_during_the_copy_back_leaves_the_old_index() {
        let (_directory, root) = outdated_repository();
        // Enough new rows that the rebuilt copy outgrows the live file.
        for n in 0..200 {
            std::fs::write(
                root.join(format!("grow_{n}.py")),
                format!("def grow_{n}(value):\n    return value + {n}\n"),
            )
            .unwrap();
        }
        let before = snapshot(&root);
        let mut live =
            Store::open_existing_without_migration(root.join(".mastermind/mmcg.db")).unwrap();
        live.cap_file_size_at_current().unwrap();

        let error =
            rebuild_into(&mut live, &root, WorkBudget::UNLIMITED, IndexLimits::MANUAL).unwrap_err();

        drop(live);
        assert!(
            matches!(&error, RebuildError::Failed(reason) if reason.contains("full")),
            "{error}"
        );
        assert_eq!(snapshot(&root), before);
        let connection = rusqlite::Connection::open(root.join(".mastermind/mmcg.db")).unwrap();
        let integrity: String = connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        no_temp_files(&root);
    }

    #[test]
    fn a_rebuild_overtaken_by_an_in_place_index_is_not_copied_back() {
        let (_directory, root) = outdated_repository();
        let index = root.join(".mastermind/mmcg.db");
        let other_root = root.clone();
        set_hook(&BEFORE_WRITER_LOCK, move || {
            let mut other = Store::open_existing(&index).unwrap();
            Indexer::new(&other_root)
                .index_all(&mut other, false)
                .unwrap();
        });

        let error = rebuild_managed_index(&root, WorkBudget::UNLIMITED).unwrap_err();

        assert!(matches!(error, RebuildError::Changed), "{error}");
        let store = Store::open_read_only(root.join(".mastermind/mmcg.db")).unwrap();
        assert!(store.extractor_contract_current().unwrap());
        no_temp_files(&root);
    }

    #[test]
    fn a_cancel_during_the_copy_back_leaves_the_old_or_the_new_index_whole() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let (_directory, root) = outdated_repository();
        for n in 0..200 {
            std::fs::write(
                root.join(format!("grow_{n}.py")),
                format!("def grow_{n}(value):\n    return value + {n}\n"),
            )
            .unwrap();
        }
        let before = snapshot(&root);
        let mut live =
            Store::open_existing_without_migration(root.join(".mastermind/mmcg.db")).unwrap();
        let cancel = live.cancel_handle();
        let stop = Arc::new(AtomicBool::new(false));
        let canceller = std::rc::Rc::new(std::cell::Cell::new(None));
        let (thread_stop, slot) = (Arc::clone(&stop), std::rc::Rc::clone(&canceller));
        set_hook(&BEFORE_COPY_BACK, move || {
            let (started, has_started) = std::sync::mpsc::channel();
            slot.set(Some(std::thread::spawn(move || {
                // The cancel of an MCP client, sent over and over until the
                // backup step returns, so one lands while it copies pages.
                cancel.cancel();
                started.send(()).unwrap();
                while !thread_stop.load(Ordering::SeqCst) {
                    cancel.cancel();
                }
            })));
            has_started.recv().unwrap();
        });
        let after_stop = Arc::clone(&stop);
        set_hook(&AFTER_COPY_BACK, move || {
            after_stop.store(true, Ordering::SeqCst)
        });

        let result = rebuild_into(&mut live, &root, WorkBudget::UNLIMITED, IndexLimits::MANUAL);

        stop.store(true, Ordering::SeqCst);
        canceller.take().unwrap().join().unwrap();
        drop(live);
        let connection = rusqlite::Connection::open(root.join(".mastermind/mmcg.db")).unwrap();
        let integrity: String = connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        let store = Store::open_read_only(root.join(".mastermind/mmcg.db")).unwrap();
        match result {
            // SQLite does not check for an interrupt inside a backup step, so
            // the copy finishes and the request reports the cancel after it.
            Ok(Some(_)) => {
                assert!(store.extractor_contract_current().unwrap());
                assert_eq!(store.file_count().unwrap(), 202);
            }
            Err(error) => {
                assert_eq!(snapshot(&root), before, "{error}");
            }
            Ok(None) => panic!("the copy was outdated"),
        }
        no_temp_files(&root);
    }
}
