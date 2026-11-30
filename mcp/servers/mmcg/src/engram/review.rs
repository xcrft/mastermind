//! Review edits a person makes to project engrams: accept, reject and confirm.
//!
//! These run from the CLI only. No MCP tool reaches them, so an agent can
//! propose a lesson but never make one `active`. Every edit goes through the
//! lessons lock and is parsed back before it is published, so a review can't
//! leave an entry that the reader would drop.

use super::{parse, pending, Anchor, AnchorChecker, AnchorStatus, Entry, Scope, MAX_STRENGTH};
use crate::store::Store;
use serde::Serialize;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// `candidate` to `active`, once the lesson has been written.
    Accept,
    /// `candidate` to `resolved`, recording that review found nothing to keep.
    Reject,
    /// An `active` lesson still holds: one more `Strength` and a fresh
    /// `Last verified`.
    Confirm,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Reject => "reject",
            Self::Confirm => "confirm",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Outcome {
    pub id: String,
    pub action: &'static str,
    pub status: String,
    pub strength: u32,
    pub last_verified: Option<String>,
}

/// Apply `action` to the project entry `id`. `today` is `YYYY-MM-DD`.
pub fn review(
    repo_root: &Path,
    store: Option<&Store>,
    id: &str,
    action: Action,
    today: &str,
) -> Result<Outcome, String> {
    let mut outcome = None;
    crate::lessons::update_project_lessons(repo_root, |body| {
        let (edited, result) = edit(body, repo_root, store, id, action, today)
            .map_err(|code| std::io::Error::new(std::io::ErrorKind::InvalidInput, code))?;
        outcome = Some(result);
        Ok(Some(edited))
    })
    .map_err(|error| error.to_string())?;
    outcome.ok_or_else(|| "engram_review_not_applied".to_owned())
}

fn edit(
    body: &str,
    repo_root: &Path,
    store: Option<&Store>,
    id: &str,
    action: Action,
    today: &str,
) -> Result<(String, Outcome), &'static str> {
    let parsed = parse(body, Scope::Project);
    let entry = parsed
        .entries
        .iter()
        .find(|entry| entry.id == id)
        .ok_or("engram_not_found_or_invalid")?;
    let mut updates: Vec<(&str, String)> = Vec::new();
    match action {
        Action::Accept => {
            require_status(entry, "candidate")?;
            if pending(&entry.lesson) {
                return Err("engram_lesson_pending");
            }
            require_current_anchors(entry, repo_root, store)?;
            updates.push(("Status", "active".into()));
            updates.push(("Last verified", today.into()));
        }
        Action::Reject => {
            require_status(entry, "candidate")?;
            updates.push(("Status", "resolved".into()));
            if pending(&entry.lesson) {
                updates.push(("Reusable lesson", format!("rejected in review on {today}")));
            }
        }
        Action::Confirm => {
            require_status(entry, "active")?;
            require_current_anchors(entry, repo_root, store)?;
            let strength = entry.strength.saturating_add(1).min(MAX_STRENGTH);
            updates.push(("Strength", strength.to_string()));
            updates.push(("Last verified", today.into()));
        }
    }
    let edited = set_fields(body, entry.source_line, &updates).ok_or("engram_entry_unreadable")?;
    let reparsed = parse(&edited, Scope::Project);
    let after = reparsed
        .entries
        .iter()
        .find(|entry| entry.id == id)
        .ok_or("engram_review_would_invalidate_entry")?;
    if reparsed.entries.len() != parsed.entries.len() {
        return Err("engram_review_would_invalidate_entry");
    }
    Ok((
        edited,
        Outcome {
            id: after.id.clone(),
            action: action.as_str(),
            status: after.status.clone(),
            strength: after.strength,
            last_verified: after.last_verified.clone(),
        },
    ))
}

fn require_status(entry: &Entry, expected: &str) -> Result<(), &'static str> {
    match (entry.status == expected, expected) {
        (true, _) => Ok(()),
        (false, "candidate") => Err("engram_not_a_candidate"),
        (false, _) => Err("engram_not_active"),
    }
}

/// A person can only vouch for a lesson whose hashed anchors still match the
/// code. A changed or missing anchor has to be re-anchored first.
fn require_current_anchors(
    entry: &Entry,
    repo_root: &Path,
    store: Option<&Store>,
) -> Result<(), &'static str> {
    let mut checker = AnchorChecker::new(Some(repo_root), store);
    for anchor in &entry.anchors {
        if matches!(anchor, Anchor::Selector { .. }) {
            continue;
        }
        if matches!(
            checker.check(anchor).0,
            AnchorStatus::Changed | AnchorStatus::Missing
        ) {
            return Err("engram_anchor_not_current");
        }
    }
    Ok(())
}

/// Replace or add metadata fields of the entry whose heading is on
/// `source_line` (1-based). A new field goes right before `Reusable lesson`.
/// Line endings and every other line are kept byte for byte.
fn set_fields(body: &str, source_line: u32, updates: &[(&str, String)]) -> Option<String> {
    let lines: Vec<&str> = body.split_inclusive('\n').collect();
    let start = (source_line as usize).checked_sub(1)?;
    let visible = crate::document_sections::prose_lines(body);
    let end = visible
        .iter()
        .find(|line| line.index > start && line.text.starts_with("## "))
        .map_or(lines.len(), |line| line.index);
    let metadata: Vec<_> = visible
        .iter()
        .filter(|line| line.index > start && line.index < end)
        .take_while(|line| !line.text.starts_with("### "))
        .collect();
    let newline = if lines.get(start)?.ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let position = |name: &str| {
        let prefix = format!("- **{name}:**");
        metadata
            .iter()
            .find(|line| line.text.starts_with(&prefix))
            .map(|line| line.index)
    };
    let insert_at = position("Reusable lesson")?;
    let mut replaced = std::collections::BTreeMap::new();
    let mut inserted = String::new();
    for (name, value) in updates {
        let line = format!("- **{name}:** {value}");
        match position(name) {
            Some(index) => {
                replaced.insert(index, line);
            }
            None => {
                inserted.push_str(&line);
                inserted.push_str(newline);
            }
        }
    }
    let mut edited = String::with_capacity(body.len() + inserted.len());
    for (index, line) in lines.iter().enumerate() {
        if index == insert_at {
            edited.push_str(&inserted);
        }
        match replaced.get(&index) {
            Some(replacement) => {
                let ending = if line.ends_with("\r\n") {
                    "\r\n"
                } else if line.ends_with('\n') {
                    "\n"
                } else {
                    ""
                };
                edited.push_str(replacement);
                edited.push_str(ending);
            }
            None => edited.push_str(line),
        }
    }
    Some(edited)
}

#[cfg(test)]
mod tests;
