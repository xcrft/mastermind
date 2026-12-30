//! Capability-scoped, bounded reads for repository-owned regular files.
//!
//! Repository metadata paths use `read_repository_file`; `read_regular_file`
//! also accepts paths already prefixed by the selected root. Every directory
//! component and the final file are opened without
//! following links. The descriptor identity is checked before and after the
//! read and then re-opened through the same root capability, closing the usual
//! check/open and rename/swap races.

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, SystemTime};

const READ_CHUNK_BYTES: usize = 64 * 1024;
static NEXT_ATOMIC_FILE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(all(test, unix))]
thread_local! {
    pub(crate) static AFTER_FIRST_COPY_CHUNK: std::cell::Cell<Option<fn(&Path)>> =
        const { std::cell::Cell::new(None) };
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ReadControl<'a> {
    pub deadline: Option<Instant>,
    pub interrupted: Option<&'a dyn Fn() -> bool>,
}

impl<'a> ReadControl<'a> {
    pub(crate) fn check(self) -> Result<(), BoundedReadError> {
        if self.interrupted.is_some_and(|check| check()) {
            return Err(BoundedReadError::Interrupted);
        }
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(BoundedReadError::DeadlineExceeded);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) enum BoundedReadError {
    InvalidPath,
    OutsideRoot,
    NotRegular,
    TooLarge { size: u64, limit: u64 },
    SnapshotChanged,
    Interrupted,
    DeadlineExceeded,
    Io(std::io::Error),
}

impl std::fmt::Display for BoundedReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidPath => formatter.write_str("path is not a safe repository-relative path"),
            Self::OutsideRoot => formatter.write_str("path escapes the repository root"),
            Self::NotRegular => formatter.write_str("path is not a regular no-follow file"),
            Self::TooLarge { size, limit } => {
                write!(formatter, "file has {size} bytes, limit is {limit}")
            }
            Self::SnapshotChanged => formatter.write_str("file identity changed during read"),
            Self::Interrupted => formatter.write_str("file read was cancelled"),
            Self::DeadlineExceeded => formatter.write_str("file read deadline exceeded"),
            Self::Io(error) => write!(formatter, "file read failed: {error}"),
        }
    }
}

impl std::error::Error for BoundedReadError {}

#[derive(Debug)]
pub(crate) struct BoundedFile {
    pub bytes: Vec<u8>,
    pub declared_len: u64,
    pub modified_millis: i64,
    pub identity: StableFileIdentity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StableFileIdentity {
    volume: u64,
    index: u64,
    length: u64,
    modified_seconds: i64,
    modified_fraction: i64,
    attributes: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct BoundedPathReceipt {
    pub kind: BoundedPathKind,
    pub identity: StableFileIdentity,
}

#[derive(Debug, Clone)]
pub(crate) struct BoundedDirectoryReceipt {
    pub names: Vec<std::ffi::OsString>,
    pub identity: StableFileIdentity,
}

impl StableFileIdentity {
    pub(crate) fn attributes(self) -> u64 {
        self.attributes
    }

    pub(crate) fn length(self) -> u64 {
        self.length
    }

    pub(crate) fn same_object(self, other: Self) -> bool {
        self.volume == other.volume && self.index == other.index
    }
}

pub(crate) struct RootCapability {
    requested_root: PathBuf,
    canonical_root: PathBuf,
    directory: Dir,
    identity: StableFileIdentity,
    #[cfg(unix)]
    ancestors: Option<RootAncestors>,
}

#[cfg(unix)]
const MAX_ROOT_DESCRIPTORS: usize = 64;

#[cfg(unix)]
struct RootAncestors {
    anchor_identity: StableFileIdentity,
    edges: Vec<(Dir, std::ffi::OsString, StableFileIdentity)>,
}

#[cfg(unix)]
impl RootAncestors {
    fn open(path: &Path) -> Result<(Dir, Option<Self>), BoundedReadError> {
        if path.components().count() > MAX_ROOT_DESCRIPTORS {
            return open_absolute_directory_nofollow(path).map(|directory| (directory, None));
        }
        match Self::open_retained(path) {
            Ok((directory, ancestors)) => Ok((directory, Some(ancestors))),
            Err(BoundedReadError::Io(error))
                if matches!(error.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) =>
            {
                open_absolute_directory_nofollow(path).map(|directory| (directory, None))
            }
            Err(error) => Err(error),
        }
    }

    fn open_retained(path: &Path) -> Result<(Dir, Self), BoundedReadError> {
        let mut directory = open_absolute_directory_nofollow(Path::new("/"))?;
        let anchor_identity = directory_identity(&directory)?;
        let mut edges = Vec::new();
        for component in path.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(name) => {
                    let child = directory
                        .open_dir_nofollow(name)
                        .map_err(BoundedReadError::Io)?;
                    let identity = directory_identity(&child)?;
                    // Keep the opened originals alive so a removed ancestor's inode cannot be reused.
                    edges.push((directory, name.to_os_string(), identity));
                    directory = child;
                }
                _ => return Err(BoundedReadError::InvalidPath),
            }
        }
        Ok((
            directory,
            Self {
                anchor_identity,
                edges,
            },
        ))
    }

    fn verify(&self) -> Result<(), BoundedReadError> {
        use std::os::unix::fs::MetadataExt;

        let anchor =
            std::fs::symlink_metadata("/").map_err(|_| BoundedReadError::SnapshotChanged)?;
        if !anchor.is_dir()
            || anchor.dev() != self.anchor_identity.volume
            || anchor.ino() != self.anchor_identity.index
        {
            return Err(BoundedReadError::SnapshotChanged);
        }
        for (parent, name, expected) in &self.edges {
            let metadata = parent
                .symlink_metadata(name)
                .map_err(|_| BoundedReadError::SnapshotChanged)?;
            if !metadata.is_dir()
                || !stable_metadata_identity(&metadata)
                    .map_err(|_| BoundedReadError::SnapshotChanged)?
                    .same_object(*expected)
            {
                return Err(BoundedReadError::SnapshotChanged);
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct AbsentPath {
    missing_component: usize,
    parents: Vec<StableFileIdentity>,
}

impl AbsentPath {
    pub(crate) fn matches(&self, other: &Self) -> bool {
        self.missing_component == other.missing_component
            && self.parents.len() == other.parents.len()
            && self
                .parents
                .iter()
                .zip(&other.parents)
                .all(|(a, b)| a.same_object(*b))
    }
}

pub(crate) enum AtomicWriteExpectation {
    Any,
    Missing(AbsentPath),
    File(StableFileIdentity),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BoundedPathKind {
    RegularFile,
    Directory,
    Other,
}

pub(crate) fn normalize_repository_relative_path(path: &Path) -> Result<String, BoundedReadError> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(BoundedReadError::InvalidPath);
    }
    let mut parts = Vec::new();
    for component in path.components() {
        let Component::Normal(component) = component else {
            return Err(BoundedReadError::InvalidPath);
        };
        let component = component.to_str().ok_or(BoundedReadError::InvalidPath)?;
        if component.is_empty() || component.contains(['\\', '\0']) {
            return Err(BoundedReadError::InvalidPath);
        }
        parts.push(component);
    }
    if parts.is_empty() {
        return Err(BoundedReadError::InvalidPath);
    }
    Ok(parts.join("/"))
}

#[cfg(unix)]
pub(crate) fn stable_file_identity(file: &std::fs::File) -> std::io::Result<StableFileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok(StableFileIdentity {
        volume: metadata.dev(),
        index: metadata.ino(),
        length: metadata.len(),
        modified_seconds: metadata.mtime(),
        modified_fraction: metadata.mtime_nsec(),
        attributes: metadata.mode() as u64,
    })
}

#[cfg(windows)]
pub(crate) fn stable_file_identity(file: &std::fs::File) -> std::io::Result<StableFileIdentity> {
    use std::os::windows::io::AsRawHandle;
    stable_windows_handle_identity(file.as_raw_handle())
}

#[cfg(windows)]
pub(crate) fn stable_windows_handle_identity(
    handle: windows_sys::Win32::Foundation::HANDLE,
) -> std::io::Result<StableFileIdentity> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    let success =
        unsafe { GetFileInformationByHandle(handle, std::ptr::addr_of_mut!(information)) };
    if success == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(StableFileIdentity {
        volume: information.dwVolumeSerialNumber as u64,
        index: ((information.nFileIndexHigh as u64) << 32) | information.nFileIndexLow as u64,
        length: ((information.nFileSizeHigh as u64) << 32) | information.nFileSizeLow as u64,
        modified_seconds: information.ftLastWriteTime.dwHighDateTime as i64,
        modified_fraction: information.ftLastWriteTime.dwLowDateTime as i64,
        attributes: information.dwFileAttributes as u64,
    })
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn stable_file_identity(_file: &std::fs::File) -> std::io::Result<StableFileIdentity> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "stable file identity is unavailable on this platform",
    ))
}

#[cfg(unix)]
fn stable_metadata_identity(
    metadata: &cap_std::fs::Metadata,
) -> std::io::Result<StableFileIdentity> {
    use cap_std::fs::MetadataExt;
    Ok(StableFileIdentity {
        volume: metadata.dev(),
        index: metadata.ino(),
        length: metadata.len(),
        modified_seconds: metadata.mtime(),
        modified_fraction: metadata.mtime_nsec(),
        attributes: metadata.mode() as u64,
    })
}

#[cfg(not(any(unix, windows)))]
fn stable_metadata_identity(
    _metadata: &cap_std::fs::Metadata,
) -> std::io::Result<StableFileIdentity> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "stable metadata identity is unavailable on this platform",
    ))
}

fn relative_path(root: &Path, path: &Path) -> Result<PathBuf, BoundedReadError> {
    let relative = if path.is_absolute() {
        path.strip_prefix(root)
            .map_err(|_| BoundedReadError::OutsideRoot)?
    } else {
        path
    };
    let mut normalized = PathBuf::new();
    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(value) => normalized.push(value),
            _ => return Err(BoundedReadError::InvalidPath),
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(BoundedReadError::InvalidPath);
    }
    Ok(normalized)
}

#[cfg(unix)]
fn open_absolute_directory_nofollow(path: &Path) -> Result<Dir, BoundedReadError> {
    if !path.is_absolute() {
        return Err(BoundedReadError::InvalidPath);
    }
    let mut directory =
        Dir::open_ambient_dir(Path::new("/"), ambient_authority()).map_err(BoundedReadError::Io)?;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(component) => {
                directory = directory
                    .open_dir_nofollow(component)
                    .map_err(BoundedReadError::Io)?;
            }
            _ => return Err(BoundedReadError::InvalidPath),
        }
    }
    Ok(directory)
}

#[cfg(windows)]
fn open_absolute_directory_nofollow(path: &Path) -> Result<Dir, BoundedReadError> {
    if !path.is_absolute() {
        return Err(BoundedReadError::InvalidPath);
    }
    let mut components = path.components();
    let Component::Prefix(prefix) = components.next().ok_or(BoundedReadError::InvalidPath)? else {
        return Err(BoundedReadError::InvalidPath);
    };
    if !matches!(components.next(), Some(Component::RootDir)) {
        return Err(BoundedReadError::InvalidPath);
    }
    let mut anchor = PathBuf::from(prefix.as_os_str());
    anchor.push(Path::new(r"\"));
    let mut directory =
        Dir::open_ambient_dir(anchor, ambient_authority()).map_err(BoundedReadError::Io)?;
    for component in components {
        let Component::Normal(component) = component else {
            return Err(BoundedReadError::InvalidPath);
        };
        directory = directory
            .open_dir_nofollow(component)
            .map_err(BoundedReadError::Io)?;
    }
    Ok(directory)
}

#[cfg(not(any(unix, windows)))]
fn open_absolute_directory_nofollow(_path: &Path) -> Result<Dir, BoundedReadError> {
    Err(BoundedReadError::Io(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "root capabilities are unavailable on this platform",
    )))
}

fn directory_identity(directory: &Dir) -> Result<StableFileIdentity, BoundedReadError> {
    stable_file_identity(
        &directory
            .try_clone()
            .map_err(BoundedReadError::Io)?
            .into_std_file(),
    )
    .map_err(BoundedReadError::Io)
}

impl RootCapability {
    pub(crate) fn open(root: &Path) -> Result<Self, BoundedReadError> {
        let requested_root = std::path::absolute(root).map_err(BoundedReadError::Io)?;
        let metadata = std::fs::symlink_metadata(&requested_root).map_err(BoundedReadError::Io)?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
            return Err(BoundedReadError::NotRegular);
        }
        let canonical_root = requested_root
            .canonicalize()
            .map_err(BoundedReadError::Io)?;
        #[cfg(unix)]
        let (directory, ancestors) = RootAncestors::open(&canonical_root)?;
        #[cfg(not(unix))]
        let directory = open_absolute_directory_nofollow(&canonical_root)?;
        let identity = directory_identity(&directory)?;
        let capability = Self {
            requested_root,
            canonical_root,
            directory,
            identity,
            #[cfg(unix)]
            ancestors,
        };
        capability.verify()?;
        Ok(capability)
    }

    pub(crate) fn canonical_root(&self) -> &Path {
        &self.canonical_root
    }

    pub(crate) fn requested_root(&self) -> &Path {
        &self.requested_root
    }

    #[cfg(windows)]
    pub(crate) fn object_identity_key(&self) -> String {
        format!("{:016x}:{:016x}", self.identity.volume, self.identity.index)
    }

    pub(crate) fn repository_relative(&self, path: &Path) -> Result<PathBuf, BoundedReadError> {
        self.relative(path)
    }

    fn relative(&self, path: &Path) -> Result<PathBuf, BoundedReadError> {
        if path.is_absolute() {
            relative_path(&self.canonical_root, path)
                .or_else(|_| relative_path(&self.requested_root, path))
        } else {
            // A relative path is repository-relative, whatever the working
            // directory. The command line makes working-directory paths absolute.
            relative_path(&self.requested_root, path)
        }
    }

    pub(crate) fn verify(&self) -> Result<(), BoundedReadError> {
        #[cfg(unix)]
        if self.requested_root.as_os_str() == self.canonical_root.as_os_str() {
            // Path equality normalizes spellings whose resolution still needs checking.
            if let Some(ancestors) = &self.ancestors {
                return ancestors.verify();
            }
        }
        let metadata = std::fs::symlink_metadata(&self.requested_root)
            .map_err(|_| BoundedReadError::SnapshotChanged)?;
        if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
            return Err(BoundedReadError::SnapshotChanged);
        }
        let current_canonical = self
            .requested_root
            .canonicalize()
            .map_err(|_| BoundedReadError::SnapshotChanged)?;
        if current_canonical != self.canonical_root {
            return Err(BoundedReadError::SnapshotChanged);
        }
        #[cfg(unix)]
        if let Some(ancestors) = &self.ancestors {
            return ancestors.verify();
        }
        let current = open_absolute_directory_nofollow(&self.canonical_root)
            .map_err(|_| BoundedReadError::SnapshotChanged)?;
        if !directory_identity(&current)
            .map_err(|_| BoundedReadError::SnapshotChanged)?
            .same_object(self.identity)
        {
            return Err(BoundedReadError::SnapshotChanged);
        }
        Ok(())
    }

    pub(crate) fn ensure_directory(&self, relative: &Path) -> Result<(), BoundedReadError> {
        self.verify()?;
        let relative = relative_path(&self.requested_root, relative)?;
        let mut directory = self.directory.try_clone().map_err(BoundedReadError::Io)?;
        for component in relative.components() {
            let Component::Normal(component) = component else {
                return Err(BoundedReadError::InvalidPath);
            };
            match directory.open_dir_nofollow(component) {
                Ok(next) => directory = next,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match directory.create_dir(component) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(error) => return Err(BoundedReadError::Io(error)),
                    }
                    directory = directory
                        .open_dir_nofollow(component)
                        .map_err(classify_nofollow_open_error)?;
                }
                Err(error) => return Err(classify_nofollow_open_error(error)),
            }
        }
        self.verify()
    }

    pub(crate) fn set_root_directory_mode(&self, unix_mode: u32) -> Result<(), BoundedReadError> {
        self.verify()?;
        #[cfg(unix)]
        {
            use cap_std::fs::PermissionsExt;
            self.directory
                .set_permissions(".", cap_std::fs::Permissions::from_mode(unix_mode))
                .map_err(BoundedReadError::Io)?;
        }
        #[cfg(not(unix))]
        let _ = unix_mode;
        self.verify()
    }

    /// Flush the retained root directory only while its path still resolves to
    /// the same no-follow directory. Callers use this after publishing a
    /// directory entry through a path that was bound to this capability.
    pub(crate) fn sync(&self) -> Result<(), BoundedReadError> {
        self.verify()?;
        sync_directory(&self.directory)?;
        self.verify()
    }

    /// Atomically publish one direct child directory without resolving the
    /// parent through its mutable pathname again. Both names must be single
    /// directory entries beneath this retained root.
    pub(crate) fn rename_child_directory_noclobber(
        &self,
        source: &std::ffi::OsStr,
        target: &std::ffi::OsStr,
    ) -> Result<(), BoundedReadError> {
        for name in [source, target] {
            if !matches!(
                Path::new(name).components().next(),
                Some(Component::Normal(_))
            ) || Path::new(name).components().nth(1).is_some()
            {
                return Err(BoundedReadError::InvalidPath);
            }
        }
        self.verify()?;
        rename_directory_noclobber(&self.directory, source, target)
            .map_err(BoundedReadError::Io)?;
        self.verify()
    }
}

fn absolute_file_target(path: &Path) -> Result<PathBuf, BoundedReadError> {
    let target = std::path::absolute(path).map_err(BoundedReadError::Io)?;
    if target.file_name().is_none() {
        return Err(BoundedReadError::InvalidPath);
    }
    Ok(target)
}

/// Retain an existing final parent without creating any filesystem state.
pub(crate) fn open_file_target(path: &Path) -> Result<(RootCapability, PathBuf), BoundedReadError> {
    let target = absolute_file_target(path)?;
    let parent = target.parent().ok_or(BoundedReadError::InvalidPath)?;
    let name = target
        .file_name()
        .ok_or(BoundedReadError::InvalidPath)?
        .to_os_string();
    let root = RootCapability::open(parent)?;
    let target = root.canonical_root().join(name);
    Ok((root, target))
}

/// Create missing parent directories beneath the closest existing directory,
/// then retain the final parent as the authority for one selected file.
pub(crate) fn prepare_file_target(
    path: &Path,
) -> Result<(RootCapability, PathBuf), BoundedReadError> {
    let target = absolute_file_target(path)?;
    let parent = target.parent().ok_or(BoundedReadError::InvalidPath)?;
    let name = target
        .file_name()
        .ok_or(BoundedReadError::InvalidPath)?
        .to_os_string();
    let mut anchor = parent;
    loop {
        match std::fs::symlink_metadata(anchor) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                    return Err(BoundedReadError::NotRegular);
                }
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                anchor = anchor.parent().ok_or(BoundedReadError::InvalidPath)?;
            }
            Err(error) => return Err(BoundedReadError::Io(error)),
        }
    }

    let root = RootCapability::open(anchor)?;
    if anchor == parent {
        let target = root.canonical_root().join(name);
        return Ok((root, target));
    }
    root.ensure_directory(parent)?;
    let root = RootCapability::open(parent)?;
    let target = root.canonical_root().join(name);
    Ok((root, target))
}

fn classify_nofollow_open_error(error: std::io::Error) -> BoundedReadError {
    let known_non_regular = matches!(
        error.kind(),
        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::NotADirectory
    );
    #[cfg(unix)]
    let known_non_regular = known_non_regular || error.raw_os_error() == Some(libc::ELOOP);
    if known_non_regular {
        BoundedReadError::NotRegular
    } else {
        BoundedReadError::Io(error)
    }
}

fn open_relative_nofollow(root: &Dir, relative: &Path) -> Result<std::fs::File, BoundedReadError> {
    let components = relative
        .components()
        .map(|component| match component {
            Component::Normal(value) => Ok(value.to_os_string()),
            _ => Err(BoundedReadError::InvalidPath),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (name, parents) = components
        .split_last()
        .ok_or(BoundedReadError::InvalidPath)?;

    let mut parent = root.try_clone().map_err(BoundedReadError::Io)?;
    for component in parents {
        parent = parent
            .open_dir_nofollow(component)
            .map_err(classify_nofollow_open_error)?;
    }

    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    parent
        .open_with(name, &options)
        .map(cap_std::fs::File::into_std)
        .map_err(classify_nofollow_open_error)
}

/// Prove absence at the first missing component. Existing entries (including
/// dangling links) are never absence; a disappearing opened parent is a change.
pub(crate) fn inspect_absent_path(
    root: &RootCapability,
    path: &Path,
    control: ReadControl<'_>,
) -> Result<Option<AbsentPath>, BoundedReadError> {
    control.check()?;
    root.verify()?;
    let relative = root.relative(path)?;
    let components = relative.components().collect::<Vec<_>>();
    let mut parent = root.directory.try_clone().map_err(BoundedReadError::Io)?;
    let mut parents = vec![directory_identity(&parent)?];
    for (index, component) in components.iter().enumerate() {
        control.check()?;
        let Component::Normal(name) = component else {
            return Err(BoundedReadError::InvalidPath);
        };
        match parent.symlink_metadata(name) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(BoundedReadError::NotRegular);
                }
                if index + 1 == components.len() {
                    root.verify()?;
                    control.check()?;
                    return Ok(None);
                }
                if !metadata.is_dir() {
                    return Err(BoundedReadError::NotRegular);
                }
                parent = parent.open_dir_nofollow(name).map_err(|error| {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        BoundedReadError::SnapshotChanged
                    } else {
                        BoundedReadError::Io(error)
                    }
                })?;
                parents.push(directory_identity(&parent)?);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                root.verify()?;
                control.check()?;
                return Ok(Some(AbsentPath {
                    missing_component: index,
                    parents,
                }));
            }
            Err(error) => return Err(BoundedReadError::Io(error)),
        }
    }
    Err(BoundedReadError::InvalidPath)
}

pub(crate) fn is_delete_pending_error(error: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_DELETE_PENDING};
        matches!(
            error.raw_os_error(),
            Some(code) if code == ERROR_ACCESS_DENIED as i32 || code == ERROR_DELETE_PENDING as i32
        )
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

/// Windows can keep a deleted name inaccessible until the last reader closes
/// its handle. An access error is never absence: wait briefly for a verified
/// missing path, retaining all root, parent and no-follow checks on each pass.
pub(crate) fn inspect_absent_path_after_removal(
    root: &RootCapability,
    path: &Path,
) -> Result<Option<AbsentPath>, BoundedReadError> {
    #[cfg(windows)]
    let deadline = Some(Instant::now() + std::time::Duration::from_millis(500));
    #[cfg(not(windows))]
    let deadline = None;
    let control = ReadControl {
        deadline,
        interrupted: None,
    };
    loop {
        match inspect_absent_path(root, path, control) {
            Err(BoundedReadError::Io(error)) if is_delete_pending_error(&error) => {
                control.check()?;
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            result => return result,
        }
    }
}

pub(crate) fn create_regular_file_with_capability(
    root: &RootCapability,
    path: &Path,
    private: bool,
) -> Result<(std::fs::File, StableFileIdentity), BoundedReadError> {
    #[cfg(not(unix))]
    let _ = private;
    root.verify()?;
    let relative = root.relative(path)?;
    let components = relative
        .components()
        .map(|component| match component {
            Component::Normal(value) => Ok(value.to_os_string()),
            _ => Err(BoundedReadError::InvalidPath),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (name, parents) = components
        .split_last()
        .ok_or(BoundedReadError::InvalidPath)?;
    let mut parent = root.directory.try_clone().map_err(BoundedReadError::Io)?;
    for component in parents {
        parent = parent
            .open_dir_nofollow(component)
            .map_err(BoundedReadError::Io)?;
    }
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(if private { 0o600 } else { 0o644 });
    }
    let file = parent
        .open_with(name, &options)
        .map(cap_std::fs::File::into_std)
        .map_err(BoundedReadError::Io)?;
    let identity = stable_file_identity(&file).map_err(BoundedReadError::Io)?;
    root.verify()?;
    Ok((file, identity))
}

/// Open and exclusively lock a stable repository-owned lock file. Existing
/// links, special files, and parent substitutions are rejected before the
/// caller enters its read-modify-write critical section.
pub(crate) fn open_locked_regular_file_with_capability(
    root: &RootCapability,
    path: &Path,
) -> Result<StableFileLock, BoundedReadError> {
    open_locked_regular_file(root, path, true)
}

/// Fail promptly if another controller owns the same stable lock file.
pub(crate) fn try_locked_regular_file_with_capability(
    root: &RootCapability,
    path: &Path,
) -> Result<StableFileLock, BoundedReadError> {
    open_locked_regular_file(root, path, false)
}

/// Probe an existing stable lock without creating or changing filesystem state.
/// `None` means a verified file is locked by another handle. Missing paths and
/// all other failures remain errors, never evidence of a live owner.
pub(crate) fn try_locked_existing_regular_file_with_capability(
    root: &RootCapability,
    path: &Path,
) -> Result<Option<StableFileLock>, BoundedReadError> {
    root.verify()?;
    let relative = root.relative(path)?;
    let parent_relative = relative.parent().unwrap_or_else(|| Path::new(""));
    let parent = open_relative_directory_nofollow(&root.directory, parent_relative)?;
    let parent_identity = directory_identity(&parent)?;
    let name = relative.file_name().ok_or(BoundedReadError::InvalidPath)?;
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let open = |directory: &Dir| {
        directory
            .open_with(name, &options)
            .map(cap_std::fs::File::into_std)
            .map_err(classify_nofollow_open_error)
    };
    let file = open(&parent)?;
    let before = stable_file_identity(&file).map_err(BoundedReadError::Io)?;
    if !file.metadata().map_err(BoundedReadError::Io)?.is_file() {
        return Err(BoundedReadError::NotRegular);
    }
    let acquired = match file.try_lock() {
        Ok(()) => true,
        Err(std::fs::TryLockError::WouldBlock) => false,
        Err(std::fs::TryLockError::Error(error)) => return Err(BoundedReadError::Io(error)),
    };
    let verified = (|| {
        root.verify()?;
        let current_parent = open_relative_directory_nofollow(&root.directory, parent_relative)
            .map_err(|_| BoundedReadError::SnapshotChanged)?;
        if !directory_identity(&current_parent)?.same_object(parent_identity) {
            return Err(BoundedReadError::SnapshotChanged);
        }
        let current = open(&current_parent).map_err(|_| BoundedReadError::SnapshotChanged)?;
        let after = stable_file_identity(&file).map_err(BoundedReadError::Io)?;
        let current_identity = stable_file_identity(&current).map_err(BoundedReadError::Io)?;
        root.verify()?;
        if before != after || after != current_identity {
            return Err(BoundedReadError::SnapshotChanged);
        }
        Ok(())
    })();
    if let Err(error) = verified {
        if acquired {
            let _ = file.unlock();
        }
        return Err(error);
    }
    Ok(if acquired {
        Some(StableFileLock::from_locked_file(file))
    } else {
        None
    })
}

/// Own an acquired lock, not just its descriptor. On Unix, another thread's
/// fork can briefly retain the same open file description before exec, even
/// with close-on-exec enabled. Explicit unlock ends our critical section at
/// guard drop instead of waiting for all inherited descriptors to close.
#[derive(Debug)]
pub(crate) struct StableFileLock {
    file: std::fs::File,
    released: bool,
}

impl StableFileLock {
    /// The caller must already own the lock on this open file description.
    pub(crate) fn from_locked_file(file: std::fs::File) -> Self {
        Self {
            file,
            released: false,
        }
    }

    /// Release explicitly when the caller needs to propagate an unlock error.
    /// A failure still leaves Drop a best-effort release before closing.
    pub(crate) fn unlock(mut self) -> std::io::Result<()> {
        let result = self.file.unlock();
        self.released = result.is_ok();
        result
    }
}

impl Drop for StableFileLock {
    fn drop(&mut self) {
        if !self.released {
            let _ = self.file.unlock();
        }
    }
}

fn open_locked_regular_file(
    root: &RootCapability,
    path: &Path,
    wait: bool,
) -> Result<StableFileLock, BoundedReadError> {
    root.verify()?;
    let relative = root.relative(path)?;
    let components = relative
        .components()
        .map(|component| match component {
            Component::Normal(value) => Ok(value.to_os_string()),
            _ => Err(BoundedReadError::InvalidPath),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (name, parents) = components
        .split_last()
        .ok_or(BoundedReadError::InvalidPath)?;
    let mut parent = root.directory.try_clone().map_err(BoundedReadError::Io)?;
    for component in parents {
        parent = parent
            .open_dir_nofollow(component)
            .map_err(BoundedReadError::Io)?;
    }
    let parent_relative = relative.parent().unwrap_or_else(|| Path::new(""));
    let parent_identity = directory_identity(&parent)?;

    let mut existing_options = OpenOptions::new();
    existing_options
        .read(true)
        .write(true)
        .follow(FollowSymlinks::No);
    let mut create_options = OpenOptions::new();
    create_options
        .read(true)
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        existing_options.custom_flags(libc::O_NONBLOCK);
        create_options.mode(0o600).custom_flags(libc::O_NONBLOCK);
    }
    let open = |directory: &Dir| {
        let mut last_creation_race: Option<std::io::Error> = None;
        for _ in 0..128 {
            match directory.open_with(name, &existing_options) {
                Ok(file) => return Ok(file.into_std()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    match directory.open_with(name, &create_options) {
                        Ok(file) => return Ok(file.into_std()),
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound
                            ) =>
                        {
                            last_creation_race = Some(error);
                            std::thread::sleep(std::time::Duration::from_millis(1));
                        }
                        Err(error) => return Err(classify_nofollow_open_error(error)),
                    }
                }
                Err(error) => return Err(classify_nofollow_open_error(error)),
            }
        }
        Err(BoundedReadError::Io(last_creation_race.unwrap_or_else(
            || {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "cannot open the stable lock file after concurrent creation",
                )
            },
        )))
    };
    let file = open(&parent)?;
    let before = stable_file_identity(&file).map_err(BoundedReadError::Io)?;
    if !file
        .metadata()
        .map_err(BoundedReadError::Io)?
        .file_type()
        .is_file()
    {
        return Err(BoundedReadError::NotRegular);
    }
    if wait {
        file.lock().map_err(BoundedReadError::Io)?;
    } else {
        file.try_lock().map_err(|error| {
            BoundedReadError::Io(match error {
                std::fs::TryLockError::WouldBlock => std::io::ErrorKind::WouldBlock.into(),
                std::fs::TryLockError::Error(error) => error,
            })
        })?;
    }
    let verification = (|| {
        root.verify()?;
        let current_parent = open_relative_directory_nofollow(&root.directory, parent_relative)
            .map_err(|_| BoundedReadError::SnapshotChanged)?;
        if !directory_identity(&current_parent)?.same_object(parent_identity) {
            return Err(BoundedReadError::SnapshotChanged);
        }
        let current = open(&current_parent).map_err(|error| match error {
            BoundedReadError::Io(inner) if inner.kind() == std::io::ErrorKind::NotFound => {
                BoundedReadError::SnapshotChanged
            }
            other => other,
        })?;
        let after = stable_file_identity(&file).map_err(BoundedReadError::Io)?;
        let current_identity = stable_file_identity(&current).map_err(BoundedReadError::Io)?;
        root.verify()?;
        if before != after || after != current_identity {
            return Err(BoundedReadError::SnapshotChanged);
        }
        Ok(())
    })();
    if let Err(error) = verification {
        let _ = file.unlock();
        return Err(error);
    }
    Ok(StableFileLock::from_locked_file(file))
}

/// Atomically replace one repository-owned regular file through a retained
/// parent-directory capability. The temporary file is durable before rename,
/// the parent directory is synced on Unix, and existing links or non-files are
/// never accepted as the controller-owned target.
pub(crate) fn write_atomic_regular_file(
    root: &Path,
    path: &Path,
    bytes: &[u8],
    private: bool,
) -> Result<(), BoundedReadError> {
    let root = RootCapability::open(root)?;
    let relative = root.repository_relative(path)?;
    if let Some(parent) = relative
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        root.ensure_directory(parent)?;
    }
    let target = root.requested_root().join(relative);
    write_atomic_regular_file_with_capability(&root, &target, bytes, private)
}

pub(crate) fn write_atomic_regular_file_with_capability(
    root: &RootCapability,
    path: &Path,
    bytes: &[u8],
    private: bool,
) -> Result<(), BoundedReadError> {
    write_atomic_regular_file_expected_with_capability(
        root,
        path,
        bytes,
        private,
        AtomicWriteExpectation::Any,
    )
}

/// Remove the selected regular file through its retained parent capability
/// after revalidating the identity captured by the caller.
pub(crate) fn remove_regular_file_expected_with_capability(
    root: &RootCapability,
    path: &Path,
    expected: StableFileIdentity,
) -> Result<(), BoundedReadError> {
    root.verify()?;
    let relative = root.relative(path)?;
    let name = relative
        .file_name()
        .ok_or(BoundedReadError::InvalidPath)?
        .to_os_string();
    let parent_relative = relative.parent().unwrap_or_else(|| Path::new(""));
    let parent = open_relative_directory_nofollow(&root.directory, parent_relative)?;
    let parent_identity = directory_identity(&parent)?;

    read_regular_file_expected(
        root,
        path,
        u64::MAX,
        0,
        ReadControl::default(),
        Some(expected),
    )?;
    root.verify()?;
    let current_parent = open_relative_directory_nofollow(&root.directory, parent_relative)?;
    if !directory_identity(&current_parent)?.same_object(parent_identity) {
        return Err(BoundedReadError::SnapshotChanged);
    }
    parent.remove_file(&name).map_err(BoundedReadError::Io)?;
    sync_directory(&parent)?;
    root.verify()?;
    match inspect_absent_path_after_removal(root, path)? {
        Some(_) => Ok(()),
        None => Err(BoundedReadError::SnapshotChanged),
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
))]
use self::{
    rename_noclobber as rename_file_noclobber, rename_noclobber as rename_directory_noclobber,
};

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
))]
fn rename_noclobber(
    parent: &Dir,
    source: &std::ffi::OsStr,
    target: &std::ffi::OsStr,
) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;

    let source = CString::new(source.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in source name"))?;
    let target = CString::new(target.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL in target name"))?;

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    // SAFETY: both names are live NUL-terminated buffers relative to the same
    // retained directory descriptor. RENAME_EXCL makes publication no-clobber.
    let status = unsafe {
        libc::renameatx_np(
            parent.as_raw_fd(),
            source.as_ptr(),
            parent.as_raw_fd(),
            target.as_ptr(),
            libc::RENAME_EXCL,
        )
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    // SAFETY: both names are live NUL-terminated buffers relative to the same
    // retained directory descriptor. RENAME_NOREPLACE is one atomic check and
    // rename, so a concurrent creator cannot be overwritten after validation.
    let status = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            parent.as_raw_fd(),
            source.as_ptr(),
            parent.as_raw_fd(),
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn rename_directory_noclobber(
    parent: &Dir,
    source: &std::ffi::OsStr,
    target: &std::ffi::OsStr,
) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    use std::mem::{offset_of, size_of_val};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        FileRenameInformation, NtOpenFile, NtSetInformationFile, FILE_DIRECTORY_FILE,
        FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT,
    };
    use windows_sys::Win32::Foundation::{
        RtlNtStatusToDosError, OBJ_CASE_INSENSITIVE, UNICODE_STRING,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE,
    };
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    fn component(name: &std::ffi::OsStr) -> std::io::Result<(Vec<u16>, u16)> {
        let wide: Vec<u16> = name.encode_wide().collect();
        if wide.contains(&0) {
            return Err(Error::new(ErrorKind::InvalidInput, "NUL in directory name"));
        }
        let bytes = u16::try_from(size_of_val(wide.as_slice()))
            .map_err(|_| Error::new(ErrorKind::InvalidInput, "directory name too long"))?;
        Ok((wide, bytes))
    }

    fn nt_error(status: i32) -> Error {
        // SAFETY: the conversion accepts any NTSTATUS.
        Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32)
    }

    let (mut source, source_bytes) = component(source)?;
    let (target, target_bytes) = component(target)?;
    let name = UNICODE_STRING {
        Length: source_bytes,
        MaximumLength: source_bytes,
        Buffer: source.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE,
        ..Default::default()
    };
    let mut handle = std::ptr::null_mut();
    let mut iosb = IO_STATUS_BLOCK::default();
    // SAFETY: the parent, counted source name and output storage outlive the synchronous open.
    let status = unsafe {
        NtOpenFile(
            &mut handle,
            DELETE | SYNCHRONIZE,
            &attributes,
            &mut iosb,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
        )
    };
    if status < 0 {
        return Err(nt_error(status));
    }
    // SAFETY: NtOpenFile returned a newly owned handle.
    let directory = unsafe { OwnedHandle::from_raw_handle(handle) };

    // cap-std's rename can replace an empty directory. Keep ReplaceIfExists zero
    // so the filesystem checks for collisions atomically with the rename.
    let offset = offset_of!(FILE_RENAME_INFORMATION, FileName);
    let bytes = size_of::<FILE_RENAME_INFORMATION>().max(offset + usize::from(target_bytes));
    let mut storage = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    // SAFETY: word-aligned storage covers the header and the full trailing UTF-16
    // name, including padding for short names. Both handles outlive the synchronous call.
    let status = unsafe {
        (*info).RootDirectory = parent.as_raw_handle();
        (*info).FileNameLength = u32::from(target_bytes);
        std::ptr::copy_nonoverlapping(target.as_ptr(), info.byte_add(offset).cast(), target.len());
        NtSetInformationFile(
            directory.as_raw_handle(),
            &mut iosb,
            info.cast(),
            bytes as u32,
            FileRenameInformation,
        )
    };
    if status >= 0 {
        return Ok(());
    }
    let error = nt_error(status);
    if error.kind() == ErrorKind::DirectoryNotEmpty {
        Err(Error::new(ErrorKind::AlreadyExists, error))
    } else {
        Err(error)
    }
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android",
    windows
)))]
fn rename_directory_noclobber(
    _parent: &Dir,
    _source: &std::ffi::OsStr,
    _target: &std::ffi::OsStr,
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "atomic no-clobber directory publication is unavailable on this platform",
    ))
}

#[cfg(windows)]
fn rename_file_noclobber(
    parent: &Dir,
    source: &std::ffi::OsStr,
    target: &std::ffi::OsStr,
) -> std::io::Result<()> {
    // cap-std's Windows rename replaces an existing regular file. Creating a
    // hard link is the capability-relative atomic no-clobber operation; remove
    // the temporary name only after the final name exists.
    parent.hard_link(source, parent, target)?;
    // The final name is published once the hard link succeeds. Removal of the
    // private temporary name is cleanup and must not turn a successful
    // publication into a reported failure.
    let _ = parent.remove_file(source);
    Ok(())
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android",
    windows
)))]
fn rename_file_noclobber(
    _parent: &Dir,
    _source: &std::ffi::OsStr,
    _target: &std::ffi::OsStr,
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "atomic no-clobber file publication is unavailable on this platform",
    ))
}

pub(crate) fn write_atomic_regular_file_expected_with_capability(
    root: &RootCapability,
    path: &Path,
    bytes: &[u8],
    private: bool,
    expectation: AtomicWriteExpectation,
) -> Result<(), BoundedReadError> {
    write_atomic_regular_file_expected_with_capability_mode(
        root,
        path,
        bytes,
        if private { 0o600 } else { 0o644 },
        expectation,
    )
}

pub(crate) fn write_atomic_regular_file_expected_with_capability_mode(
    root: &RootCapability,
    path: &Path,
    bytes: &[u8],
    unix_mode: u32,
    expectation: AtomicWriteExpectation,
) -> Result<(), BoundedReadError> {
    #[cfg(not(unix))]
    let _ = unix_mode;

    root.verify()?;
    let relative = root.relative(path)?;
    let name = relative
        .file_name()
        .ok_or(BoundedReadError::InvalidPath)?
        .to_os_string();
    let parent_relative = relative.parent().unwrap_or_else(|| Path::new(""));
    let parent = open_relative_directory_nofollow(&root.directory, parent_relative)?;
    let parent_identity = directory_identity(&parent)?;
    verify_atomic_write_target(root, path, &expectation)?;

    let mut temporary = None;
    for _ in 0..128 {
        let nonce = NEXT_ATOMIC_FILE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let candidate = std::ffi::OsString::from(format!(
            ".mastermind-atomic-{}-{nonce}.tmp",
            std::process::id()
        ));
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .create_new(true)
            .follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            // Keep the unpublished temporary private until all bytes are
            // complete; apply the requested final mode through the open handle.
            options.mode(0o600);
        }
        match parent.open_with(&candidate, &options) {
            Ok(file) => {
                temporary = Some((candidate, file.into_std()));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(BoundedReadError::Io(error)),
        }
    }
    let (temporary_name, mut file) = temporary.ok_or_else(|| {
        BoundedReadError::Io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "cannot allocate an atomic temporary file",
        ))
    })?;

    let result = (|| {
        file.write_all(bytes).map_err(BoundedReadError::Io)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(unix_mode))
                .map_err(BoundedReadError::Io)?;
        }
        file.sync_all().map_err(BoundedReadError::Io)?;
        drop(file);

        let verify_parent = || -> Result<(), BoundedReadError> {
            root.verify()?;
            let current = open_relative_directory_nofollow(&root.directory, parent_relative)?;
            if !directory_identity(&current)?.same_object(parent_identity) {
                return Err(BoundedReadError::SnapshotChanged);
            }
            Ok(())
        };
        verify_parent()?;
        verify_atomic_write_target(root, path, &expectation)?;
        if matches!(&expectation, AtomicWriteExpectation::Missing(_)) {
            rename_file_noclobber(&parent, &temporary_name, &name).map_err(BoundedReadError::Io)?;
        } else {
            parent
                .rename(&temporary_name, &parent, &name)
                .map_err(BoundedReadError::Io)?;
        }
        sync_directory(&parent)?;
        verify_parent()
    })();

    if result.is_err() {
        let _ = parent.remove_file(&temporary_name);
    }
    result
}

#[cfg(unix)]
fn sync_directory(directory: &Dir) -> Result<(), BoundedReadError> {
    use std::os::fd::{AsRawFd, FromRawFd};

    // SAFETY: `directory` owns a live directory descriptor and the path is a
    // static NUL-terminated string. `openat` returns a new owned descriptor.
    let descriptor = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            c".".as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if descriptor < 0 {
        return Err(BoundedReadError::Io(std::io::Error::last_os_error()));
    }
    // SAFETY: `descriptor` was created successfully above and ownership is
    // transferred exactly once to `File`.
    let directory = unsafe { std::fs::File::from_raw_fd(descriptor) };
    directory.sync_all().map_err(BoundedReadError::Io)
}

#[cfg(not(unix))]
fn sync_directory(_directory: &Dir) -> Result<(), BoundedReadError> {
    Ok(())
}

fn verify_atomic_write_target(
    root: &RootCapability,
    path: &Path,
    expectation: &AtomicWriteExpectation,
) -> Result<(), BoundedReadError> {
    match expectation {
        AtomicWriteExpectation::Any => {
            match inspect_path_kind_with_capability(root, path, ReadControl::default()) {
                Ok(BoundedPathKind::RegularFile) => Ok(()),
                Ok(_) => Err(BoundedReadError::NotRegular),
                Err(BoundedReadError::Io(error))
                    if error.kind() == std::io::ErrorKind::NotFound =>
                {
                    Ok(())
                }
                Err(error) => Err(error),
            }
        }
        AtomicWriteExpectation::Missing(expected) => {
            match inspect_absent_path(root, path, ReadControl::default())? {
                Some(current) if expected.matches(&current) => Ok(()),
                _ => Err(BoundedReadError::SnapshotChanged),
            }
        }
        AtomicWriteExpectation::File(expected) => read_regular_file_expected(
            root,
            path,
            u64::MAX,
            0,
            ReadControl::default(),
            Some(*expected),
        )
        .map(|_| ()),
    }
}

fn open_relative_directory_nofollow(root: &Dir, relative: &Path) -> Result<Dir, BoundedReadError> {
    let mut directory = root.try_clone().map_err(BoundedReadError::Io)?;
    if relative.as_os_str().is_empty() {
        return Ok(directory);
    }
    for component in relative.components() {
        let Component::Normal(component) = component else {
            return Err(BoundedReadError::InvalidPath);
        };
        directory = directory
            .open_dir_nofollow(component)
            .map_err(classify_nofollow_open_error)?;
    }
    Ok(directory)
}

/// Read a tracked link's identity without traversing it or reading target bytes.
/// Internal targets must exist through ordinary no-follow repository paths.
#[cfg(unix)]
pub(crate) fn read_internal_symlink_with_capability(
    root: &RootCapability,
    path: &Path,
    max_bytes: u64,
    control: ReadControl<'_>,
) -> Result<Vec<u8>, BoundedReadError> {
    use std::os::unix::ffi::OsStrExt;
    control.check()?;
    root.verify()?;
    let relative = root.relative(path)?;
    let parent_relative = relative.parent().ok_or(BoundedReadError::InvalidPath)?;
    let name = relative.file_name().ok_or(BoundedReadError::InvalidPath)?;
    let parent = open_relative_directory_nofollow(&root.directory, parent_relative)?;
    let parent_identity = directory_identity(&parent)?;
    let metadata = parent
        .symlink_metadata(name)
        .map_err(BoundedReadError::Io)?;
    if !metadata.file_type().is_symlink() {
        return Err(BoundedReadError::NotRegular);
    }
    let before = stable_metadata_identity(&metadata).map_err(BoundedReadError::Io)?;
    if metadata.len() > max_bytes {
        return Err(BoundedReadError::TooLarge {
            size: metadata.len(),
            limit: max_bytes,
        });
    }
    let target = parent
        .read_link_contents(name)
        .map_err(BoundedReadError::Io)?;
    let bytes = target.as_os_str().as_bytes();
    if bytes.len() as u64 > max_bytes {
        return Err(BoundedReadError::TooLarge {
            size: bytes.len() as u64,
            limit: max_bytes,
        });
    }
    let mut resolved = parent_relative.to_path_buf();
    let mut components = target.components().peekable();
    while let Some(component) = components.next() {
        match component {
            Component::Normal(name) => {
                resolved.push(name);
                if components.peek().is_some() {
                    match inspect_path_kind_with_capability(
                        root,
                        &root.requested_root().join(&resolved),
                        control,
                    ) {
                        Ok(BoundedPathKind::Directory) => {}
                        Err(BoundedReadError::Interrupted) => {
                            return Err(BoundedReadError::Interrupted)
                        }
                        Err(BoundedReadError::DeadlineExceeded) => {
                            return Err(BoundedReadError::DeadlineExceeded)
                        }
                        Err(BoundedReadError::SnapshotChanged) => {
                            return Err(BoundedReadError::SnapshotChanged)
                        }
                        _ => return Err(BoundedReadError::NotRegular),
                    }
                }
            }
            Component::CurDir => {}
            Component::ParentDir if resolved.pop() => {}
            _ => return Err(BoundedReadError::OutsideRoot),
        }
    }
    if resolved.as_os_str().is_empty() {
        return Err(BoundedReadError::InvalidPath);
    }
    // Inspect the target independently, never by opening the symbolic link.
    match inspect_path_kind_with_capability(root, &root.requested_root().join(resolved), control) {
        Ok(BoundedPathKind::RegularFile | BoundedPathKind::Directory) => {}
        Err(BoundedReadError::Interrupted) => return Err(BoundedReadError::Interrupted),
        Err(BoundedReadError::DeadlineExceeded) => return Err(BoundedReadError::DeadlineExceeded),
        Err(BoundedReadError::SnapshotChanged) => return Err(BoundedReadError::SnapshotChanged),
        _ => return Err(BoundedReadError::NotRegular),
    }
    control.check()?;
    let current_parent = open_relative_directory_nofollow(&root.directory, parent_relative)
        .map_err(|_| BoundedReadError::SnapshotChanged)?;
    let after = current_parent
        .symlink_metadata(name)
        .map_err(|_| BoundedReadError::SnapshotChanged)?;
    let current_target = current_parent
        .read_link_contents(name)
        .map_err(|_| BoundedReadError::SnapshotChanged)?;
    root.verify()?;
    control.check()?;
    if !directory_identity(&current_parent)?.same_object(parent_identity)
        || !after.file_type().is_symlink()
        || before != stable_metadata_identity(&after).map_err(BoundedReadError::Io)?
        || current_target != target
    {
        return Err(BoundedReadError::SnapshotChanged);
    }
    Ok(bytes.to_vec())
}

#[cfg(not(unix))]
pub(crate) fn read_internal_symlink_with_capability(
    _root: &RootCapability,
    _path: &Path,
    _max_bytes: u64,
    _control: ReadControl<'_>,
) -> Result<Vec<u8>, BoundedReadError> {
    Err(BoundedReadError::Io(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "verification symlink snapshots require Unix identity support",
    )))
}

pub(crate) fn inspect_path_kind_with_capability(
    root: &RootCapability,
    path: &Path,
    control: ReadControl<'_>,
) -> Result<BoundedPathKind, BoundedReadError> {
    match inspect_path_receipt_with_capability(root, path, control) {
        Ok(receipt) => Ok(receipt.kind),
        Err(BoundedReadError::NotRegular) => Ok(BoundedPathKind::Other),
        Err(error) => Err(error),
    }
}

/// Inspect one direct child without opening it on Unix. SQLite uses
/// process-scoped POSIX locks there, so opening and closing a second descriptor
/// for an active database can silently release the connection's locks. Windows
/// locks are handle-scoped, so use a no-follow handle to retain its stronger
/// stable file identity.
pub(crate) fn inspect_direct_regular_file_identity_with_capability(
    root: &RootCapability,
    path: &Path,
    control: ReadControl<'_>,
) -> Result<Option<StableFileIdentity>, BoundedReadError> {
    inspect_direct_file(root, path, control, 0)
}

pub(crate) fn validate_initializing_sidecar(
    root: &RootCapability,
    path: &Path,
    control: ReadControl<'_>,
) -> Result<(), BoundedReadError> {
    // Another SQLite connection can create the WAL and grow shared memory
    // in several steps. Require two matching reads without losing the first inode.
    inspect_direct_file(root, path, control, 8).map(|_| ())
}

fn inspect_direct_file(
    root: &RootCapability,
    path: &Path,
    control: ReadControl<'_>,
    extra_reads: usize,
) -> Result<Option<StableFileIdentity>, BoundedReadError> {
    control.check()?;
    root.verify()?;
    let relative = root.relative(path)?;
    let mut components = relative.components();
    let name = match (components.next(), components.next()) {
        (Some(Component::Normal(name)), None) => name,
        _ => return Err(BoundedReadError::InvalidPath),
    };
    #[cfg(not(windows))]
    let inspect = || match root.directory.symlink_metadata(name) {
        Ok(metadata) if metadata.file_type().is_file() => stable_metadata_identity(&metadata)
            .map(Some)
            .map_err(BoundedReadError::Io),
        Ok(_) => Err(BoundedReadError::NotRegular),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(BoundedReadError::Io(error)),
    };
    #[cfg(windows)]
    let inspect = || {
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        match root.directory.open_with(name, &options) {
            Ok(file) => {
                let file = file.into_std();
                let metadata = file.metadata().map_err(BoundedReadError::Io)?;
                if !metadata.file_type().is_file() {
                    return Err(BoundedReadError::NotRegular);
                }
                stable_file_identity(&file)
                    .map(Some)
                    .map_err(BoundedReadError::Io)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(classify_nofollow_open_error(error)),
        }
    };
    let read = || -> Result<_, BoundedReadError> {
        let identity = inspect()?;
        control.check()?;
        root.verify()?;
        Ok(identity)
    };
    let mut before = read()?;
    for _ in 0..=extra_reads {
        let after = read()?;
        if before == after {
            return Ok(after);
        }
        match (before, after) {
            (None, Some(_)) => {}
            (Some(a), Some(b)) if a.same_object(b) && a.attributes == b.attributes => {}
            _ => break,
        }
        before = after;
    }
    Err(BoundedReadError::SnapshotChanged)
}

pub(crate) fn inspect_path_receipt_with_capability(
    root: &RootCapability,
    path: &Path,
    control: ReadControl<'_>,
) -> Result<BoundedPathReceipt, BoundedReadError> {
    control.check()?;
    root.verify()?;
    let relative = root.relative(path)?;
    if let Ok(directory) = open_relative_directory_nofollow(&root.directory, &relative) {
        let identity = directory_identity(&directory)?;
        root.verify()?;
        return Ok(BoundedPathReceipt {
            kind: BoundedPathKind::Directory,
            identity,
        });
    }
    let file = match open_relative_nofollow(&root.directory, &relative) {
        Ok(file) => file,
        Err(BoundedReadError::NotRegular) => {
            return Err(BoundedReadError::NotRegular);
        }
        Err(error) => return Err(error),
    };
    let metadata = file.metadata().map_err(BoundedReadError::Io)?;
    let identity = stable_file_identity(&file).map_err(BoundedReadError::Io)?;
    root.verify()?;
    Ok(BoundedPathReceipt {
        kind: if metadata.file_type().is_file() {
            BoundedPathKind::RegularFile
        } else {
            BoundedPathKind::Other
        },
        identity,
    })
}

fn modified_millis(metadata: &std::fs::Metadata) -> i64 {
    // Second precision misses edits made within the same index-run second.
    metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// Read at most `read_limit` bytes while rejecting a file whose declared or
/// observed length exceeds `max_bytes`. `read_limit == max_bytes` is a complete
/// bounded read; a smaller value is useful for binary sniffing without a second
/// unbounded admission path.
pub(crate) fn read_regular_file(
    root: &Path,
    path: &Path,
    max_bytes: u64,
    read_limit: u64,
    control: ReadControl<'_>,
) -> Result<BoundedFile, BoundedReadError> {
    let root = RootCapability::open(root)?;
    read_regular_file_with_capability(&root, path, max_bytes, read_limit, control)
}

/// Resolve one explicitly selected file, then read it through a retained parent
/// capability. Final symlinks are resolved once for user convenience; the
/// resulting regular file and every parent are opened without following later
/// path substitutions.
pub(crate) fn read_selected_regular_file(
    path: &Path,
    max_bytes: u64,
    read_limit: u64,
    control: ReadControl<'_>,
) -> Result<(PathBuf, BoundedFile), BoundedReadError> {
    control.check()?;
    let resolved = path.canonicalize().map_err(BoundedReadError::Io)?;
    control.check()?;
    let parent = resolved.parent().ok_or(BoundedReadError::InvalidPath)?;
    let root = RootCapability::open(parent)?;
    let file = read_regular_file_with_capability(&root, &resolved, max_bytes, read_limit, control)?;
    Ok((resolved, file))
}

/// Read a path supplied by repository metadata, never relative to process cwd.
pub(crate) fn read_repository_file(
    root: &Path,
    relative: &Path,
    max_bytes: u64,
    read_limit: u64,
    control: ReadControl<'_>,
) -> Result<BoundedFile, BoundedReadError> {
    control.check()?;
    if relative.is_absolute() {
        return Err(BoundedReadError::InvalidPath);
    }
    let relative = relative_path(root, relative)?;
    let root = RootCapability::open(root)?;
    read_regular_file_with_capability(
        &root,
        &root.requested_root.join(relative),
        max_bytes,
        read_limit,
        control,
    )
}

/// The SHA-256 of a repository-relative file of any size, read in chunks
/// through the same no-follow path as [`read_repository_file`]. The deadline
/// and interrupt in `control` bound the work instead of a size cap.
pub(crate) fn hash_repository_file(
    root: &Path,
    relative: &Path,
    control: ReadControl<'_>,
) -> Result<String, BoundedReadError> {
    control.check()?;
    if relative.is_absolute() {
        return Err(BoundedReadError::InvalidPath);
    }
    let relative = relative_path(root, relative)?;
    let root = RootCapability::open(root)?;
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    copy_regular_file_with_capability(
        &root,
        &root.requested_root.join(relative),
        u64::MAX,
        control,
        None,
        &mut crate::hex::Sha256Writer {
            hasher: &mut hasher,
            inner: std::io::sink(),
        },
    )?;
    Ok(crate::hex::encode(&hasher.finalize()))
}

/// Read one optional repository-relative UTF-8 file through the bounded,
/// no-follow path. Missing files return `None`; unsafe paths, oversized files,
/// invalid UTF-8, and unstable snapshots return an error.
pub fn read_optional_repository_text(
    root: &Path,
    relative: &Path,
    max_bytes: u64,
) -> std::io::Result<Option<String>> {
    match read_repository_file(root, relative, max_bytes, max_bytes, ReadControl::default()) {
        Ok(file) => String::from_utf8(file.bytes).map(Some).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("repository file is not valid UTF-8: {}", relative.display()),
            )
        }),
        Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(BoundedReadError::Io(error)) => Err(error),
        Err(error) => Err(std::io::Error::other(error)),
    }
}

pub(crate) fn read_regular_file_with_capability(
    root: &RootCapability,
    path: &Path,
    max_bytes: u64,
    read_limit: u64,
    control: ReadControl<'_>,
) -> Result<BoundedFile, BoundedReadError> {
    read_regular_file_expected(root, path, max_bytes, read_limit, control, None)
}

pub(crate) fn read_regular_file_expected(
    root: &RootCapability,
    path: &Path,
    max_bytes: u64,
    read_limit: u64,
    control: ReadControl<'_>,
    expected_identity: Option<StableFileIdentity>,
) -> Result<BoundedFile, BoundedReadError> {
    read_regular_file_slice(
        root,
        path,
        max_bytes,
        read_limit,
        control,
        expected_identity,
        false,
    )
}

/// Read a bounded suffix with the same no-follow and stable-snapshot checks as
/// a full read. The caller must discard the first partial record.
pub(crate) fn read_regular_file_tail(
    root: &Path,
    path: &Path,
    max_bytes: u64,
    read_limit: u64,
    control: ReadControl<'_>,
) -> Result<BoundedFile, BoundedReadError> {
    let root = RootCapability::open(root)?;
    read_regular_file_slice(&root, path, max_bytes, read_limit, control, None, true)
}

#[allow(clippy::too_many_arguments)]
fn read_regular_file_slice(
    root: &RootCapability,
    path: &Path,
    max_bytes: u64,
    read_limit: u64,
    control: ReadControl<'_>,
    expected_identity: Option<StableFileIdentity>,
    tail: bool,
) -> Result<BoundedFile, BoundedReadError> {
    control.check()?;
    root.verify()?;
    let relative = root.relative(path)?;
    let mut file = open_relative_nofollow(&root.directory, &relative)?;
    let before = stable_file_identity(&file).map_err(BoundedReadError::Io)?;
    if expected_identity.is_some_and(|expected| expected != before) {
        return Err(BoundedReadError::SnapshotChanged);
    }
    let metadata = file.metadata().map_err(BoundedReadError::Io)?;
    if !metadata.file_type().is_file() {
        return Err(BoundedReadError::NotRegular);
    }
    if metadata.len() > max_bytes {
        return Err(BoundedReadError::TooLarge {
            size: metadata.len(),
            limit: max_bytes,
        });
    }

    let retained_limit = read_limit.min(max_bytes);
    if tail {
        file.seek(SeekFrom::Start(
            metadata.len().saturating_sub(retained_limit),
        ))
        .map_err(BoundedReadError::Io)?;
    }
    let capacity = usize::try_from(metadata.len().min(retained_limit)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    let mut buffer = [0_u8; READ_CHUNK_BYTES];
    while (bytes.len() as u64) < retained_limit {
        control.check()?;
        let remaining = usize::try_from(retained_limit - bytes.len() as u64)
            .unwrap_or(usize::MAX)
            .min(buffer.len());
        let count = file
            .read(&mut buffer[..remaining])
            .map_err(BoundedReadError::Io)?;
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    control.check()?;
    let after = stable_file_identity(&file).map_err(BoundedReadError::Io)?;
    // The file existed when opened. Disappearance or replacement now is a
    // changed snapshot, never an initially missing optional evidence file.
    let current = open_relative_nofollow(&root.directory, &relative)
        .map_err(|_| BoundedReadError::SnapshotChanged)?;
    let current_identity = stable_file_identity(&current).map_err(BoundedReadError::Io)?;
    root.verify()?;
    if before != after || after != current_identity {
        return Err(BoundedReadError::SnapshotChanged);
    }
    Ok(BoundedFile {
        bytes,
        declared_len: metadata.len(),
        modified_millis: modified_millis(&metadata),
        identity: after,
    })
}

pub(crate) fn copy_regular_file_with_capability(
    root: &RootCapability,
    path: &Path,
    max_bytes: u64,
    control: ReadControl<'_>,
    expected_identity: Option<StableFileIdentity>,
    destination: &mut dyn Write,
) -> Result<BoundedFile, BoundedReadError> {
    control.check()?;
    root.verify()?;
    let relative = root.relative(path)?;
    let mut file = open_relative_nofollow(&root.directory, &relative)?;
    let before = stable_file_identity(&file).map_err(BoundedReadError::Io)?;
    if expected_identity.is_some_and(|expected| expected != before) {
        return Err(BoundedReadError::SnapshotChanged);
    }
    let metadata = file.metadata().map_err(BoundedReadError::Io)?;
    if !metadata.file_type().is_file() {
        return Err(BoundedReadError::NotRegular);
    }
    if metadata.len() > max_bytes {
        return Err(BoundedReadError::TooLarge {
            size: metadata.len(),
            limit: max_bytes,
        });
    }
    let mut copied = 0_u64;
    let mut buffer = [0_u8; READ_CHUNK_BYTES];
    while copied < metadata.len() {
        control.check()?;
        let remaining = (metadata.len() - copied).min(buffer.len() as u64) as usize;
        let count = file
            .read(&mut buffer[..remaining])
            .map_err(BoundedReadError::Io)?;
        if count == 0 {
            return Err(BoundedReadError::SnapshotChanged);
        }
        destination
            .write_all(&buffer[..count])
            .map_err(BoundedReadError::Io)?;
        copied += count as u64;
        #[cfg(all(test, unix))]
        if copied == count as u64 && copied < metadata.len() {
            if let Some(notify) = AFTER_FIRST_COPY_CHUNK.get() {
                notify(path);
            }
        }
    }
    control.check()?;
    if file.read(&mut buffer[..1]).map_err(BoundedReadError::Io)? != 0 {
        return Err(BoundedReadError::SnapshotChanged);
    }
    control.check()?;
    let after = stable_file_identity(&file).map_err(BoundedReadError::Io)?;
    let current = open_relative_nofollow(&root.directory, &relative)
        .map_err(|_| BoundedReadError::SnapshotChanged)?;
    let current_identity = stable_file_identity(&current).map_err(BoundedReadError::Io)?;
    root.verify()?;
    if before != after || after != current_identity {
        return Err(BoundedReadError::SnapshotChanged);
    }
    Ok(BoundedFile {
        bytes: Vec::new(),
        declared_len: copied,
        modified_millis: modified_millis(&metadata),
        identity: after,
    })
}

/// Enumerate one repository-owned directory without following any path
/// component. The caller supplies the aggregate entry cap so a walk can share
/// one deterministic work limit across directories.
pub(crate) fn read_directory_names_with_capability(
    root: &RootCapability,
    path: &Path,
    remaining_entries: usize,
    control: ReadControl<'_>,
) -> Result<Vec<std::ffi::OsString>, BoundedReadError> {
    read_directory_receipt_with_capability(root, path, remaining_entries, control)
        .map(|receipt| receipt.names)
}

pub(crate) fn read_directory_receipt_with_capability(
    root: &RootCapability,
    path: &Path,
    remaining_entries: usize,
    control: ReadControl<'_>,
) -> Result<BoundedDirectoryReceipt, BoundedReadError> {
    control.check()?;
    root.verify()?;
    let relative = if path == root.requested_root || path == root.canonical_root {
        PathBuf::new()
    } else {
        root.relative(path)?
    };
    let directory = open_relative_directory_nofollow(&root.directory, &relative)?;
    let before = stable_file_identity(
        &directory
            .try_clone()
            .map_err(BoundedReadError::Io)?
            .into_std_file(),
    )
    .map_err(BoundedReadError::Io)?;
    let mut names = Vec::new();
    for entry in directory.entries().map_err(BoundedReadError::Io)? {
        control.check()?;
        if names.len() >= remaining_entries {
            return Err(BoundedReadError::TooLarge {
                size: names.len().saturating_add(1) as u64,
                limit: remaining_entries as u64,
            });
        }
        names.push(entry.map_err(BoundedReadError::Io)?.file_name());
    }
    names.sort();
    control.check()?;
    let after = stable_file_identity(
        &directory
            .try_clone()
            .map_err(BoundedReadError::Io)?
            .into_std_file(),
    )
    .map_err(BoundedReadError::Io)?;
    let current = open_relative_directory_nofollow(&root.directory, &relative)?;
    let current_identity = stable_file_identity(
        &current
            .try_clone()
            .map_err(BoundedReadError::Io)?
            .into_std_file(),
    )
    .map_err(BoundedReadError::Io)?;
    root.verify()?;
    if before != after || after != current_identity {
        return Err(BoundedReadError::SnapshotChanged);
    }
    Ok(BoundedDirectoryReceipt {
        names,
        identity: after,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializing_sidecar_can_appear_and_grow_while_snapshot_readers_stay_strict() {
        let directory = tempfile::tempdir().unwrap();
        let root = RootCapability::open(directory.path()).unwrap();
        let path = directory.path().join("index.db-shm");
        let step = std::cell::Cell::new(0);
        let advance = || {
            step.set(step.get() + 1);
            match step.get() {
                2 => std::fs::write(&path, [0; 3]).unwrap(),
                3 => std::fs::write(&path, [0; 12288]).unwrap(),
                _ => {}
            }
            false
        };
        let control = ReadControl {
            interrupted: Some(&advance),
            deadline: None,
        };
        validate_initializing_sidecar(&root, &path, control).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 12288);

        std::fs::remove_file(&path).unwrap();
        step.set(0);
        assert!(matches!(
            inspect_direct_regular_file_identity_with_capability(&root, &path, control),
            Err(BoundedReadError::SnapshotChanged)
        ));
    }

    #[test]
    fn initializing_sidecar_rejects_replacement_during_growth_and_bounds_churn() {
        let directory = tempfile::tempdir().unwrap();
        let root = RootCapability::open(directory.path()).unwrap();
        let path = directory.path().join("index.db-wal");
        std::fs::write(&path, []).unwrap();
        let step = std::cell::Cell::new(0);
        let replace = || {
            step.set(step.get() + 1);
            match step.get() {
                2 => std::fs::write(&path, "first").unwrap(),
                3 => {
                    std::fs::rename(&path, directory.path().join("previous")).unwrap();
                    std::fs::write(&path, "other").unwrap();
                }
                _ => {}
            }
            false
        };
        assert!(matches!(
            validate_initializing_sidecar(
                &root,
                &path,
                ReadControl {
                    interrupted: Some(&replace),
                    deadline: None
                }
            ),
            Err(BoundedReadError::SnapshotChanged)
        ));
        let grow = || {
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(b"x")
                .unwrap();
            assert!(std::fs::metadata(&path).unwrap().len() < 32);
            false
        };
        assert!(matches!(
            validate_initializing_sidecar(
                &root,
                &path,
                ReadControl {
                    interrupted: Some(&grow),
                    deadline: None
                }
            ),
            Err(BoundedReadError::SnapshotChanged)
        ));
    }

    #[test]
    fn repository_file_reads_reject_non_relative_metadata_paths() {
        let current = std::env::current_dir().unwrap();
        let root = tempfile::tempdir_in(&current).unwrap();
        let relative_root = root.path().strip_prefix(&current).unwrap();
        std::fs::write(root.path().join("file.txt"), b"safe").unwrap();
        let read =
            |path: &Path| read_repository_file(relative_root, path, 4, 4, ReadControl::default());
        assert_eq!(read(Path::new("./file.txt")).unwrap().bytes, b"safe");
        for path in ["", ".", "../file.txt", "sub/../../file.txt"] {
            assert!(matches!(
                read(Path::new(path)),
                Err(BoundedReadError::InvalidPath)
            ));
        }
        assert!(matches!(
            read(&root.path().join("file.txt")),
            Err(BoundedReadError::InvalidPath)
        ));
    }

    #[test]
    fn repository_paths_preserve_nul_safe_names_and_reject_aliases() {
        assert_eq!(
            normalize_repository_relative_path(Path::new("src/line\nbreak.rs")).unwrap(),
            "src/line\nbreak.rs"
        );
        for path in ["", ".", "../src/lib.rs", "/src/lib.rs"] {
            assert!(matches!(
                normalize_repository_relative_path(Path::new(path)),
                Err(BoundedReadError::InvalidPath)
            ));
        }
        #[cfg(unix)]
        assert!(matches!(
            normalize_repository_relative_path(Path::new("src\\lib.rs")),
            Err(BoundedReadError::InvalidPath)
        ));
    }

    #[test]
    fn bounded_reader_reads_regular_relative_file() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("src")).unwrap();
        std::fs::write(root.path().join("src/lib.rs"), b"fn main() {}\n").unwrap();
        let read = read_regular_file(
            root.path(),
            Path::new("src/lib.rs"),
            1024,
            1024,
            ReadControl::default(),
        )
        .unwrap();
        assert_eq!(read.bytes, b"fn main() {}\n");
    }

    #[test]
    fn initially_missing_file_remains_distinct_from_changed_snapshot() {
        let root = tempfile::tempdir().unwrap();
        for path in ["absent.txt", "absent/child.txt"] {
            assert!(matches!(
                read_regular_file(root.path(), Path::new(path), 4, 4, ReadControl::default()),
                Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn deletion_replacement_and_growth_during_reads_fail_closed() {
        use std::cell::Cell;
        for copying in [false, true] {
            for mutation in ["delete", "replace", "grow", "shrink", "symlink"] {
                let root = tempfile::tempdir().unwrap();
                let path = root.path().join("file.txt");
                std::fs::write(&path, b"safe").unwrap();
                let canonical_root = root.path().canonicalize().unwrap();
                let capability = RootCapability::open(&canonical_root).unwrap();
                assert_eq!(
                    capability.requested_root.as_os_str(),
                    capability.canonical_root.as_os_str()
                );
                let checks = Cell::new(0);
                let mutate_after_open = || {
                    checks.set(checks.get() + 1);
                    if checks.get() == 2 {
                        match mutation {
                            "delete" => std::fs::remove_file(&path).unwrap(),
                            "replace" => {
                                let replacement = root.path().join("replacement.txt");
                                std::fs::write(&replacement, b"evil").unwrap();
                                std::fs::rename(replacement, &path).unwrap();
                            }
                            "grow" => std::fs::write(&path, b"larger than the byte limit").unwrap(),
                            "shrink" => std::fs::write(&path, b"s").unwrap(),
                            "symlink" => {
                                std::fs::remove_file(&path).unwrap();
                                std::os::unix::fs::symlink("target.txt", &path).unwrap();
                            }
                            _ => unreachable!(),
                        }
                    }
                    false
                };
                let control = ReadControl {
                    interrupted: Some(&mutate_after_open),
                    deadline: None,
                };
                let mut destination = Vec::new();
                let result = if copying {
                    copy_regular_file_with_capability(
                        &capability,
                        Path::new("file.txt"),
                        4,
                        control,
                        None,
                        &mut destination,
                    )
                } else {
                    read_regular_file_with_capability(
                        &capability,
                        Path::new("file.txt"),
                        4,
                        4,
                        control,
                    )
                };
                assert!(
                    matches!(
                        result,
                        Err(BoundedReadError::SnapshotChanged | BoundedReadError::TooLarge { .. })
                    ),
                    "{mutation}, copying={copying}: {result:?}"
                );
                assert!(destination.len() <= 4);
            }
        }
    }

    #[test]
    fn streaming_copy_honors_controls_and_never_writes_past_its_original_extent() {
        use std::cell::Cell;
        for mode in ["cancel", "deadline", "grow", "shrink", "reopen", "success"] {
            let directory = tempfile::tempdir().unwrap();
            let canonical_root = directory.path().canonicalize().unwrap();
            let path = canonical_root.join("input");
            let bytes = vec![b'x'; READ_CHUNK_BYTES + 7];
            std::fs::write(&path, &bytes).unwrap();
            let root = RootCapability::open(&canonical_root).unwrap();
            assert_eq!(
                root.requested_root.as_os_str(),
                root.canonical_root.as_os_str()
            );
            let identity = read_regular_file_with_capability(
                &root,
                &path,
                bytes.len() as u64,
                0,
                ReadControl::default(),
            )
            .unwrap()
            .identity;
            if mode == "reopen" {
                let replacement = directory.path().join("replacement");
                std::fs::write(&replacement, &bytes).unwrap();
                std::fs::rename(replacement, &path).unwrap();
            }
            let checks = Cell::new(0);
            let interrupt = || {
                checks.set(checks.get() + 1);
                if checks.get() == 3 {
                    match mode {
                        "grow" => std::fs::write(&path, vec![b'y'; bytes.len() + READ_CHUNK_BYTES])
                            .unwrap(),
                        "shrink" => std::fs::File::create(&path).unwrap().set_len(0).unwrap(),
                        _ => (),
                    }
                }
                mode == "cancel" && checks.get() == 3
            };
            let control = ReadControl {
                interrupted: Some(&interrupt),
                deadline: (mode == "deadline").then(Instant::now),
            };
            let mut destination = Vec::new();
            let result = copy_regular_file_with_capability(
                &root,
                &path,
                bytes.len() as u64 + 1024 * 1024,
                control,
                Some(identity),
                &mut destination,
            );
            assert!(destination.len() <= bytes.len(), "{mode}");
            match mode {
                "cancel" => assert!(matches!(result, Err(BoundedReadError::Interrupted))),
                "deadline" => assert!(matches!(result, Err(BoundedReadError::DeadlineExceeded))),
                "grow" | "shrink" | "reopen" => {
                    assert!(matches!(result, Err(BoundedReadError::SnapshotChanged)))
                }
                "success" => {
                    assert!(result.unwrap().bytes.is_empty());
                    assert_eq!(destination, bytes);
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn a_relative_path_names_a_file_from_the_root_not_the_working_directory() {
        // Unit tests run in the crate directory, inside this root, so resolving
        // from the working directory would give `<crate>/src/lib.rs`.
        let current = std::env::current_dir().unwrap();
        let capability = RootCapability::open(current.parent().unwrap()).unwrap();
        assert_eq!(
            capability
                .repository_relative(Path::new("src/lib.rs"))
                .unwrap(),
            Path::new("src/lib.rs")
        );
    }

    #[cfg(unix)]
    #[test]
    fn lock_guard_drop_releases_before_inherited_descriptor_closes() {
        let temp = tempfile::tempdir().unwrap();
        let root = RootCapability::open(temp.path()).unwrap();
        for mode in ["blocking", "nonblocking", "existing"] {
            let path = temp.path().join(format!("{mode}.lock"));
            let owner = match mode {
                "blocking" => open_locked_regular_file_with_capability(&root, &path).unwrap(),
                "nonblocking" => try_locked_regular_file_with_capability(&root, &path).unwrap(),
                "existing" => {
                    std::fs::write(&path, b"").unwrap();
                    try_locked_existing_regular_file_with_capability(&root, &path)
                        .unwrap()
                        .unwrap()
                }
                _ => unreachable!(),
            };
            // A fork before exec holds the same open file description, even
            // when the descriptor is close-on-exec. Dup models that lifetime
            // deterministically without forking the threaded test harness.
            let inherited = owner.file.try_clone().unwrap();
            drop(owner);
            let acquired = try_locked_existing_regular_file_with_capability(&root, &path)
                .unwrap()
                .expect("guard drop must release while inherited descriptor remains open");
            drop(acquired);
            drop(inherited);
        }
    }

    #[cfg(unix)]
    #[test]
    fn existing_lock_probe_distinguishes_missing_busy_and_free_without_writing() {
        let temp = tempfile::tempdir().unwrap();
        let root = RootCapability::open(temp.path()).unwrap();
        let path = temp.path().join("owner.lock");
        assert!(matches!(
            try_locked_existing_regular_file_with_capability(&root, &path),
            Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound
        ));
        assert!(!path.exists());
        let owner = try_locked_regular_file_with_capability(&root, &path).unwrap();
        let before = std::fs::metadata(&path).unwrap();
        assert!(matches!(
            try_locked_regular_file_with_capability(&root, &path),
            Err(BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock
        ));
        assert!(
            try_locked_existing_regular_file_with_capability(&root, &path)
                .unwrap()
                .is_none()
        );
        drop(owner);
        let acquired = try_locked_existing_regular_file_with_capability(&root, &path)
            .unwrap()
            .unwrap();
        assert!(
            try_locked_existing_regular_file_with_capability(&root, &path)
                .unwrap()
                .is_none()
        );
        drop(acquired);
        let after = std::fs::metadata(&path).unwrap();
        assert_eq!(before.len(), after.len());
        assert_eq!(before.modified().unwrap(), after.modified().unwrap());
        assert!(std::fs::read(&path).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn existing_lock_probe_rejects_symlinks_special_files_and_replaced_parent() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("locks");
        std::fs::create_dir(&directory).unwrap();
        let root = RootCapability::open(&directory).unwrap();
        let outside = temp.path().join("outside");
        std::fs::write(&outside, b"unchanged").unwrap();
        let path = directory.join("owner.lock");
        symlink(&outside, &path).unwrap();
        assert!(try_locked_existing_regular_file_with_capability(&root, &path).is_err());
        assert_eq!(std::fs::read(&outside).unwrap(), b"unchanged");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(try_locked_existing_regular_file_with_capability(&root, &path).is_err());
        std::fs::remove_dir(&path).unwrap();
        std::fs::rename(&directory, temp.path().join("old-locks")).unwrap();
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(&path, b"").unwrap();
        assert!(matches!(
            try_locked_existing_regular_file_with_capability(&root, &path),
            Err(BoundedReadError::SnapshotChanged)
        ));
    }

    #[test]
    fn atomic_writer_replaces_regular_file_without_leaving_staging() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("state.json");
        std::fs::write(&path, b"old").unwrap();
        let capability = RootCapability::open(root.path()).unwrap();

        write_atomic_regular_file_with_capability(&capability, &path, b"new", true).unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert_eq!(
            std::fs::read_dir(root.path())
                .unwrap()
                .filter_map(Result::ok)
                .count(),
            1
        );
    }

    #[test]
    fn atomic_writer_creates_anchored_parent_and_rejects_outside_path() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(".mastermind/releases/task.md");
        write_atomic_regular_file(root.path(), &path, b"release", false).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"release");

        let outside = tempfile::tempdir().unwrap();
        assert!(matches!(
            write_atomic_regular_file(
                root.path(),
                &outside.path().join("escaped.md"),
                b"outside",
                false,
            ),
            Err(BoundedReadError::OutsideRoot)
        ));
        assert!(!outside.path().join("escaped.md").exists());
    }

    #[test]
    fn conditional_atomic_writer_preserves_concurrent_change() {
        let root = tempfile::tempdir().unwrap();
        let capability = RootCapability::open(root.path()).unwrap();
        let path = root.path().join("lessons.md");
        std::fs::write(&path, b"observed").unwrap();
        let observed = read_regular_file_with_capability(
            &capability,
            &path,
            1024,
            1024,
            ReadControl::default(),
        )
        .unwrap();
        std::fs::write(&path, b"reviewed concurrently").unwrap();

        assert!(matches!(
            write_atomic_regular_file_expected_with_capability(
                &capability,
                &path,
                b"stale merge",
                false,
                AtomicWriteExpectation::File(observed.identity),
            ),
            Err(BoundedReadError::SnapshotChanged)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), b"reviewed concurrently");

        std::fs::remove_file(&path).unwrap();
        let missing = inspect_absent_path(&capability, &path, ReadControl::default())
            .unwrap()
            .unwrap();
        std::fs::write(&path, b"created concurrently").unwrap();
        assert!(matches!(
            write_atomic_regular_file_expected_with_capability(
                &capability,
                &path,
                b"stale creation",
                false,
                AtomicWriteExpectation::Missing(missing),
            ),
            Err(BoundedReadError::SnapshotChanged)
        ));
        assert_eq!(std::fs::read(path).unwrap(), b"created concurrently");
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "android",
        windows
    ))]
    #[test]
    fn no_clobber_publication_cannot_replace_an_existing_name() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("generated.tmp");
        let target = root.path().join("concurrent.key");
        std::fs::write(&source, b"generated").unwrap();
        std::fs::write(&target, b"concurrent").unwrap();
        let capability = RootCapability::open(root.path()).unwrap();
        let parent = capability.directory.try_clone().unwrap();

        rename_file_noclobber(
            &parent,
            std::ffi::OsStr::new("generated.tmp"),
            std::ffi::OsStr::new("concurrent.key"),
        )
        .unwrap_err();

        assert_eq!(std::fs::read(target).unwrap(), b"concurrent");
        assert_eq!(std::fs::read(source).unwrap(), b"generated");

        let staging = root.path().join("staging");
        let active = root.path().join("active");
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(staging.join("payload"), b"new").unwrap();
        std::fs::create_dir(&active).unwrap();
        let error = capability
            .rename_child_directory_noclobber("staging".as_ref(), "active".as_ref())
            .unwrap_err();
        assert!(matches!(
            error,
            BoundedReadError::Io(error) if error.kind() == std::io::ErrorKind::AlreadyExists
        ));
        assert!(std::fs::read_dir(active).unwrap().next().is_none());
        assert_eq!(std::fs::read(staging.join("payload")).unwrap(), b"new");

        capability
            .rename_child_directory_noclobber("staging".as_ref(), "λ".as_ref())
            .unwrap();
        assert!(!staging.try_exists().unwrap());
        assert_eq!(
            std::fs::read(root.path().join("λ/payload")).unwrap(),
            b"new"
        );
    }

    #[cfg(unix)]
    #[test]
    fn atomic_writer_rejects_symlink_target() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim.json");
        std::fs::write(&victim, b"safe").unwrap();
        let path = root.path().join("state.json");
        symlink(&victim, &path).unwrap();
        let capability = RootCapability::open(root.path()).unwrap();

        assert!(matches!(
            write_atomic_regular_file_with_capability(&capability, &path, b"changed", true),
            Err(BoundedReadError::NotRegular)
        ));
        assert_eq!(std::fs::read(victim).unwrap(), b"safe");
    }

    #[cfg(unix)]
    #[test]
    fn ancestor_replacement_rejects_the_original_root_moved_into_a_new_parent() {
        let parent = tempfile::tempdir().unwrap();
        let parent_path = parent.path().canonicalize().unwrap();
        let ancestor = parent_path.join("ancestor");
        let root = ancestor.join("root");
        let moved = parent_path.join("moved");
        std::fs::create_dir_all(&root).unwrap();
        let capability = RootCapability::open(&root).unwrap();
        assert_eq!(
            capability.requested_root.as_os_str(),
            capability.canonical_root.as_os_str()
        );

        std::fs::rename(&ancestor, &moved).unwrap();
        std::fs::create_dir(&ancestor).unwrap();
        std::fs::rename(moved.join("root"), &root).unwrap();
        assert!(directory_identity(
            &open_absolute_directory_nofollow(&root.canonicalize().unwrap()).unwrap()
        )
        .unwrap()
        .same_object(capability.identity));
        assert!(matches!(
            capability.verify(),
            Err(BoundedReadError::SnapshotChanged)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn ancestor_symlink_substitution_and_root_directory_replacement_fail_closed() {
        for replace_ancestor in [false, true] {
            let parent = tempfile::tempdir().unwrap();
            let parent_path = parent.path().canonicalize().unwrap();
            let ancestor = parent_path.join("ancestor");
            let root = ancestor.join("root");
            let moved = parent_path.join("moved");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("safe.rs"), b"safe").unwrap();
            let capability = RootCapability::open(&root).unwrap();
            assert_eq!(
                capability.requested_root.as_os_str(),
                capability.canonical_root.as_os_str()
            );
            if replace_ancestor {
                std::fs::rename(&ancestor, &moved).unwrap();
                std::os::unix::fs::symlink(&moved, &ancestor).unwrap();
            } else {
                std::fs::rename(&root, &moved).unwrap();
                std::fs::create_dir(&root).unwrap();
                std::fs::write(root.join("safe.rs"), b"replacement").unwrap();
            }
            assert!(matches!(
                read_regular_file_with_capability(
                    &capability,
                    Path::new("safe.rs"),
                    1024,
                    1024,
                    ReadControl::default(),
                ),
                Err(BoundedReadError::SnapshotChanged)
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn alias_and_dot_dot_retargeting_reject_an_unchanged_canonical_chain() {
        for dot_dot in [false, true] {
            let parent = tempfile::tempdir().unwrap();
            let base = parent.path().canonicalize().unwrap();
            for side in ["original", "replacement"] {
                std::fs::create_dir_all(base.join(side).join("nested/root")).unwrap();
                std::fs::create_dir(base.join(side).join("root")).unwrap();
            }
            let alias = base.join("alias");
            std::os::unix::fs::symlink(base.join("original/nested"), &alias).unwrap();
            let requested = if dot_dot {
                alias.join("../root")
            } else {
                alias.join("root")
            };
            let capability = RootCapability::open(&requested).unwrap();
            assert_ne!(
                capability.requested_root.as_os_str(),
                capability.canonical_root.as_os_str()
            );
            capability.verify().unwrap();

            std::fs::remove_file(&alias).unwrap();
            std::os::unix::fs::symlink(base.join("replacement/nested"), &alias).unwrap();
            capability.ancestors.as_ref().unwrap().verify().unwrap();
            assert!(
                matches!(capability.verify(), Err(BoundedReadError::SnapshotChanged)),
                "dot_dot={dot_dot}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn noncanonical_slash_spellings_still_reject_root_replacement() {
        let parent = tempfile::tempdir().unwrap();
        let base = parent.path().canonicalize().unwrap();
        for leading in [false, true] {
            let root = base.join(if leading { "leading" } else { "trailing" });
            std::fs::create_dir(&root).unwrap();
            let spelling = if leading {
                format!("/{}", root.display())
            } else {
                format!("{}/", root.display())
            };
            let capability = RootCapability::open(Path::new(&spelling)).unwrap();
            if capability.requested_root.as_os_str() == capability.canonical_root.as_os_str() {
                continue;
            }
            assert_eq!(capability.requested_root, capability.canonical_root);
            capability.verify().unwrap();
            std::fs::rename(&root, base.join("moved")).unwrap();
            std::fs::create_dir(&root).unwrap();
            assert!(matches!(
                capability.verify(),
                Err(BoundedReadError::SnapshotChanged)
            ));
            std::fs::remove_dir_all(base.join("moved")).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn retained_root_descriptors_include_anchor_and_leaf_and_deeper_paths_fall_back() {
        let anchor = RootCapability::open(Path::new("/")).unwrap();
        assert!(anchor.ancestors.as_ref().unwrap().edges.is_empty());
        anchor.verify().unwrap();

        let parent = tempfile::tempdir().unwrap();
        let mut path = parent.path().canonicalize().unwrap();
        while path.components().count() < MAX_ROOT_DESCRIPTORS {
            path.push("d");
        }
        std::fs::create_dir_all(&path).unwrap();
        let bounded = RootCapability::open(&path).unwrap();
        assert_eq!(
            bounded.ancestors.as_ref().unwrap().edges.len() + 1,
            MAX_ROOT_DESCRIPTORS
        );
        bounded.verify().unwrap();

        let deep = path.join("deeper");
        std::fs::create_dir(&deep).unwrap();
        let fallback = RootCapability::open(&deep).unwrap();
        assert!(fallback.ancestors.is_none());
        std::fs::write(deep.join("file.txt"), b"fresh").unwrap();
        assert_eq!(
            read_regular_file_with_capability(
                &fallback,
                Path::new("file.txt"),
                5,
                5,
                ReadControl::default()
            )
            .unwrap()
            .bytes,
            b"fresh"
        );
        std::fs::rename(&deep, path.join("moved")).unwrap();
        std::fs::create_dir(&deep).unwrap();
        assert!(matches!(
            fallback.verify(),
            Err(BoundedReadError::SnapshotChanged)
        ));
        bounded.verify().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn retained_root_capabilities_release_descriptors_on_drop() {
        const CHILD: &str = "MMCG_ROOT_DESCRIPTOR_DROP_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let parent = tempfile::tempdir().unwrap();
            let path = parent.path().join("a/b/c");
            std::fs::create_dir_all(&path).unwrap();
            for _ in 0..256 {
                let root = RootCapability::open(&path).unwrap();
                root.verify().unwrap();
            }
            let deep = std::env::current_dir().unwrap();
            unsafe {
                let mut limit = std::mem::zeroed();
                assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
                limit.rlim_cur = limit.rlim_cur.min(32);
                assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
            }
            let root = RootCapability::open(&deep).unwrap();
            assert!(root.ancestors.is_none());
            assert_eq!(
                read_regular_file_with_capability(
                    &root,
                    Path::new("file.txt"),
                    4,
                    4,
                    ReadControl::default()
                )
                .unwrap()
                .bytes,
                b"safe"
            );
            return;
        }
        use std::os::unix::process::CommandExt;
        let parent = tempfile::tempdir().unwrap();
        let mut deep = parent.path().canonicalize().unwrap();
        while deep.components().count() < 40 {
            deep.push("d");
        }
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("file.txt"), b"safe").unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "bounded_fs::tests::retained_root_capabilities_release_descriptors_on_drop",
        ]);
        command.current_dir(deep).env(CHILD, "1");
        unsafe {
            command.pre_exec(|| {
                let mut limit = std::mem::zeroed();
                if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                limit.rlim_cur = limit.rlim_cur.min(128);
                if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        parent.close().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn root_replacement_with_symlink_fails_closed() {
        use std::os::unix::fs::symlink;

        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("root");
        let moved = parent.path().join("moved");
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("safe.rs"), b"safe").unwrap();
        std::fs::write(outside.path().join("safe.rs"), b"outside").unwrap();
        let capability = RootCapability::open(&root).unwrap();

        std::fs::rename(&root, &moved).unwrap();
        symlink(outside.path(), &root).unwrap();
        assert!(matches!(
            read_regular_file_with_capability(
                &capability,
                &root.join("safe.rs"),
                1024,
                1024,
                ReadControl::default(),
            ),
            Err(BoundedReadError::SnapshotChanged)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn internal_link_reader_preserves_text_and_rejects_unsafe_or_dangling_targets() {
        use std::os::unix::fs::symlink;
        let directory = tempfile::tempdir().unwrap();
        let root = RootCapability::open(directory.path()).unwrap();
        std::fs::create_dir(directory.path().join("sub")).unwrap();
        std::fs::write(directory.path().join("source"), "target bytes\n").unwrap();
        symlink(directory.path(), directory.path().join("jump")).unwrap();
        for (name, target, accepted) in [
            ("safe", "../source", true),
            ("escape", "../../outside", false),
            ("absolute", "/outside", false),
            ("dangling", "../absent", false),
            ("chained", "../jump/../source", false),
        ] {
            let path = directory.path().join("sub").join(name);
            symlink(target, &path).unwrap();
            let read =
                read_internal_symlink_with_capability(&root, &path, 4096, ReadControl::default());
            if accepted {
                assert_eq!(read.unwrap(), target.as_bytes());
            } else {
                assert!(read.is_err(), "{name}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn bounded_reader_rejects_symlink_components_and_special_files() {
        use std::os::unix::fs::{symlink, FileTypeExt};

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.rs"), b"secret").unwrap();
        symlink(outside.path(), root.path().join("linked")).unwrap();
        assert!(read_regular_file(
            root.path(),
            Path::new("linked/secret.rs"),
            1024,
            1024,
            ReadControl::default(),
        )
        .is_err());

        let fifo = root.path().join("pipe.rs");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        assert!(std::fs::symlink_metadata(&fifo)
            .unwrap()
            .file_type()
            .is_fifo());
        assert!(matches!(
            read_regular_file(
                root.path(),
                Path::new("pipe.rs"),
                1024,
                1024,
                ReadControl::default(),
            ),
            Err(BoundedReadError::NotRegular)
        ));
    }
}
