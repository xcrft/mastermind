//! Private immutable copies keep npm package replacement independent of running images.
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_SOURCE: u64 = 128 * 1024 * 1024;
const MAX_METADATA: u64 = 8192;
const MAX_ENTRIES: usize = 256;
const EXE: &str = if cfg!(windows) { "mmcg.exe" } else { "mmcg" };
pub const RETRY_EXIT: u8 = 75;

#[derive(Debug)]
struct Pruned;
impl std::fmt::Display for Pruned {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("runtime was pruned before admission")
    }
}
impl std::error::Error for Pruned {}
pub fn retryable(error: &(dyn std::error::Error + 'static)) -> bool {
    error.is::<Pruned>()
}
const KEY_ENV: &str = "MASTERMIND_RUNTIME_KEY";
const NONCE_ENV: &str = "MASTERMIND_RUNTIME_NONCE";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    package: String,
    version: String,
    #[serde(default)]
    expected_key: Option<String>,
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
struct Metadata {
    schema: u8,
    package: String,
    version: String,
    sha256: String,
    bytes: u64,
    created: u128,
}

#[derive(Serialize)]
struct Prepared {
    schema: u8,
    key: String,
    executable: PathBuf,
}

fn hex(bytes: &[u8]) -> String {
    crate::hex::encode(bytes)
}
fn valid_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}
fn identity(meta: &Metadata) -> String {
    hex(&Sha256::digest(format!(
        "{}\0{}\0{}",
        meta.package, meta.version, meta.sha256
    )))
}
fn valid_version(version: &str) -> bool {
    if version.is_empty() || version.len() > 128 {
        return false;
    }
    let identifier = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
    };
    let (release, build) = version
        .split_once('+')
        .map_or((version, None), |(left, right)| (left, Some(right)));
    if build.is_some_and(|value| !value.split('.').all(identifier)) {
        return false;
    }
    let (core, pre) = release
        .split_once('-')
        .map_or((release, None), |(left, right)| (left, Some(right)));
    let numeric = |value: &str| {
        !value.is_empty()
            && value.bytes().all(|c| c.is_ascii_digit())
            && (value.len() == 1 || !value.starts_with('0'))
    };
    if pre.is_some_and(|value| {
        !value.split('.').all(|part| {
            identifier(part) && (!part.bytes().all(|c| c.is_ascii_digit()) || numeric(part))
        })
    }) {
        return false;
    }
    let parts: Vec<_> = core.split('.').collect();
    parts.len() == 3 && parts.iter().all(|part| numeric(part))
}
fn cached_arch(package: &str, version: &str) -> Result<&'static str> {
    let platform = package
        .strip_prefix("@xcraftmind/mmcg-")
        .ok_or("invalid runtime package")?;
    if !valid_version(version) {
        return Err("invalid runtime package/version".into());
    }
    match (std::env::consts::OS, platform) {
        ("windows", "win32-x64-msvc")
        | ("macos", "darwin-x64")
        | ("linux", "linux-x64-gnu" | "linux-x64-musl") => Ok("x86_64"),
        ("windows", "win32-arm64-msvc")
        | ("macos", "darwin-arm64")
        | ("linux", "linux-arm64-gnu" | "linux-arm64-musl") => Ok("aarch64"),
        _ => Err("runtime package platform mismatch".into()),
    }
}

fn validate_identity(package: &str, version: &str) -> Result<()> {
    if cached_arch(package, version)? != std::env::consts::ARCH {
        return Err("runtime package platform mismatch".into());
    }
    Ok(())
}

#[cfg(unix)]
fn private(file: &File, _created: bool, strict: bool) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    let denied = if strict { 0o077 } else { 0o022 };
    if meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & denied != 0
        || (meta.is_file() && meta.nlink() != 1)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "runtime path must be privately owned",
        ));
    }
    #[cfg(target_os = "macos")]
    macos_acl(file)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_acl(file: &File) -> io::Result<()> {
    use std::ffi::c_void;
    use std::os::fd::AsRawFd;
    unsafe extern "C" {
        fn acl_get_fd_np(fd: i32, kind: i32) -> *mut c_void;
        fn acl_valid(acl: *mut c_void) -> i32;
        fn acl_free(acl: *mut c_void) -> i32;
        fn acl_get_entry(acl: *mut c_void, index: i32, entry: *mut *mut c_void) -> i32;
        fn acl_get_tag_type(entry: *mut c_void, tag: *mut i32) -> i32;
        fn acl_get_permset_mask_np(entry: *mut c_void, mask: *mut u64) -> i32;
    }
    struct Acl(*mut c_void);
    impl Drop for Acl {
        fn drop(&mut self) {
            // SAFETY: acl_get_fd_np returned this owned ACL allocation.
            if !self.0.is_null() {
                unsafe {
                    acl_free(self.0);
                }
            }
        }
    }
    // SAFETY: the live file owns this descriptor; 0x100 is Darwin ACL_TYPE_EXTENDED.
    let acl = Acl(unsafe { acl_get_fd_np(file.as_raw_fd(), 0x100) });
    if acl.0.is_null() {
        let error = io::Error::last_os_error();
        // Darwin reports a missing extended ACL as ENOENT on an open descriptor.
        return if error.raw_os_error() == Some(libc::ENOENT) {
            Ok(())
        } else {
            Err(error)
        };
    }
    if unsafe { acl_valid(acl.0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let unsafe_permissions =
        (1 << 2) | (1 << 4) | (1 << 5) | (1 << 6) | (1 << 8) | (1 << 10) | (1 << 12) | (1 << 13);
    for index in 0..=128 {
        let mut entry = std::ptr::null_mut();
        // Darwin returns -1/EINVAL at the end of a validated ACL, unlike Linux.
        if unsafe { acl_get_entry(acl.0, index, &mut entry) } != 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(libc::EINVAL) {
                Ok(())
            } else {
                Err(error)
            };
        }
        if index == 128 {
            return Err(io::Error::other("runtime ACL entry limit exceeded"));
        }
        let mut tag = 0;
        let mut mask = 0;
        // SAFETY: entry belongs to the validated live ACL; both outputs are writable.
        if unsafe { acl_get_tag_type(entry, &mut tag) } != 0
            || unsafe { acl_get_permset_mask_np(entry, &mut mask) } != 0
        {
            return Err(io::Error::last_os_error());
        }
        if !matches!(tag, 1 | 2) || (tag == 1 && mask & unsafe_permissions != 0) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "runtime path has an unsafe extended ACL",
            ));
        }
    }
    unreachable!()
}

#[cfg(windows)]
fn private(file: &File, created: bool, _strict: bool) -> io::Result<()> {
    windows_private::check(file, created, false)
}

pub(crate) fn check_directory(dir: &Dir, strict: bool) -> io::Result<()> {
    private(&dir.try_clone()?.into_std_file(), false, strict)
}

pub(crate) fn home_directory(home: &Path) -> Result<Dir> {
    let root = home
        .ancestors()
        .last()
        .ok_or("runtime home root unavailable")?;
    let mut directory = Dir::open_ambient_dir(root, cap_std::ambient_authority())?;
    fn trusted(directory: &Dir) -> Result<()> {
        let file = directory.try_clone()?.into_std_file();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = file.metadata()?;
            if ![0, unsafe { libc::geteuid() }].contains(&metadata.uid())
                || (metadata.mode() & 0o022 != 0 && metadata.mode() & 0o1000 == 0)
            {
                return Err("runtime home has an untrusted ancestor".into());
            }
            #[cfg(target_os = "macos")]
            macos_acl(&file)?;
        }
        #[cfg(windows)]
        windows_private::check(&file, false, true)?;
        Ok(())
    }
    trusted(&directory)?;
    for component in home.strip_prefix(root)?.components() {
        let std::path::Component::Normal(name) = component else {
            return Err("invalid runtime home ancestry".into());
        };
        directory = directory.open_dir_nofollow(name)?;
        trusted(&directory)?;
    }
    Ok(directory)
}

#[cfg(unix)]
fn create_file(dir: &Dir, name: &str, executable: bool) -> io::Result<File> {
    use cap_std::fs::OpenOptionsExt;
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No)
        .mode(if executable { 0o700 } else { 0o600 })
        .custom_flags(libc::O_NONBLOCK);
    Ok(dir.open_with(name, &options)?.into_std())
}

#[cfg(windows)]
fn create_file(dir: &Dir, name: &str, _executable: bool) -> io::Result<File> {
    windows_private::create(dir, name, false)
}

pub(crate) fn open_file(dir: &Dir, name: &str, create: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(create).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let (file, created) = if create {
        match create_file(dir, name, false) {
            Ok(file) => (file, true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                (dir.open_with(name, &options)?.into_std(), false)
            }
            Err(error) => return Err(error.into()),
        }
    } else {
        (dir.open_with(name, &options)?.into_std(), false)
    };
    if !file.metadata()?.is_file() {
        return Err("runtime entry is not a regular file".into());
    }
    private(&file, created, true)?;
    Ok(file)
}

pub(crate) fn directory(parent: &Dir, name: &str, strict: bool) -> Result<Dir> {
    #[cfg(unix)]
    let new_dir = {
        use cap_std::fs::{DirBuilder, DirBuilderExt};
        parent
            .create_dir_with(name, DirBuilder::new().mode(0o700))
            .and_then(|()| parent.open_dir_nofollow(name))
    };
    #[cfg(windows)]
    let new_dir = windows_private::create(parent, name, true).map(Dir::from_std_file);
    let (dir, created) = match new_dir {
        Ok(dir) => (dir, true),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            (parent.open_dir_nofollow(name)?, false)
        }
        Err(error) => return Err(error.into()),
    };
    private(&dir.try_clone()?.into_std_file(), created, strict)?;
    Ok(dir)
}

struct Cache {
    dir: Dir,
    path: PathBuf,
    capability: crate::bounded_fs::RootCapability,
}
impl Cache {
    fn open() -> Result<Self> {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .ok_or("runtime home unavailable")?;
        let home = PathBuf::from(home);
        if !home.is_absolute() {
            return Err("runtime home must be absolute".into());
        }
        let home = home.canonicalize()?;
        let home_dir = home_directory(&home)?;
        check_directory(&home_dir, false)?;
        let mastermind = directory(&home_dir, ".mastermind", false)?;
        let runtimes = directory(&mastermind, "runtimes", true)?;
        let dir = directory(&runtimes, "v1", true)?;
        let path = home.join(".mastermind/runtimes/v1");
        let capability = crate::bounded_fs::RootCapability::open(&path)?;
        let cache = Self {
            dir,
            path,
            capability,
        };
        cache.verify()?;
        Ok(cache)
    }
    fn verify(&self) -> Result<()> {
        self.capability.verify()?;
        let current = Dir::open_ambient_dir(&self.path, cap_std::ambient_authority())?;
        let retained =
            crate::bounded_fs::stable_file_identity(&self.dir.try_clone()?.into_std_file())?;
        let current = crate::bounded_fs::stable_file_identity(&current.into_std_file())?;
        if !retained.same_object(current) {
            return Err("runtime directory changed during admission".into());
        }
        Ok(())
    }
    fn admission(&self) -> Result<Lease> {
        self.verify()?;
        let file = open_file(&self.dir, ".admission", true)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Lease(file)),
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(error) => return Err(format!("runtime admission unavailable: {error}").into()),
            }
        }
    }
    fn entry(&self, key: &str) -> Result<Dir> {
        if !valid_key(key) {
            return Err("invalid runtime key".into());
        }
        self.verify()?;
        let dir = self.dir.open_dir_nofollow(key)?;
        check_directory(&dir, true)?;
        Ok(dir)
    }
    fn rename(&self, old: &str, new: &str) -> Result<()> {
        self.verify()?;
        self.capability.rename_child_directory_noclobber(
            std::ffi::OsStr::new(old),
            std::ffi::OsStr::new(new),
        )?;
        Ok(())
    }
}

pub struct Lease(File);
impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
pub(crate) fn read(dir: &Dir, name: &str, limit: u64) -> Result<Vec<u8>> {
    let file = open_file(dir, name, false)?;
    let before = crate::bounded_fs::stable_file_identity(&file)?;
    if file.metadata()?.len() > limit {
        return Err("runtime file exceeds size limit".into());
    }
    let mut bytes = Vec::new();
    (&file).take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit
        || before != crate::bounded_fs::stable_file_identity(&file)?
        || before != crate::bounded_fs::stable_file_identity(&open_file(dir, name, false)?)?
    {
        return Err("runtime file changed while reading".into());
    }
    Ok(bytes)
}
fn metadata(dir: &Dir, key: &str) -> Result<Metadata> {
    let meta: Metadata = serde_json::from_slice(&read(dir, "metadata.json", MAX_METADATA)?)?;
    if meta.schema != 1
        || !valid_key(&meta.sha256)
        || identity(&meta) != key
        || meta.bytes > MAX_SOURCE
    {
        return Err("runtime metadata identity mismatch".into());
    }
    Ok(meta)
}
fn verified(dir: &Dir, key: &str) -> Result<Metadata> {
    let meta = metadata(dir, key)?;
    validate_identity(&meta.package, &meta.version)?;
    let bytes = read(dir, EXE, MAX_SOURCE)?;
    if bytes.len() as u64 != meta.bytes || hex(&Sha256::digest(&bytes)) != meta.sha256 {
        return Err("runtime executable digest mismatch".into());
    }
    Ok(meta)
}
fn nonce() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)?;
    Ok(hex(&bytes))
}
fn write(dir: &Dir, name: &str, bytes: &[u8], executable: bool) -> Result<()> {
    let mut file = create_file(dir, name, executable)?;
    let result = private(&file, true, true)
        .and_then(|_| file.write_all(bytes))
        .and_then(|_| file.sync_all());
    if let Err(error) = result {
        drop(file);
        dir.remove_file(name)?;
        return Err(error.into());
    }
    Ok(())
}

pub(crate) fn replace_private_file(dir: &Dir, name: &str, bytes: &[u8]) -> Result<()> {
    let temp = nonce()?;
    write(dir, &temp, bytes, false)?;
    if let Err(error) = dir.rename(&temp, dir, name) {
        dir.remove_file(&temp)?;
        return Err(error.into());
    }
    Ok(())
}

fn scratch_name(name: &str) -> bool {
    name.strip_prefix(".staging-")
        .or_else(|| name.strip_prefix(".tombstone-"))
        .is_some_and(|suffix| {
            suffix.len() == 32
                && suffix
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        })
}
fn remove_staging(cache: &Cache, name: &str) -> Result<()> {
    if !scratch_name(name) {
        return Err("unrecognized runtime cleanup name".into());
    }
    let dir = cache.dir.open_dir_nofollow(name)?;
    check_directory(&dir, true)?;
    let mut names = Vec::new();
    for entry in dir.entries()?.take(5) {
        let entry = entry?;
        let name = entry.file_name();
        if ![EXE, "metadata.json", ".lease"]
            .iter()
            .any(|allowed| name == *allowed)
            || !entry.file_type()?.is_file()
        {
            return Err("runtime cleanup contains unexpected entries".into());
        }
        let text = name.to_str().ok_or("invalid runtime cleanup file name")?;
        let _verified_file = open_file(&dir, text, false)?;
        names.push(name);
    }
    for name in names {
        dir.remove_file(name)?;
    }
    drop(dir);
    cache.dir.remove_dir(name)?;
    Ok(())
}
fn prune(cache: &Cache) -> Result<()> {
    let mut groups: BTreeMap<String, Vec<(u128, String)>> = BTreeMap::new();
    let mut names = Vec::new();
    for entry in cache.dir.entries()?.take(MAX_ENTRIES + 1) {
        names.push(entry?.file_name());
    }
    if names.len() > MAX_ENTRIES {
        return Err("runtime cleanup entry limit reached".into());
    }
    for name in names {
        let name = name.to_str().ok_or("invalid runtime entry name")?;
        if name == ".admission" {
            continue;
        }
        if name.starts_with(".staging-") || name.starts_with(".tombstone-") {
            remove_staging(cache, name)?;
            continue;
        }
        let dir = cache.entry(name)?;
        let meta = metadata(&dir, name)?;
        cached_arch(&meta.package, &meta.version)?;
        let lease = open_file(&dir, ".lease", false)?;
        match lease.try_lock() {
            Ok(()) => {
                drop(Lease(lease));
                groups
                    .entry(meta.package)
                    .or_default()
                    .push((meta.created, name.to_owned()));
            }
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(error) => return Err(error.into()),
        }
    }
    for entries in groups.values_mut() {
        entries.sort_by(|a, b| b.cmp(a));
        for (_, key) in entries.iter().skip(2) {
            let dir = cache.entry(key)?;
            let lease = open_file(&dir, ".lease", false)?;
            match lease.try_lock() {
                Ok(()) => {
                    let lease = Lease(lease);
                    let tombstone = format!(".tombstone-{}", nonce()?);
                    drop(dir);
                    // Windows requires closed child handles for directory renames. The global
                    // admission lock prevents new lease holders after this exclusive probe.
                    drop(lease);
                    cache.rename(key, &tombstone).map_err(|error| {
                        format!("runtime prune rename {key} to {tombstone} failed: {error}")
                    })?;
                    remove_staging(cache, &tombstone)?;
                }
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}
fn prepare(request: Request) -> Result<Prepared> {
    validate_identity(&request.package, &request.version)?;
    let source = std::env::current_exe()?;
    let package_root = source
        .parent()
        .and_then(Path::parent)
        .ok_or("native package root unavailable")?;
    if source.file_name() != Some(std::ffi::OsStr::new(EXE)) {
        return Err("invalid native source name".into());
    }
    let capability = crate::bounded_fs::RootCapability::open(package_root)?;
    let control = crate::bounded_fs::ReadControl::default();
    let package = crate::bounded_fs::read_regular_file_with_capability(
        &capability,
        &package_root.join("package.json"),
        MAX_METADATA,
        MAX_METADATA,
        control,
    )?;
    let package: serde_json::Value = serde_json::from_slice(&package.bytes)?;
    if package["name"] != request.package || package["version"] != request.version {
        return Err("native source package changed".into());
    }
    let bytes = crate::bounded_fs::read_regular_file_with_capability(
        &capability,
        &source,
        MAX_SOURCE,
        MAX_SOURCE,
        control,
    )?
    .bytes;
    let after = crate::bounded_fs::read_regular_file_with_capability(
        &capability,
        &package_root.join("package.json"),
        MAX_METADATA,
        MAX_METADATA,
        control,
    )?;
    let after: serde_json::Value = serde_json::from_slice(&after.bytes)?;
    if package != after {
        return Err("native source metadata changed while reading".into());
    }
    let meta = Metadata {
        schema: 1,
        package: request.package,
        version: request.version,
        sha256: hex(&Sha256::digest(&bytes)),
        bytes: bytes.len() as u64,
        created: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    };
    let key = identity(&meta);
    if request.expected_key.is_some_and(|expected| expected != key) {
        return Err("native source changed before retry".into());
    }
    let cache = Cache::open()?;
    let _admission = cache.admission()?;
    match cache.entry(&key) {
        Ok(dir) => {
            metadata(&dir, &key)?;
        }
        Err(error)
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::NotFound) =>
        {
            let staging = format!(".staging-{}", nonce()?);
            let dir = directory(&cache.dir, &staging, true)?;
            let result = (|| {
                write(&dir, EXE, &bytes, true)?;
                write(&dir, ".lease", &[], false)?;
                write(&dir, "metadata.json", &serde_json::to_vec(&meta)?, false)
            })();
            drop(dir);
            let result = result.and_then(|()| cache.rename(&staging, &key));
            if result.is_err() {
                let _ = remove_staging(&cache, &staging);
            }
            result?;
        }
        Err(error) => return Err(error),
    }
    let selected = cache.entry(&key)?;
    let reservation = open_file(&selected, ".lease", false)?;
    reservation.try_lock_shared()?;
    let _reservation = Lease(reservation);
    if let Err(error) = prune(&cache) {
        eprintln!("Mastermind: runtime cleanup incomplete: {error}");
    }
    drop(_admission);
    verified(&selected, &key)?;
    Ok(Prepared {
        schema: 1,
        executable: cache.path.join(&key).join(EXE),
        key,
    })
}

/// The internal helper runs before command parsing and exits before cached execution starts.
pub fn prepare_cli() -> Result<()> {
    let mut bytes = Vec::new();
    io::stdin().take(MAX_METADATA + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_METADATA {
        return Err("runtime preparation request too large".into());
    }
    let response = prepare(serde_json::from_slice(&bytes)?)?;
    serde_json::to_writer(io::stdout().lock(), &response)?;
    Ok(())
}

/// Every descendant opens its own shared lease before command work or readiness.
pub fn admit() -> Result<Option<Lease>> {
    let Some(key) = std::env::var_os(KEY_ENV) else {
        return Ok(None);
    };
    let key = key.to_str().ok_or("invalid runtime key encoding")?;
    let cache = Cache::open()?;
    let _admission = cache.admission()?;
    let dir = cache.entry(key).map_err(|error| {
        if error
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            Box::new(Pruned) as Box<dyn std::error::Error>
        } else {
            error
        }
    })?;
    let executable = std::env::current_exe()?.canonicalize()?;
    if executable != cache.path.join(key).join(EXE) {
        return Err("runtime executable path mismatch".into());
    }
    let lease = open_file(&dir, ".lease", false)?;
    lease.try_lock_shared()?;
    let lease = Lease(lease);
    drop(_admission);
    verified(&dir, key)?;
    Ok(Some(lease))
}

pub fn startup(ready: bool) -> io::Result<()> {
    if let Ok(nonce) = std::env::var(NONCE_ENV) {
        if nonce.len() != 32 || !nonce.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(io::Error::other("invalid runtime nonce"));
        }
        let status = if ready { "READY" } else { "RETRY" };
        let mut stderr = io::stderr().lock();
        writeln!(stderr, "MMCG_RUNTIME/1 {nonce} {status}")?;
        stderr.flush()?;
        if ready {
            std::env::remove_var(NONCE_ENV);
        }
    }
    Ok(())
}

#[cfg(windows)]
mod windows_private {
    use cap_std::fs::Dir;
    use std::ffi::c_void;
    use std::fs::File;
    use std::io::{Error, ErrorKind, Result};
    use std::mem::{offset_of, size_of};
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::ptr::{addr_of, null_mut};
    use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
    use windows_sys::Wdk::Storage::FileSystem::{
        NtCreateFile, FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
        FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, LocalFree, RtlNtStatusToDosError, ERROR_INSUFFICIENT_BUFFER, GENERIC_ALL,
        GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, OBJ_CASE_INSENSITIVE, UNICODE_STRING,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        ConvertStringSidToSidW, GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        EqualSid, GetAce, GetSecurityDescriptorControl, GetTokenInformation, IsValidAcl,
        IsValidSid, IsWellKnownSid, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        PSID, SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, GetFileType, ReOpenFile, BY_HANDLE_FILE_INFORMATION, DELETE,
        FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_DELETE_CHILD, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA,
        FILE_WRITE_EA, READ_CONTROL, SYNCHRONIZE, WRITE_DAC, WRITE_OWNER,
    };
    use windows_sys::Win32::System::SystemServices::{
        ACCESS_ALLOWED_ACE_TYPE, ACCESS_DENIED_ACE_TYPE, MAXIMUM_ALLOWED,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    struct OwnedHandle(HANDLE);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: this wrapper owns one non-null, valid handle.
            unsafe { CloseHandle(self.0) };
        }
    }
    struct LocalAllocation(*mut c_void);
    impl Drop for LocalAllocation {
        fn drop(&mut self) {
            // SAFETY: the security APIs allocate these buffers with LocalAlloc.
            unsafe { LocalFree(self.0) };
        }
    }
    fn denied(message: &'static str) -> Error {
        Error::new(ErrorKind::PermissionDenied, message)
    }
    fn status(code: u32) -> Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(Error::from_raw_os_error(code as i32))
        }
    }
    fn inspect(handle: HANDLE) -> Result<BY_HANDLE_FILE_INFORMATION> {
        // SAFETY: the caller keeps the supplied file or owned handle alive.
        if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
            return Err(denied(
                "runtime cache object is not a disk file or directory",
            ));
        }
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: info is writable and correctly sized.
        if unsafe { GetFileInformationByHandle(handle, &mut info) } == 0 {
            return Err(Error::last_os_error());
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(denied("runtime cache object is a reparse point"));
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY == 0 && info.nNumberOfLinks != 1 {
            return Err(denied("runtime cache file has multiple hard links"));
        }
        Ok(info)
    }
    fn same_object(a: &BY_HANDLE_FILE_INFORMATION, b: &BY_HANDLE_FILE_INFORMATION) -> bool {
        a.dwVolumeSerialNumber == b.dwVolumeSerialNumber
            && a.nFileIndexHigh == b.nFileIndexHigh
            && a.nFileIndexLow == b.nFileIndexLow
    }
    fn trusted(sid: PSID, user: PSID, installer: Option<PSID>) -> bool {
        // SAFETY: all SIDs have been checked before this function is called.
        unsafe {
            EqualSid(sid, user) != 0
                || IsWellKnownSid(sid, WinLocalSystemSid) != 0
                || IsWellKnownSid(sid, WinBuiltinAdministratorsSid) != 0
                || installer.is_some_and(|installer| EqualSid(sid, installer) != 0)
        }
    }

    struct User(Vec<usize>);
    impl User {
        fn current() -> Result<Self> {
            let mut token = null_mut();
            // SAFETY: token is a writable output and GetCurrentProcess is a pseudo-handle.
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
                return Err(Error::last_os_error());
            }
            let token = OwnedHandle(token);
            let mut needed = 0;
            // SAFETY: a null buffer with zero length queries the required allocation size.
            let queried =
                unsafe { GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut needed) };
            if queried != 0
                || Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
                || needed < size_of::<TOKEN_USER>() as u32
                || needed > 16 * 1024
            {
                return Err(denied(
                    "cannot determine bounded runtime cache owner information",
                ));
            }
            // usize storage gives TOKEN_USER pointer alignment on both Windows architectures.
            let mut token_data = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
            let capacity = token_data.len() * size_of::<usize>();
            // SAFETY: token_data owns at least capacity writable, aligned bytes.
            if unsafe {
                GetTokenInformation(
                    token.0,
                    TokenUser,
                    token_data.as_mut_ptr().cast(),
                    capacity as u32,
                    &mut needed,
                )
            } == 0
            {
                return Err(Error::last_os_error());
            }

            let user = Self(token_data);
            if user.sid().is_null() || unsafe { IsValidSid(user.sid()) } == 0 {
                return Err(denied("runtime cache process owner SID is invalid"));
            }
            Ok(user)
        }

        fn sid(&self) -> PSID {
            // SAFETY: the successful TokenUser query initialized this aligned, retained buffer.
            unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
        }
    }

    fn descriptor(directory: bool) -> Result<LocalAllocation> {
        let owner = User::current()?;
        let user = owner.sid();
        let mut sid_text = null_mut();
        // SAFETY: user is valid, and sid_text receives a LocalAlloc allocation.
        if unsafe { ConvertSidToStringSidW(user, &mut sid_text) } == 0 {
            return Err(Error::last_os_error());
        }
        let sid_text = LocalAllocation(sid_text.cast());
        let wide = sid_text.0.cast::<u16>();
        let mut length = 0;
        // A Windows SID string is shorter than this fixed limit.
        while length < 256 && unsafe { *wide.add(length) } != 0 {
            length += 1;
        }
        if length == 256 {
            return Err(denied("runtime cache owner SID string is too long"));
        }
        // SAFETY: the conversion returned a terminated UTF-16 SID string.
        let sid = String::from_utf16(unsafe { std::slice::from_raw_parts(wide, length) })
            .map_err(|_| denied("runtime cache owner SID string is invalid"))?;
        let inherit = if directory { "OICI" } else { "" };
        let sddl: Vec<u16> = format!("D:P(A;{inherit};FA;;;{sid})")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut descriptor = null_mut();
        // SAFETY: sddl is terminated and descriptor receives a LocalAlloc allocation.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                null_mut(),
            )
        } == 0
        {
            return Err(Error::last_os_error());
        }
        Ok(LocalAllocation(descriptor))
    }

    // Setting an inheritable DACL after mkdir can race with a second helper creating
    // a child. Publish the object and its protected DACL in a single create operation.
    pub(super) fn create(parent: &Dir, name: &str, directory: bool) -> Result<File> {
        if matches!(name, "" | "." | "..")
            || name.len() > 255
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid runtime cache name",
            ));
        }
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        let bytes = (wide.len() * size_of::<u16>()) as u16;
        let component = UNICODE_STRING {
            Length: bytes,
            MaximumLength: bytes,
            Buffer: wide.as_mut_ptr(),
        };
        let security = descriptor(directory)?;
        let attributes = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: parent.as_raw_handle(),
            ObjectName: &component,
            Attributes: OBJ_CASE_INSENSITIVE,
            SecurityDescriptor: security.0.cast(),
            ..Default::default()
        };
        // Match cap-std's directory sharing mode so a retained parent cannot be moved.
        let (access, share, kind) = if directory {
            (
                FILE_GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                FILE_DIRECTORY_FILE,
            )
        } else {
            (
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                FILE_NON_DIRECTORY_FILE,
            )
        };
        let mut handle = null_mut();
        let mut iosb = IO_STATUS_BLOCK::default();
        // SAFETY: the parent handle, component and security descriptor outlive this synchronous call.
        let result = unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &attributes,
                &mut iosb,
                std::ptr::null(),
                0,
                share,
                FILE_CREATE,
                kind | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
                std::ptr::null(),
                0,
            )
        };
        if result < 0 {
            return Err(Error::from_raw_os_error(
                unsafe { RtlNtStatusToDosError(result) } as i32,
            ));
        }
        // SAFETY: FILE_CREATE returned a newly owned handle.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    /// Check existing objects without changing their permissions.
    pub(super) fn check(file: &File, created: bool, ancestor: bool) -> Result<()> {
        let original = file.as_raw_handle();
        let before = inspect(original)?;
        let access = READ_CONTROL | FILE_READ_ATTRIBUTES;
        let reopened = if before.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
            let name = UNICODE_STRING::default();
            let attributes = OBJECT_ATTRIBUTES {
                Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
                RootDirectory: original,
                ObjectName: &name,
                ..Default::default()
            };
            let mut reopened = null_mut();
            let mut status_block = IO_STATUS_BLOCK::default();
            // ReOpenFile rejects directories. An empty native name reopens this retained handle.
            let status = unsafe {
                NtCreateFile(
                    &mut reopened,
                    access | SYNCHRONIZE,
                    &attributes,
                    &mut status_block,
                    std::ptr::null(),
                    0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    FILE_OPEN,
                    FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
                    std::ptr::null(),
                    0,
                )
            };
            if status < 0 {
                let error =
                    Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32);
                return Err(Error::new(
                    error.kind(),
                    format!("reopen runtime directory for ACL inspection: {error}"),
                ));
            }
            reopened
        } else {
            // SAFETY: ReOpenFile reopens the existing file without resolving a path.
            unsafe {
                ReOpenFile(
                    original,
                    access,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                )
            }
        };
        if reopened == INVALID_HANDLE_VALUE || reopened.is_null() {
            let error = Error::last_os_error();
            return Err(Error::new(
                error.kind(),
                format!("reopen runtime object for ACL inspection: {error}"),
            ));
        }
        let reopened = OwnedHandle(reopened);
        if !same_object(&before, &inspect(reopened.0)?) {
            return Err(denied(
                "runtime cache object changed while reopening its handle",
            ));
        }

        let process_user = User::current()?;
        let user = process_user.sid();
        let installer = if ancestor {
            let sid: Vec<u16> = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let mut parsed = null_mut();
            // SAFETY: the exact TrustedInstaller SID is terminated; parsed receives owned storage.
            if unsafe { ConvertStringSidToSidW(sid.as_ptr(), &mut parsed) } == 0 {
                return Err(Error::last_os_error());
            }
            Some(LocalAllocation(parsed))
        } else {
            None
        };
        let installer_sid = installer.as_ref().map(|value| value.0);

        let mut owner = null_mut();
        let mut dacl: *mut ACL = null_mut();
        let mut descriptor = null_mut();
        // SAFETY: output pointers are writable and the handle has READ_CONTROL.
        status(unsafe {
            GetSecurityInfo(
                reopened.0,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut descriptor,
            )
        })?;
        let _descriptor = LocalAllocation(descriptor);
        if created {
            let mut control = 0;
            let mut revision = 0;
            // SAFETY: descriptor owns the security descriptor returned for this handle.
            if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) } == 0
            {
                return Err(Error::last_os_error());
            }
            if control & SE_DACL_PROTECTED == 0 {
                return Err(denied(
                    "new runtime cache DACL is not protected from inheritance",
                ));
            }
        }
        // SAFETY: GetSecurityInfo returned owner and DACL within the live descriptor.
        if owner.is_null()
            || unsafe { IsValidSid(owner) } == 0
            || !trusted(owner, user, installer_sid)
        {
            return Err(denied("runtime cache object has an untrusted owner"));
        }
        if dacl.is_null() || unsafe { IsValidAcl(dacl) } == 0 {
            return Err(denied("runtime cache object has a missing or invalid DACL"));
        }
        let mut forbidden = GENERIC_ALL
            | GENERIC_WRITE
            | MAXIMUM_ALLOWED
            | DELETE
            | WRITE_DAC
            | WRITE_OWNER
            | FILE_WRITE_EA
            | FILE_WRITE_ATTRIBUTES
            | FILE_DELETE_CHILD;
        if !ancestor {
            forbidden |= FILE_WRITE_DATA | FILE_APPEND_DATA;
        }
        // SAFETY: IsValidAcl checked this structure and its ACE boundaries.
        let ace_count = unsafe { (*dacl).AceCount } as u32;
        for index in 0..ace_count {
            let mut ace = null_mut();
            // SAFETY: GetAce bounds the index and returns a pointer inside the live ACL.
            if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
                return Err(Error::last_os_error());
            }
            let header = unsafe { &*ace.cast::<ACE_HEADER>() };
            // Ancestors cannot grant effective deletion; each existing child is checked separately.
            if ancestor && header.AceFlags & 0x08 != 0 {
                continue;
            }
            if header.AceType as u32 == ACCESS_DENIED_ACE_TYPE {
                continue;
            }
            if header.AceType as u32 != ACCESS_ALLOWED_ACE_TYPE {
                return Err(denied(
                    "runtime cache DACL contains an unsupported ACE type",
                ));
            }
            let sid_offset = offset_of!(ACCESS_ALLOWED_ACE, SidStart);
            if (header.AceSize as usize) < sid_offset + 8 {
                return Err(denied("runtime cache DACL contains a truncated ACE"));
            }
            let allowed = ace.cast::<ACCESS_ALLOWED_ACE>();
            // SAFETY: the validated ACE contains its fixed fields and SID header.
            let mask = unsafe { (*allowed).Mask };
            let sid = unsafe { addr_of!((*allowed).SidStart).cast_mut().cast::<c_void>() };
            let sid_bytes = sid.cast::<u8>();
            let sid_length = 8 + 4 * unsafe { *sid_bytes.add(1) } as usize;
            if sid_offset + sid_length > header.AceSize as usize || unsafe { IsValidSid(sid) } == 0
            {
                return Err(denied("runtime cache DACL contains an invalid SID"));
            }
            // Inherit-only grants also matter: a directory must not grant unsafe rights to children.
            if mask & forbidden != 0 && !trusted(sid, user, installer_sid) {
                return Err(denied(
                    "runtime cache DACL grants another principal write or delete access",
                ));
            }
        }
        if !same_object(&before, &inspect(original)?)
            || !same_object(&before, &inspect(reopened.0)?)
        {
            return Err(denied(
                "runtime cache object changed while checking permissions",
            ));
        }
        Ok(())
    }

    #[test]
    fn second_handle_sees_protected_permissions_immediately_after_creation() {
        let home = tempfile::tempdir().unwrap();
        let parent = Dir::open_ambient_dir(home.path(), cap_std::ambient_authority()).unwrap();
        let child = create(&parent, "runtimes", true).unwrap();
        let other = parent.open_dir("runtimes").unwrap();
        check(&other.into_std_file(), true, false).unwrap();
        let child = Dir::from_std_file(child);
        let _lock = create(&child, ".admission", false).unwrap();
        let other = child.open(".admission").unwrap();
        check(&other.into_std(), true, false).unwrap();
    }

    #[test]
    fn native_creation_rejects_paths_and_alternate_streams() {
        let home = tempfile::tempdir().unwrap();
        let parent = Dir::open_ambient_dir(home.path(), cap_std::ambient_authority()).unwrap();
        for name in [
            "",
            ".",
            "..",
            r"..\other",
            "dir/file",
            "file:stream",
            "a\0b",
        ] {
            assert_eq!(
                create(&parent, name, false).unwrap_err().kind(),
                ErrorKind::InvalidInput
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::valid_version;
    #[test]
    fn package_versions_are_bounded_semver_without_path_components() {
        for version in ["5.1.0", "5.1.0-native-update-before.0", "5.1.0+build.2"] {
            assert!(valid_version(version));
        }
        for version in [
            "",
            "1",
            "01.2.3",
            "1.2.3-",
            "1.2.3-01",
            "1.2.3/a",
            "1.2.3+x+y",
            "1.2.3+.",
        ] {
            assert!(!valid_version(version));
        }
    }
}
