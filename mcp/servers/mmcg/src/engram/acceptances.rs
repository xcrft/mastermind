//! The local record of which project lessons a person accepted.
//!
//! It lives under the user's home, in `~/.mastermind/engram-accepted/`, with
//! one empty file per accepted acceptance hash. Nothing in a repository can
//! write there, so a lesson committed as `active` is not served until someone
//! on this machine runs `engram accept` on its exact text. The record is per
//! user and per machine. It is keyed by the hash alone, so a lesson accepted
//! in one clone is also served in another clone or after the repository
//! moves, as long as the text is the same.

use std::path::{Path, PathBuf};

const DIRECTORY: &str = ".mastermind/engram-accepted";

pub(crate) struct Acceptances {
    dir: Option<PathBuf>,
}

impl Acceptances {
    /// The store under `home`. With no home nothing is accepted.
    pub(crate) fn under(home: Option<&Path>) -> Self {
        Self {
            dir: home.map(|home| home.join(DIRECTORY)),
        }
    }

    pub(crate) fn contains(&self, hash: &str) -> bool {
        let Some(dir) = &self.dir else {
            return false;
        };
        valid(hash)
            && std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir())
            && std::fs::symlink_metadata(dir.join(hash)).is_ok_and(|meta| meta.is_file())
    }

    /// Record `hash` as accepted. Only `engram accept` and `engram confirm`
    /// call this.
    pub(crate) fn record(&self, hash: &str) -> std::io::Result<()> {
        let dir = self.dir.as_ref().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "no home directory")
        })?;
        if !valid(hash) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not an acceptance hash",
            ));
        }
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
        if !std::fs::symlink_metadata(dir)?.is_dir() {
            return Err(std::io::Error::other(
                "the acceptance store is not a directory",
            ));
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(hash))
            .map(drop)
    }

    /// Drop `hash`, for example the hash an entry had before `confirm`.
    pub(crate) fn forget(&self, hash: &str) {
        if let (Some(dir), true) = (&self.dir, valid(hash)) {
            let _ = std::fs::remove_file(dir.join(hash));
        }
    }
}

fn valid(hash: &str) -> bool {
    crate::hex::is_lower(hash, 64)
}
