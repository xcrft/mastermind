//! `mastermind engram accept|reject|confirm`: a person's review of one
//! project lesson. Accept and confirm make text reach agents, so they ask on
//! a terminal and refuse to run without one unless `--assume-reviewed` says a
//! person already read the entry.

use mmcg::engram::review::{self, Action, Reviewer};
use mmcg::store::Store;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

pub struct Request {
    pub id: String,
    pub root: PathBuf,
    pub action: Action,
    pub by: Option<String>,
    pub assume_reviewed: bool,
}

pub fn dispatch(request: Request, index_path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let Request {
        id,
        root,
        action,
        by,
        assume_reviewed,
    } = request;
    if action != Action::Reject && !assume_reviewed {
        if !std::io::stdin().is_terminal() {
            return Err(
                "engram_review_needs_terminal: run it in a terminal, or pass \
                        --assume-reviewed after reading the entry"
                    .into(),
            );
        }
        let verb = if action == Action::Accept {
            "Accept"
        } else {
            "Confirm"
        };
        eprint!(
            "{}{verb} this lesson? [y/N] ",
            review::describe(&root, &id)?
        );
        std::io::stderr().flush()?;
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            return Err("engram_review_declined".into());
        }
    }
    let name = match action {
        Action::Accept => by
            .or_else(|| review::default_reviewer(&root))
            .ok_or("engram_reviewer_unknown: set git user.name or pass --by")?,
        _ => String::new(),
    };
    // Symbol anchors need the index. Without one they read as unchecked,
    // which a review does not treat as changed.
    let store = Store::open_read_only_for_root(index_path, &root).ok();
    let today = mmcg::lessons::ymd_from_unix(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs(),
    );
    let outcome = review::review(
        &root,
        store.as_ref(),
        &id,
        action,
        &Reviewer {
            name: &name,
            today: &today,
        },
    )?;
    println!("{}", serde_json::to_string_pretty(&outcome)?);
    Ok(())
}
