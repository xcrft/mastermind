//! `mastermind engram accept|reject|confirm|anchor|review-packet`: review of one project
//! lesson. Accept and confirm make text reach agents, so they ask on a
//! terminal and refuse to run without one. Unattended acceptance goes through
//! `accept --auto` and its gate. The question stops a script from accepting
//! by accident. It does not prove a person ran the command: an agent with a
//! shell can open a pseudo-terminal.

use mmcg::engram::review::{self, Action, Reviewer};
use mmcg::store::Store;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

pub struct Request {
    pub id: String,
    pub root: PathBuf,
    pub action: Action,
    pub by: Option<String>,
}

pub fn dispatch(request: Request, index_path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let Request {
        id,
        root,
        action,
        by,
    } = request;
    let mut expected = None;
    if action != Action::Reject {
        if !std::io::stdin().is_terminal() {
            return Err(
                "engram_review_needs_terminal: run it in a terminal, or use \
                        `engram accept --auto` with a reviewer verdict"
                    .into(),
            );
        }
        let verb = if action == Action::Accept {
            "Accept"
        } else {
            "Confirm"
        };
        expected = Some(review::describe(&root, &id)?);
        eprint!(
            "{}{verb} this lesson? [y/N] ",
            expected.as_ref().unwrap().text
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
    let home = mmcg::engram::default_home();
    let outcome = review::review(
        &root,
        store.as_ref(),
        home.as_deref(),
        &id,
        action,
        &Reviewer {
            name: &name,
            today: &today,
            expected: expected.as_ref(),
        },
    )?;
    println!("{}", serde_json::to_string_pretty(&outcome)?);
    Ok(())
}

/// `mastermind engram anchor <id> <target>`.
pub fn anchor(
    root: &Path,
    id: &str,
    target: &str,
    index_path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let store = Store::open_read_only_for_root(index_path, root).ok();
    let outcome = review::add_anchor(root, store.as_ref(), id, target)?;
    println!("{}", serde_json::to_string_pretty(&outcome)?);
    Ok(())
}

/// `mastermind engram lesson <id> <text>`.
pub fn lesson(root: &Path, id: &str, text: &str) -> Result<(), Box<dyn std::error::Error>> {
    let outcome = review::write_lesson(root, id, text)?;
    println!("{}", serde_json::to_string_pretty(&outcome)?);
    Ok(())
}

fn now() -> Result<u64, Box<dyn std::error::Error>> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs())
}

fn today() -> Result<String, Box<dyn std::error::Error>> {
    Ok(mmcg::lessons::ymd_from_unix(now()?))
}

/// `mastermind engram review-packet <id>`.
pub fn review_packet(
    root: &Path,
    id: &str,
    index_path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let store = Store::open_read_only_for_root(index_path, root).ok();
    let home = mmcg::engram::default_home();
    let packet = review::auto::review_packet(root, store.as_ref(), home.as_deref(), id, now()?)?;
    println!("{}", serde_json::to_string_pretty(&packet)?);
    Ok(())
}

/// `mastermind engram accept <id> --auto --verdict <file>`. Prints the
/// outcome and returns whether the lesson was accepted. No terminal is
/// needed: the gate and the verdict decide.
pub fn auto_accept(
    root: &Path,
    id: &str,
    verdict: &Path,
    index_path: &Path,
) -> Result<bool, Box<dyn std::error::Error>> {
    // One byte past the limit is enough for the gate to refuse it.
    let mut verdict_text = String::new();
    std::fs::File::open(verdict)
        .and_then(|file| {
            use std::io::Read;
            file.take(review::auto::VERDICT_MAX_BYTES as u64 + 1)
                .read_to_string(&mut verdict_text)
        })
        .map_err(|error| format!("engram_verdict_unreadable: {error}"))?;
    let store = Store::open_read_only_for_root(index_path, root).ok();
    let home = mmcg::engram::default_home();
    let outcome = review::auto::auto_accept(
        root,
        store.as_ref(),
        home.as_deref(),
        id,
        &verdict_text,
        &today()?,
        now()?,
    )?;
    println!("{}", serde_json::to_string_pretty(&outcome)?);
    Ok(outcome.accepted)
}
