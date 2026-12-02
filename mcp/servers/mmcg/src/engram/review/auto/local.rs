//! State `engram accept --auto` keeps on this machine, under
//! `~/.mastermind/`, where nothing in a repository can write:
//!
//! - `engram-candidates/`: one empty file per lesson text the controller
//!   wrote here, named after a hash of the repository identity and the
//!   entry's review hash;
//! - `engram-review.key`: a random 32-byte key, readable only by the user;
//! - `engram-review-nonces/`: one file per packet `engram review-packet`
//!   issued and `accept --auto` has not used yet, holding its expiry.
//! - `engram-review.lock`: a persistent lock for nonce allocation and key recovery.
//!
//! The key authenticates a verdict as one that carries a token this binary
//! issued on this machine, for this repository, lesson text and nonce. It
//! does not keep out a process that runs as the user, which can read the
//! key or run `review-packet` itself.

use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use std::io::Write;
use std::path::{Path, PathBuf};

const CANDIDATES: &str = ".mastermind/engram-candidates";
const KEY: &str = ".mastermind/engram-review.key";
const NONCES: &str = ".mastermind/engram-review-nonces";
const LOCK: &str = ".mastermind/engram-review.lock";
const TOKEN_DOMAIN: &str = "mastermind/engram-review-token/v2";
/// Packets that may be open at once. Each holds a nonce file until it is
/// answered or expires, so this bounds the store. The planner opens one per
/// lesson it promotes.
pub(crate) const MAX_OPEN_NONCES: usize = 64;

/// The file in the Git common directory that holds this repository's
/// random identity. Nothing in a commit can write there, every worktree of
/// the repository shares it, and a clone gets its own.
const REPO_ID: &str = "mastermind-engram-repo-id";

/// The repository's identity: a random 32-byte id kept in its Git common
/// directory and created on first use. It is not the path, so the identity
/// holds when the repository is moved or reached through a symlink, and a
/// fresh clone of the same history is another repository. Outside Git there
/// is no identity, and automatic acceptance is refused.
pub(crate) fn repo_identity(repo_root: &Path) -> Option<String> {
    let output = crate::git::run_bounded_git_controlled(
        repo_root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        None,
        4096,
        None,
        None,
    )
    .ok()
    .filter(|output| output.success)?;
    let common = String::from_utf8(output.stdout).ok()?;
    let common = std::fs::canonicalize(common.trim_end_matches(['\n', '\r'])).ok()?;
    if !std::fs::symlink_metadata(&common).ok()?.is_dir() {
        return None;
    }
    let path = common.join(REPO_ID);
    if let Some(id) = read_repo_id(&path) {
        return Some(id);
    }
    let mut id = [0_u8; 32];
    getrandom::fill(&mut id).ok()?;
    let staged = common.join(format!("{REPO_ID}.{}", crate::hex::encode(&id[..8])));
    let mut file = private_file(&staged).ok()?;
    let written = file
        .write_all(crate::hex::encode(&id).as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    // Linked whole, and only if no other process got there first.
    let linked = written.and_then(|()| std::fs::hard_link(&staged, &path));
    let _ = std::fs::remove_file(&staged);
    if let Err(error) = linked {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return None;
        }
    }
    read_repo_id(&path)
}

fn read_repo_id(path: &Path) -> Option<String> {
    if !std::fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    crate::hex::is_lower(text, 64).then(|| text.to_owned())
}

fn joined(parts: &[&str]) -> String {
    parts.join("\0")
}

fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)?;
    if std::fs::symlink_metadata(dir)?.is_dir() {
        Ok(())
    } else {
        Err(std::io::Error::other("not a directory"))
    }
}

fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// The record of lesson texts the controller wrote on this machine, each
/// named by repository and review hash. The review hash covers the id,
/// kind, lesson, task, anchors, triggers, strength and dates, so any edit
/// the controller did not make, such as one that arrived in a commit,
/// leaves the entry with no record.
pub(crate) struct Provenance {
    dir: Option<PathBuf>,
}

impl Provenance {
    pub(crate) fn under(home: Option<&Path>) -> Self {
        Self {
            dir: home.map(|home| home.join(CANDIDATES)),
        }
    }

    fn name(repo: &str, review_hash: &str) -> String {
        crate::hex::sha256(joined(&[
            "mastermind/engram-candidate/v2",
            repo,
            review_hash,
        ]))
    }

    /// Record a text the controller just wrote. Only local writers call
    /// this, through `carry_provenance`.
    pub(crate) fn record(&self, repo: &str, review_hash: &str) -> std::io::Result<()> {
        let dir = self
            .dir
            .as_ref()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no home"))?;
        private_dir(dir)?;
        match private_file(&dir.join(Self::name(repo, review_hash))) {
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            other => other.map(drop),
        }
    }

    /// Forget a text the controller has since replaced.
    pub(crate) fn forget(&self, repo: &str, review_hash: &str) {
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_file(dir.join(Self::name(repo, review_hash)));
        }
    }

    pub(crate) fn contains(&self, repo: &str, review_hash: &str) -> bool {
        self.dir.as_ref().is_some_and(|dir| {
            std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir())
                && std::fs::symlink_metadata(dir.join(Self::name(repo, review_hash)))
                    .is_ok_and(|meta| meta.is_file())
        })
    }
}

/// What a token binds.
pub(crate) struct Binding<'a> {
    pub gate: &'a str,
    pub repo: &'a str,
    pub id: &'a str,
    pub review_hash: &'a str,
    pub nonce: &'a str,
    pub expires: u64,
}

impl Binding<'_> {
    fn message(&self) -> String {
        joined(&[
            TOKEN_DOMAIN,
            self.gate,
            self.repo,
            self.id,
            self.review_hash,
            self.nonce,
            &self.expires.to_string(),
        ])
    }
}

/// The review key and nonce store under one home.
pub(crate) struct Seal {
    home: Option<PathBuf>,
}

impl Seal {
    pub(crate) fn under(home: Option<&Path>) -> Self {
        Self {
            home: home.map(Path::to_path_buf),
        }
    }

    fn home(&self) -> std::io::Result<&Path> {
        self.home
            .as_deref()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no home"))
    }

    fn read_key(&self) -> Option<Vec<u8>> {
        let text = std::fs::read_to_string(self.home().ok()?.join(KEY)).ok()?;
        let text = text.trim();
        crate::hex::is_lower(text, 64).then(|| decode(text))?
    }

    fn lock(&self) -> std::io::Result<crate::bounded_fs::StableFileLock> {
        let home = self.home()?;
        private_dir(&home.join(".mastermind"))?;
        let (root, path) = crate::bounded_fs::prepare_file_target(&home.join(LOCK))
            .map_err(std::io::Error::other)?;
        crate::bounded_fs::try_locked_regular_file_with_capability(&root, &path).map_err(|error| {
            match error {
                crate::bounded_fs::BoundedReadError::Io(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock =>
                {
                    std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "engram review state is busy",
                    )
                }
                other => std::io::Error::other(other),
            }
        })
    }

    fn key(&self) -> std::io::Result<Vec<u8>> {
        if let Some(key) = self.read_key() {
            return Ok(key);
        }
        #[cfg(test)]
        BEFORE_KEY_LOCK.with(|hook| {
            let hook = hook.borrow_mut().take();
            if let Some(hook) = hook {
                hook();
            }
        });
        let _lock = self.lock()?;
        if let Some(key) = self.read_key() {
            return Ok(key);
        }
        let home = self.home()?;
        private_dir(&home.join(".mastermind"))?;
        let mut key = [0_u8; 32];
        getrandom::fill(&mut key).map_err(|error| std::io::Error::other(error.to_string()))?;
        let target = home.join(KEY);
        // An empty or short file is what a writer that died left. Remove it.
        if std::fs::symlink_metadata(&target).is_ok_and(|meta| meta.is_file()) {
            let _ = std::fs::remove_file(&target);
        }
        let staged = home.join(format!(
            ".mastermind/engram-review.key.{}",
            crate::hex::encode(&key[..8])
        ));
        let mut file = private_file(&staged)?;
        let written = file
            .write_all(crate::hex::encode(&key).as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        // Whole or absent: the link fails if another process got there first.
        let linked = written.and_then(|()| std::fs::hard_link(&staged, &target));
        let _ = std::fs::remove_file(&staged);
        match linked {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        self.read_key()
            .ok_or_else(|| std::io::Error::other("the review key is unreadable"))
    }

    fn mac(key: &[u8], binding: &Binding<'_>) -> Hmac<Sha256> {
        let mut mac =
            <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC takes a key of any length");
        mac.update(binding.message().as_bytes());
        mac
    }

    /// A fresh nonce, recorded with `expires`, for a packet that will carry
    /// `token(binding)`. Expired nonces are removed on the way.
    pub(crate) fn issue_nonce(&self, now: u64, expires: u64) -> std::io::Result<String> {
        let _lock = self.lock()?;
        let dir = self.home()?.join(NONCES);
        private_dir(&dir)?;
        let mut open = 0;
        {
            let entries = std::fs::read_dir(&dir)?;
            for entry in entries {
                let entry = entry?;
                let expired = std::fs::read_to_string(entry.path())
                    .ok()
                    .and_then(|text| text.trim().parse::<u64>().ok())
                    .map(|expires| expires <= now);
                // A file with no expiry yet is another issuer between create
                // and write. Only an old one is a leftover.
                let stale = expired.unwrap_or_else(|| {
                    entry
                        .metadata()
                        .and_then(|meta| meta.modified())
                        .ok()
                        .and_then(|modified| modified.elapsed().ok())
                        .is_none_or(|age| age.as_secs() > 60)
                });
                if !stale || std::fs::remove_file(entry.path()).is_err() {
                    open += 1;
                }
            }
        }
        if open >= MAX_OPEN_NONCES {
            return Err(std::io::Error::other(format!(
                "{open} review packets are open, at most {MAX_OPEN_NONCES}"
            )));
        }
        let mut nonce = [0_u8; 16];
        getrandom::fill(&mut nonce).map_err(|error| std::io::Error::other(error.to_string()))?;
        let nonce = crate::hex::encode(&nonce);
        let path = dir.join(&nonce);
        let mut file = private_file(&path)?;
        let written = file
            .write_all(expires.to_string().as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = written {
            return match std::fs::remove_file(&path) {
                Ok(()) => Err(error),
                Err(cleanup) => Err(std::io::Error::other(format!(
                    "{error}; nonce_cleanup_failed: {cleanup}"
                ))),
            };
        }
        Ok(nonce)
    }

    pub(crate) fn discard_nonce(&self, nonce: &str) -> std::io::Result<()> {
        std::fs::remove_file(self.home()?.join(NONCES).join(nonce))
    }

    pub(crate) fn token(&self, binding: &Binding<'_>) -> std::io::Result<String> {
        let key = self.key()?;
        Ok(crate::hex::encode(
            &Self::mac(&key, binding).finalize().into_bytes(),
        ))
    }

    /// Check `token` and use up its nonce. The nonce is removed whenever the
    /// token is valid, whatever the verdict says, so a packet answers once.
    pub(crate) fn redeem(
        &self,
        binding: &Binding<'_>,
        token: &str,
        now: u64,
    ) -> Result<(), &'static str> {
        if binding.expires <= now {
            return Err("verdict_expired");
        }
        let key = self.read_key().ok_or("verdict_unauthenticated")?;
        if !crate::hex::is_lower(token, 64)
            || Self::mac(&key, binding)
                .verify_slice(&decode(token).unwrap_or_default())
                .is_err()
        {
            return Err("verdict_unauthenticated");
        }
        if !crate::hex::is_lower(binding.nonce, 32) {
            return Err("verdict_unauthenticated");
        }
        let path = self
            .home()
            .map_err(|_| "verdict_unauthenticated")?
            .join(NONCES)
            .join(binding.nonce);
        let recorded = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok());
        if recorded != Some(binding.expires) {
            return Err("verdict_unauthenticated");
        }
        std::fs::remove_file(&path).map_err(|_| "verdict_unauthenticated")
    }
}

#[cfg(test)]
thread_local! {
    static BEFORE_KEY_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const {
        std::cell::RefCell::new(None)
    };
}

fn decode(text: &str) -> Option<Vec<u8>> {
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding<'a>(nonce: &'a str, expires: u64) -> Binding<'a> {
        Binding {
            gate: "gate",
            repo: "repo",
            id: "lesson-a",
            review_hash: "hash",
            nonce,
            expires,
        }
    }

    #[test]
    fn the_token_covers_every_bound_field() {
        let home = tempfile::tempdir().unwrap();
        let seal = Seal::under(Some(home.path()));
        let token = |b: &Binding<'_>| seal.token(b).unwrap();
        let base = token(&binding("n", 10));
        let changed: [Binding<'_>; 6] = [
            Binding {
                gate: "other",
                ..binding("n", 10)
            },
            Binding {
                repo: "other",
                ..binding("n", 10)
            },
            Binding {
                id: "other",
                ..binding("n", 10)
            },
            Binding {
                review_hash: "other",
                ..binding("n", 10)
            },
            binding("m", 10),
            binding("n", 11),
        ];
        for other in &changed {
            assert_ne!(token(other), base, "{}", other.message());
        }
        // Another machine's key gives another token for the same binding.
        let elsewhere = tempfile::tempdir().unwrap();
        assert_ne!(
            Seal::under(Some(elsewhere.path()))
                .token(&binding("n", 10))
                .unwrap(),
            base
        );
    }

    #[test]
    fn a_nonce_redeems_only_with_the_expiry_it_was_issued_with() {
        let home = tempfile::tempdir().unwrap();
        let seal = Seal::under(Some(home.path()));
        let nonce = seal.issue_nonce(100, 200).unwrap();
        // A token for a later expiry, as a key holder could mint, still
        // fails while the stored expiry differs.
        let later = binding(&nonce, 300);
        let token = seal.token(&later).unwrap();
        assert_eq!(
            seal.redeem(&later, &token, 150),
            Err("verdict_unauthenticated")
        );
        let issued = binding(&nonce, 200);
        let token = seal.token(&issued).unwrap();
        assert_eq!(seal.redeem(&issued, &token, 150), Ok(()));
        assert_eq!(
            seal.redeem(&issued, &token, 150),
            Err("verdict_unauthenticated")
        );
    }

    #[test]
    fn open_packets_are_capped_until_one_expires_or_is_answered() {
        let home = tempfile::tempdir().unwrap();
        let seal = Seal::under(Some(home.path()));
        let nonces: Vec<String> = (0..MAX_OPEN_NONCES)
            .map(|_| seal.issue_nonce(100, 200).unwrap())
            .collect();
        assert!(seal.issue_nonce(100, 200).is_err());
        let answered = binding(&nonces[0], 200);
        let token = seal.token(&answered).unwrap();
        assert_eq!(seal.redeem(&answered, &token, 150), Ok(()));
        assert!(seal.issue_nonce(100, 200).is_ok());
        assert!(seal.issue_nonce(150, 300).is_err());
        // Once they expire, every slot is free again.
        assert!(seal.issue_nonce(200, 300).is_ok());
        let left = std::fs::read_dir(home.path().join(NONCES)).unwrap().count();
        assert_eq!(left, 1);
    }

    #[test]
    fn a_review_writer_holds_the_same_lock_for_nonce_and_key_changes() {
        let home = tempfile::tempdir().unwrap();
        let seal = Seal::under(Some(home.path()));
        let lock = seal.lock().unwrap();
        for error in [
            seal.issue_nonce(100, 200).unwrap_err(),
            seal.token(&binding("n", 200)).unwrap_err(),
        ] {
            assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
            assert_eq!(error.to_string(), "engram review state is busy");
        }
        assert!(!home.path().join(NONCES).exists());
        assert!(!home.path().join(KEY).exists());
        drop(lock);
        assert!(home.path().join(LOCK).is_file());
        let nonce = seal.issue_nonce(100, 200).unwrap();
        let token = seal.token(&binding(&nonce, 200)).unwrap();
        assert_eq!(seal.redeem(&binding(&nonce, 200), &token, 150), Ok(()));
    }

    #[test]
    fn concurrent_issuers_cannot_allocate_more_than_the_last_free_slot() {
        let home = tempfile::tempdir().unwrap();
        let seal = Seal::under(Some(home.path()));
        for _ in 0..MAX_OPEN_NONCES - 1 {
            seal.issue_nonce(100, 200).unwrap();
        }
        let start = std::sync::Arc::new(std::sync::Barrier::new(9));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let start = start.clone();
                let path = home.path().to_owned();
                std::thread::spawn(move || {
                    start.wait();
                    Seal::under(Some(&path)).issue_nonce(100, 200)
                })
            })
            .collect();
        start.wait();
        let successes = workers
            .into_iter()
            .map(|worker| worker.join().unwrap().is_ok())
            .filter(|success| *success)
            .count();
        assert_eq!(successes, 1);
        assert_eq!(
            std::fs::read_dir(home.path().join(NONCES)).unwrap().count(),
            MAX_OPEN_NONCES
        );
    }

    #[test]
    fn a_key_published_after_an_initial_miss_is_kept_with_its_token() {
        let home = tempfile::tempdir().unwrap();
        let seal = Seal::under(Some(home.path()));
        let nonce = seal.issue_nonce(100, 200).unwrap();
        let first = std::rc::Rc::new(std::cell::RefCell::new(None));
        let published = first.clone();
        let path = home.path().to_owned();
        let issued = nonce.clone();
        BEFORE_KEY_LOCK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let token = Seal::under(Some(&path))
                    .token(&binding(&issued, 200))
                    .unwrap();
                *published.borrow_mut() = Some(token);
            }));
        });
        let token = seal.token(&binding(&nonce, 200)).unwrap();
        let first = first.borrow().clone().unwrap();
        assert_eq!(token, first);
        assert_eq!(seal.redeem(&binding(&nonce, 200), &first, 150), Ok(()));
    }

    #[cfg(unix)]
    #[test]
    fn review_locks_reject_symlinks_without_touching_the_target() {
        let home = tempfile::tempdir().unwrap();
        let seal = Seal::under(Some(home.path()));
        private_dir(&home.path().join(".mastermind")).unwrap();
        let target = home.path().join("other");
        std::fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, home.path().join(LOCK)).unwrap();
        assert!(seal.issue_nonce(100, 200).is_err());
        assert!(seal.token(&binding("n", 200)).is_err());
        assert_eq!(std::fs::read_to_string(target).unwrap(), "keep");
        assert!(!home.path().join(KEY).exists());
        assert!(!home.path().join(NONCES).exists());
    }

    #[test]
    fn issuing_a_nonce_keeps_one_another_issuer_has_just_created() {
        let home = tempfile::tempdir().unwrap();
        let seal = Seal::under(Some(home.path()));
        let dir = home.path().join(NONCES);
        private_dir(&dir).unwrap();
        // `private_file` creates the file empty and the expiry is written
        // after. A second `review-packet` in that window must not take the
        // first packet's nonce for a stale one.
        let in_flight = dir.join("0".repeat(32));
        drop(private_file(&in_flight).unwrap());
        seal.issue_nonce(100, 200).unwrap();
        assert!(in_flight.exists(), "a nonce being written was removed");
    }

    #[test]
    fn a_key_file_left_empty_by_a_crashed_writer_does_not_disable_review() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".mastermind")).unwrap();
        std::fs::write(home.path().join(KEY), "").unwrap();
        let seal = Seal::under(Some(home.path()));
        assert!(seal.token(&binding("n", 10)).is_ok());
    }

    #[test]
    fn provenance_names_the_repository_and_the_lesson_hash() {
        let home = tempfile::tempdir().unwrap();
        let provenance = Provenance::under(Some(home.path()));
        provenance.record("repo", "hash-a").unwrap();
        assert!(provenance.contains("repo", "hash-a"));
        assert!(!provenance.contains("repo", "hash-b"));
        assert!(!provenance.contains("other", "hash-a"));
        provenance.forget("repo", "hash-a");
        assert!(!provenance.contains("repo", "hash-a"));
    }

    fn git_init(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn a_repository_identity_is_random_kept_in_git_and_not_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        git_init(&real);
        let id = repo_identity(&real).unwrap();
        assert_eq!(id.len(), 64);
        assert_eq!(repo_identity(&real.join(".")), Some(id.clone()));
        assert!(real.join(".git").join(REPO_ID).is_file());
        // Moved, it is the same repository.
        let moved = dir.path().join("moved");
        std::fs::rename(&real, &moved).unwrap();
        assert_eq!(repo_identity(&moved), Some(id.clone()));
        // A new repository at the old path is another one.
        git_init(&real);
        let other = repo_identity(&real).unwrap();
        assert_ne!(other, id);
        // Outside Git there is none.
        let plain = dir.path().join("plain");
        std::fs::create_dir(&plain).unwrap();
        if !crate::git::inside_work_tree(&plain) {
            assert_eq!(repo_identity(&plain), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_repository_has_its_identity() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        git_init(&real);
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        assert_eq!(repo_identity(&real), repo_identity(&alias));
        let other = dir.path().join("other");
        git_init(&other);
        assert_ne!(repo_identity(&real), repo_identity(&other));
    }
}
