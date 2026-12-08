//! Durable admission markers, independent of the SQLite writer lock.
//!
//! A marker contains no event text and deliberately survives errors and Drop.
//! Only a committed delivery or an explicit generation recovery removes it.

use crate::bounded_fs::{self, BoundedReadError, ReadControl, RootCapability, StableFileIdentity};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::error::Error;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
// One failing grant must not stop capture for other clients and projects, so
// the admission limit counts only the grant's own markers.
const MAX_PROJECT_FILES: usize = 1024;
const MAX_DIRECTORY_FILES: usize = 4096;
// Concurrent admissions can cross MAX_DIRECTORY_FILES after their individual
// pre-scans. Reads then fail closed; explicit recovery has a separate bounded
// repair cap.
const MAX_RECOVERY_FILES: usize = 8192;
const SUFFIX: &str = ".pending";

pub(super) struct Fence {
    root: RootCapability,
    path: PathBuf,
    identity: StableFileIdentity,
}

fn directory() -> Result<PathBuf> {
    Ok(std::env::home_dir()
        .ok_or("could not resolve capture fence home")?
        .join(".mastermind/.persona-capture"))
}

fn prefix(client: &str, project: &Path) -> Result<String> {
    let project = project.canonicalize()?;
    if !project.is_dir() {
        return Err("capture fence project must be a directory".into());
    }
    grant_prefix(
        client,
        project
            .to_str()
            .ok_or("capture fence project is not UTF-8")?,
    )
}

/// The marker prefix of a grant whose canonical project root was stored
/// earlier. The project directory itself may no longer exist.
pub(super) fn grant_prefix(client: &str, project_root: &str) -> Result<String> {
    if !matches!(client, "claude" | "codex") {
        return Err("capture fence client must be claude or codex".into());
    }
    let mut digest = Sha256::new();
    digest.update(b"mastermind-persona-capture-grant-v1\0");
    digest.update(project_root.as_bytes());
    Ok(format!(
        "{client}-{}-",
        crate::hex::encode(&digest.finalize())
    ))
}

pub(super) fn begin(client: &str, root: &Path) -> Result<Fence> {
    begin_at(&directory()?, &prefix(client, root)?)
}

pub(super) fn pending(client: &str, root: &Path) -> Result<bool> {
    pending_at(&directory()?, &prefix(client, root)?)
}

/// This grant's markers, for status. Each one is a delivery that is still
/// running or one that never reached the journal.
pub(super) fn summary(client: &str, root: &Path) -> Result<Summary> {
    let prefix = prefix(client, root)?;
    Ok(markers_at(&directory()?)?
        .map(|(_, markers)| {
            Summary::of(
                markers
                    .iter()
                    .filter(|marker| marker.name.starts_with(&prefix)),
            )
        })
        .unwrap_or_default())
}

/// Every marker in the shared directory, grouped by grant prefix.
pub(super) fn directory_summary() -> Result<BTreeMap<String, Summary>> {
    let mut result = BTreeMap::<String, Summary>::new();
    for marker in markers_at(&directory()?)?.map_or_else(Vec::new, |(_, markers)| markers) {
        // A valid name is the prefix, a 32-digit nonce and the suffix.
        let prefix = &marker.name[..marker.name.len() - SUFFIX.len() - 32];
        result.entry(prefix.to_owned()).or_default().add(&marker);
    }
    Ok(result)
}

/// Lists and validates the directory. Nothing is removed before `remove`, so
/// the caller can decide inside its own transaction.
pub(super) fn recovery(client: &str, project_root: &str) -> Result<Option<Recovery>> {
    recovery_at(&directory()?, &grant_prefix(client, project_root)?)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Summary {
    pub count: usize,
    pub oldest_modified_millis: Option<i64>,
}

impl Summary {
    fn of<'a>(markers: impl Iterator<Item = &'a Marker>) -> Self {
        let mut summary = Self::default();
        for marker in markers {
            summary.add(marker);
        }
        summary
    }

    fn add(&mut self, marker: &Marker) {
        self.count += 1;
        self.oldest_modified_millis = Some(
            self.oldest_modified_millis
                .map_or(marker.modified_millis, |oldest| {
                    oldest.min(marker.modified_millis)
                }),
        );
    }
}

pub(super) struct Recovery {
    root: RootCapability,
    markers: Vec<Marker>,
}

impl Recovery {
    pub(super) fn remove(self) -> Result<()> {
        for marker in self.markers {
            match bounded_fs::remove_regular_file_expected_with_capability(
                &self.root,
                &marker.path,
                marker.identity,
            ) {
                // The delivery that owns it can still finish and clear it.
                Err(BoundedReadError::Io(error))
                    if error.kind() == std::io::ErrorKind::NotFound => {}
                result => result?,
            }
        }
        Ok(())
    }
}

struct Marker {
    name: String,
    path: PathBuf,
    identity: StableFileIdentity,
    modified_millis: i64,
}

impl Fence {
    pub(super) fn current(&self) -> Result<bool> {
        match bounded_fs::read_regular_file_expected(
            &self.root,
            &self.path,
            0,
            0,
            ReadControl::default(),
            Some(self.identity),
        ) {
            Ok(_) => Ok(true),
            Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(false)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn clear(self) -> Result<()> {
        bounded_fs::remove_regular_file_expected_with_capability(
            &self.root,
            &self.path,
            self.identity,
        )?;
        Ok(())
    }
}

fn existing(directory: &Path) -> Result<Option<RootCapability>> {
    match RootCapability::open(directory) {
        Ok(root) => Ok(Some(root)),
        Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

fn valid_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(SUFFIX) else {
        return false;
    };
    let mut parts = stem.split('-');
    matches!(parts.next(), Some("claude" | "codex"))
        && parts.next().is_some_and(|part| lower_hex(part, 64))
        && parts.next().is_some_and(|part| lower_hex(part, 32))
        && parts.next().is_none()
}

fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn foreign_entry(root: &RootCapability, name: &std::ffi::OsStr) -> Box<dyn Error> {
    format!(
        "unexpected entry {:?} in the capture fence directory {}; move it out of that directory, then retry",
        name.to_string_lossy(),
        root.canonical_root().display()
    )
    .into()
}

// Other deliveries create and clear their markers during this read. A changed
// listing is read again. Constant churn still fails closed after the bounded
// attempts.
fn list(root: &RootCapability, limit: usize) -> Result<Vec<std::ffi::OsString>> {
    let mut attempts = 0;
    loop {
        match bounded_fs::read_directory_names_with_capability(
            root,
            root.canonical_root(),
            limit,
            ReadControl::default(),
        ) {
            Err(BoundedReadError::SnapshotChanged) if attempts < 8 => attempts += 1,
            result => return Ok(result?),
        }
    }
}

// Validate the complete bounded directory before treating it as absence or
// starting recovery. Foreign, oversized or special files are never ignored.
// A marker that a finished delivery cleared after the listing is absent.
fn markers_at(directory: &Path) -> Result<Option<(RootCapability, Vec<Marker>)>> {
    markers_up_to(directory, MAX_DIRECTORY_FILES)
}

fn markers_up_to(directory: &Path, limit: usize) -> Result<Option<(RootCapability, Vec<Marker>)>> {
    let Some(root) = existing(directory)? else {
        return Ok(None);
    };
    let names = list(&root, limit)?;
    let markers = marker_entries(&root, names, true)?;
    Ok(Some((root, markers)))
}

fn marker_entries(
    root: &RootCapability,
    names: Vec<std::ffi::OsString>,
    allow_disappeared: bool,
) -> Result<Vec<Marker>> {
    let mut result = Vec::with_capacity(names.len());
    for name in names {
        let Some(name) = name.to_str().filter(|name| valid_name(name)) else {
            return Err(foreign_entry(root, &name));
        };
        let path = root.canonical_root().join(name);
        let file = match bounded_fs::read_regular_file_with_capability(
            root,
            &path,
            0,
            0,
            ReadControl::default(),
        ) {
            Ok(file) => file,
            Err(BoundedReadError::Io(error))
                if allow_disappeared && error.kind() == std::io::ErrorKind::NotFound =>
            {
                continue;
            }
            Err(BoundedReadError::SnapshotChanged) if allow_disappeared => {
                // A different delivery can finish after this entry was listed
                // or opened. A replacement is not the same as its absence.
                root.verify()?;
                if bounded_fs::inspect_absent_path_after_removal(root, &path)?.is_some() {
                    continue;
                }
                return Err(BoundedReadError::SnapshotChanged.into());
            }
            Err(BoundedReadError::Io(error))
                if allow_disappeared && bounded_fs::is_delete_pending_error(&error) =>
            {
                if bounded_fs::inspect_absent_path_after_removal(root, &path)?.is_some() {
                    continue;
                }
                return Err(BoundedReadError::Io(error).into());
            }
            Err(error) => return Err(error.into()),
        };
        result.push(Marker {
            name: name.to_owned(),
            path,
            identity: file.identity,
            modified_millis: file.modified_millis,
        });
    }
    Ok(result)
}

fn check_admission(root: &RootCapability, path: &Path, identity: StableFileIdentity) -> Result<()> {
    match bounded_fs::read_directory_names_with_capability(
        root,
        root.canonical_root(),
        MAX_DIRECTORY_FILES,
        ReadControl::default(),
    ) {
        Ok(names) => {
            marker_entries(root, names, true)?;
        }
        // Other valid captures may create/clear their entries while this one
        // is being admitted. The marker is already durable, so this benign
        // directory race must not drop the event or abandon its live fence.
        Err(BoundedReadError::SnapshotChanged) => root.verify()?,
        Err(error) => return Err(error.into()),
    }
    bounded_fs::read_regular_file_expected(
        root,
        path,
        0,
        0,
        ReadControl::default(),
        Some(identity),
    )?;
    Ok(())
}

fn begin_at(directory: &Path, prefix: &str) -> Result<Fence> {
    // This path is used only to prepare the directory, never written.
    let (root, _) = bounded_fs::prepare_file_target(&directory.join(".capture"))?;
    root.set_root_directory_mode(0o700)?;
    match bounded_fs::read_directory_names_with_capability(
        &root,
        root.canonical_root(),
        MAX_DIRECTORY_FILES,
        ReadControl::default(),
    ) {
        Ok(names) => {
            // A foreign entry would fail admission after the marker exists,
            // and every later delivery would leave one more marker behind.
            if let Some(name) = names
                .iter()
                .find(|name| !name.to_str().is_some_and(valid_name))
            {
                return Err(foreign_entry(&root, name));
            }
            if names.len() >= MAX_DIRECTORY_FILES {
                return Err(
                    "capture fence directory is full; other projects hold the markers, recover each of them with miner hooks recover"
                        .into(),
                );
            }
            if names
                .iter()
                .filter(|name| name.to_str().is_some_and(|name| name.starts_with(prefix)))
                .count()
                >= MAX_PROJECT_FILES
            {
                return Err(
                    "capture fence limit reached; inspect miner hooks status, then run miner hooks recover"
                        .into(),
                );
            }
        }
        Err(BoundedReadError::SnapshotChanged) => {}
        Err(error) => return Err(error.into()),
    }
    for _ in 0..8 {
        let mut nonce = [0_u8; 16];
        getrandom::fill(&mut nonce).map_err(|error| {
            std::io::Error::other(format!("capture fence nonce unavailable: {error}"))
        })?;
        let path = root
            .canonical_root()
            .join(format!("{prefix}{}{SUFFIX}", crate::hex::encode(&nonce)));
        match bounded_fs::create_regular_file_with_capability(&root, &path, true) {
            Ok((file, identity)) => {
                // Empty is the complete marker payload. It is already visible
                // as pending if the process fails before either fsync finishes.
                file.sync_all()?;
                drop(file);
                root.sync()?;
                // Also persist freshly created .persona-capture/.mastermind
                // directory entries. Existing ancestors are not modified.
                for parent in root.canonical_root().ancestors().skip(1).take(2) {
                    RootCapability::open(parent)?.sync()?;
                }
                // Overcapacity and invalid entries retain the marker on error;
                // ordinary concurrent completions do not drop this delivery.
                check_admission(&root, &path, identity)?;
                return Ok(Fence {
                    root,
                    path,
                    identity,
                });
            }
            Err(BoundedReadError::Io(error))
                if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    Err("could not allocate a unique capture fence".into())
}

fn pending_at(directory: &Path, prefix: &str) -> Result<bool> {
    Ok(markers_at(directory)?
        .is_some_and(|(_, markers)| markers.iter().any(|marker| marker.name.starts_with(prefix))))
}

fn recovery_at(directory: &Path, prefix: &str) -> Result<Option<Recovery>> {
    Ok(
        markers_up_to(directory, MAX_RECOVERY_FILES)?.map(|(root, markers)| Recovery {
            root,
            markers: markers
                .into_iter()
                .filter(|marker| marker.name.starts_with(prefix))
                .collect(),
        }),
    )
}

#[cfg(test)]
fn recover_at(directory: &Path, prefix: &str) -> Result<()> {
    recovery_at(directory, prefix)?.map_or(Ok(()), Recovery::remove)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _temp: tempfile::TempDir,
        directory: PathBuf,
        project: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let project = temp.path().join("project");
            std::fs::create_dir(&project).unwrap();
            Self {
                directory: temp.path().join(".mastermind/.persona-capture"),
                project,
                _temp: temp,
            }
        }
        fn key(&self, client: &str) -> String {
            prefix(client, &self.project).unwrap()
        }
    }

    #[test]
    fn reads_do_not_create_state_and_drop_preserves_a_pending_delivery() {
        let f = Fixture::new();
        let key = f.key("codex");
        assert!(!pending_at(&f.directory, &key).unwrap());
        recover_at(&f.directory, &key).unwrap();
        assert!(!f.directory.exists());
        let fence = begin_at(&f.directory, &key).unwrap();
        assert!(fence.current().unwrap());
        assert!(pending_at(&f.directory, &key).unwrap());
        assert_eq!(std::fs::read(&fence.path).unwrap(), b"");
        drop(fence);
        assert!(pending_at(&f.directory, &key).unwrap());
        recover_at(&f.directory, &key).unwrap();
        assert!(!pending_at(&f.directory, &key).unwrap());
    }

    #[test]
    fn independent_deliveries_clear_only_their_own_marker() {
        let f = Fixture::new();
        let key = f.key("codex");
        let first = begin_at(&f.directory, &key).unwrap();
        let second = begin_at(&f.directory, &key).unwrap();
        assert_ne!(first.path, second.path);
        first.clear().unwrap();
        assert!(second.current().unwrap());
        assert!(pending_at(&f.directory, &key).unwrap());
        second.clear().unwrap();
        assert!(!pending_at(&f.directory, &key).unwrap());
    }

    #[test]
    fn other_projects_finishing_deliveries_do_not_make_a_project_pending() {
        let f = Fixture::new();
        let key = f.key("codex");
        let other = f.key("claude");
        begin_at(&f.directory, &other).unwrap().clear().unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker = {
            let (directory, done) = (f.directory.clone(), done.clone());
            std::thread::spawn(move || {
                for _ in 0..300 {
                    begin_at(&directory, &other).unwrap().clear().unwrap();
                }
                done.store(true, std::sync::atomic::Ordering::Release);
            })
        };
        let mut reads = 0;
        while !done.load(std::sync::atomic::Ordering::Acquire) {
            assert!(!pending_at(&f.directory, &key).unwrap(), "read {reads}");
            reads += 1;
        }
        worker.join().unwrap();
    }

    #[test]
    fn recovery_tolerates_other_projects_finishing_their_deliveries() {
        let f = Fixture::new();
        let key = f.key("codex");
        let other = f.key("claude");
        begin_at(&f.directory, &other).unwrap().clear().unwrap();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker = {
            let (directory, done) = (f.directory.clone(), done.clone());
            std::thread::spawn(move || {
                for _ in 0..300 {
                    begin_at(&directory, &other).unwrap().clear().unwrap();
                }
                done.store(true, std::sync::atomic::Ordering::Release);
            })
        };
        let mut attempts = 0;
        while !done.load(std::sync::atomic::Ordering::Acquire) {
            begin_at(&f.directory, &key).unwrap();
            let result = recover_at(&f.directory, &key);
            assert!(result.is_ok(), "attempt {attempts}: {result:?}");
            attempts += 1;
        }
        worker.join().unwrap();
        assert!(!pending_at(&f.directory, &key).unwrap());
    }

    #[test]
    fn a_foreign_entry_is_named_and_refused_before_a_marker_is_created() {
        let f = Fixture::new();
        let key = f.key("codex");
        begin_at(&f.directory, &key).unwrap().clear().unwrap();
        std::fs::write(f.directory.join(".DS_Store"), b"finder").unwrap();
        for _ in 0..3 {
            let refused = begin_at(&f.directory, &key).err().unwrap().to_string();
            assert!(refused.contains("\".DS_Store\""), "{refused}");
        }
        assert_eq!(std::fs::read_dir(&f.directory).unwrap().count(), 1);
        for refused in [
            pending_at(&f.directory, &key).err(),
            recover_at(&f.directory, &key).err(),
        ] {
            let refused = refused.unwrap().to_string();
            assert!(refused.contains("\".DS_Store\""), "{refused}");
        }
    }

    #[test]
    fn summaries_count_markers_per_grant() {
        let f = Fixture::new();
        let key = f.key("codex");
        let other = f.key("claude");
        let _first = begin_at(&f.directory, &key).unwrap();
        let _second = begin_at(&f.directory, &key).unwrap();
        let _third = begin_at(&f.directory, &other).unwrap();
        let (_, markers) = markers_at(&f.directory).unwrap().unwrap();
        let own = Summary::of(
            markers
                .iter()
                .filter(|marker| marker.name.starts_with(&key)),
        );
        assert_eq!(own.count, 2);
        let oldest = markers
            .iter()
            .filter(|marker| marker.name.starts_with(&key))
            .map(|marker| marker.modified_millis)
            .min();
        assert_eq!(own.oldest_modified_millis, oldest);
        assert_eq!(
            grant_prefix("codex", f.project.canonicalize().unwrap().to_str().unwrap()).unwrap(),
            key
        );
    }

    #[test]
    fn recovery_revokes_old_handles_and_preserves_other_grants() {
        let f = Fixture::new();
        let key = f.key("codex");
        let old = begin_at(&f.directory, &key).unwrap();
        let other_client = begin_at(&f.directory, &f.key("claude")).unwrap();
        let other_project = f._temp.path().join("other-project");
        std::fs::create_dir(&other_project).unwrap();
        let other_key = prefix("codex", &other_project).unwrap();
        let other = begin_at(&f.directory, &other_key).unwrap();
        recover_at(&f.directory, &key).unwrap();
        assert!(!old.current().unwrap());
        assert!(old.clear().is_err());
        assert!(other.current().unwrap());
        assert!(other_client.current().unwrap());
        let fresh = begin_at(&f.directory, &key).unwrap();
        assert!(fresh.current().unwrap());
        fresh.clear().unwrap();
        other.clear().unwrap();
        other_client.clear().unwrap();
    }

    #[test]
    fn a_project_at_its_limit_does_not_block_other_projects() {
        let f = Fixture::new();
        let key = f.key("codex");
        let other = f.key("claude");
        let first = begin_at(&f.directory, &key).unwrap();
        for index in 1..MAX_PROJECT_FILES {
            std::fs::write(f.directory.join(format!("{key}{index:032x}{SUFFIX}")), b"").unwrap();
        }
        let refused = begin_at(&f.directory, &key).err().unwrap().to_string();
        assert!(refused.contains("miner hooks recover"), "{refused}");
        assert!(pending_at(&f.directory, &key).unwrap());
        assert!(!pending_at(&f.directory, &other).unwrap());
        begin_at(&f.directory, &other).unwrap().clear().unwrap();
        recover_at(&f.directory, &key).unwrap();
        assert!(!first.current().unwrap());
        begin_at(&f.directory, &key).unwrap().clear().unwrap();
    }

    #[test]
    fn changed_identity_and_nonempty_markers_fail_closed() {
        let f = Fixture::new();
        let key = f.key("codex");
        let fence = begin_at(&f.directory, &key).unwrap();
        let saved = f._temp.path().join("saved-marker");
        std::fs::rename(&fence.path, saved).unwrap();
        std::fs::write(&fence.path, b"").unwrap();
        assert!(fence.current().is_err());
        assert!(fence.clear().is_err());
        assert!(pending_at(&f.directory, &key).unwrap());
        let path = std::fs::read_dir(&f.directory)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::write(path, b"unexpected bytes").unwrap();
        assert!(pending_at(&f.directory, &key).is_err());
        assert!(recover_at(&f.directory, &key).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn markers_are_private_and_symlinks_never_count_as_absence() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let f = Fixture::new();
        let key = f.key("codex");
        let fence = begin_at(&f.directory, &key).unwrap();
        assert_eq!(
            std::fs::metadata(&fence.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&f.directory)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let path = fence.path.clone();
        fence.clear().unwrap();
        symlink(f._temp.path().join("missing"), &path).unwrap();
        assert!(pending_at(&f.directory, &key).is_err());
        assert!(recover_at(&f.directory, &key).is_err());
        assert!(begin_at(&f.directory, &key).is_err());
        assert!(std::fs::symlink_metadata(path)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn directory_entry_count_is_bounded_and_recovery_frees_capacity() {
        let f = Fixture::new();
        let key = f.key("codex");
        begin_at(&f.directory, &key).unwrap().clear().unwrap();
        for index in 0..MAX_PROJECT_FILES {
            std::fs::write(f.directory.join(format!("{key}{index:032x}{SUFFIX}")), b"").unwrap();
        }
        assert!(begin_at(&f.directory, &key).is_err());
        assert_eq!(
            std::fs::read_dir(&f.directory).unwrap().count(),
            MAX_PROJECT_FILES
        );
        assert!(pending_at(&f.directory, &key).unwrap());
        recover_at(&f.directory, &key).unwrap();
        assert_eq!(std::fs::read_dir(&f.directory).unwrap().count(), 0);
        begin_at(&f.directory, &key).unwrap().clear().unwrap();
        for index in 0..MAX_DIRECTORY_FILES {
            std::fs::write(f.directory.join(format!("{key}{index:032x}{SUFFIX}")), b"").unwrap();
        }
        let refused = begin_at(&f.directory, &f.key("claude"))
            .err()
            .unwrap()
            .to_string();
        assert!(refused.contains("other projects"), "{refused}");
        let extra = format!("{key}{MAX_DIRECTORY_FILES:032x}{SUFFIX}");
        std::fs::write(f.directory.join(extra), b"").unwrap();
        assert!(pending_at(&f.directory, &key).is_err());
        recover_at(&f.directory, &key).unwrap();
        assert!(!pending_at(&f.directory, &key).unwrap());
    }

    #[test]
    fn parallel_begins_leave_unique_durable_markers_even_on_scan_errors() {
        let f = Fixture::new();
        let key = f.key("codex");
        begin_at(&f.directory, &key).unwrap().clear().unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let workers = (0..2)
            .map(|_| {
                let directory = f.directory.clone();
                let key = key.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    begin_at(&directory, &key).is_ok()
                })
            })
            .collect::<Vec<_>>();
        barrier.wait();
        for worker in workers {
            let _ = worker.join().unwrap();
        }
        assert_eq!(std::fs::read_dir(&f.directory).unwrap().count(), 2);
        assert!(pending_at(&f.directory, &key).unwrap());
        recover_at(&f.directory, &key).unwrap();
    }

    #[test]
    fn parallel_begin_and_clear_do_not_abandon_markers() {
        let f = Fixture::new();
        let key = f.key("codex");
        begin_at(&f.directory, &key).unwrap().clear().unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let workers = (0..2)
            .map(|_| {
                let directory = f.directory.clone();
                let key = key.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..40 {
                        let fence = begin_at(&directory, &key).unwrap();
                        assert!(fence.current().unwrap());
                        fence.clear().unwrap();
                    }
                })
            })
            .collect::<Vec<_>>();
        barrier.wait();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(std::fs::read_dir(&f.directory).unwrap().count(), 0);
        assert!(!pending_at(&f.directory, &key).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn admission_waits_for_pending_deletion_and_rejects_live_access_errors() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FileDispositionInfo, SetFileInformationByHandle, DELETE, FILE_DISPOSITION_INFO,
            FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };

        let f = Fixture::new();
        let key = f.key("codex");
        let deleted = begin_at(&f.directory, &key).unwrap();
        let name = deleted.path.file_name().unwrap().to_os_string();
        let handle = std::fs::OpenOptions::new()
            .access_mode(DELETE | FILE_GENERIC_READ)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .open(&deleted.path)
            .unwrap();
        let disposition = FILE_DISPOSITION_INFO {
            DeleteFile: u8::from(true),
        };
        // SAFETY: this owned handle grants DELETE. The legacy disposition
        // deliberately keeps the name delete-pending until the handle closes.
        assert_ne!(
            unsafe {
                SetFileInformationByHandle(
                    handle.as_raw_handle(),
                    FileDispositionInfo,
                    std::ptr::from_ref(&disposition).cast(),
                    std::mem::size_of_val(&disposition) as u32,
                )
            },
            0,
            "{}",
            std::io::Error::last_os_error()
        );
        assert!(matches!(
            bounded_fs::inspect_absent_path(&deleted.root, &deleted.path, ReadControl::default()),
            Err(BoundedReadError::Io(error)) if bounded_fs::is_delete_pending_error(&error)
        ));
        assert!(marker_entries(&deleted.root, vec![name.clone()], false).is_err());
        let closer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(25));
            drop(handle);
        });
        let admitted = marker_entries(&deleted.root, vec![name], true);
        closer.join().unwrap();
        assert!(admitted.unwrap().is_empty());
        assert!(!deleted.current().unwrap());

        let live = begin_at(&f.directory, &key).unwrap();
        let handle = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&live.path)
            .unwrap();
        assert!(marker_entries(
            &live.root,
            vec![live.path.file_name().unwrap().to_os_string()],
            true,
        )
        .is_err());
        drop(handle);
        assert!(live.current().unwrap());
        live.clear().unwrap();
        assert!(!pending_at(&f.directory, &key).unwrap());
    }
}
