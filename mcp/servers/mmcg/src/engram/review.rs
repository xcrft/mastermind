//! Review edits a person makes to project engrams: accept, reject and confirm.
//!
//! These run from the CLI only. No MCP tool reaches them. `accept` and
//! `confirm` record the entry's acceptance hash in the user's local store
//! (see [`super::Acceptances`]), and only an entry whose current hash is in
//! that store is served. Every edit goes through the lessons lock and is
//! parsed back before it is published, so a review can't leave an entry that
//! the reader would drop.
//!
//! None of this proves a person ran the command. An agent with a shell can
//! run it too, and `Accepted by` is whatever name was given.

use super::{
    anchor_for, code_spans, parse, parse_target, pending, Acceptances, Anchor, AnchorChecker,
    AnchorStatus, Entry, Scope, MAX_ANCHORS, MAX_STRENGTH,
};
use crate::store::Store;
use serde::Serialize;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// `candidate` to `active`, once the lesson has been written. Also binds
    /// an `active` entry again after its text was edited.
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
    pub accepted_by: Option<String>,
    pub served: bool,
}

/// Who is reviewing and when. `reviewer` is written as `Accepted by`.
pub struct Reviewer<'a> {
    pub name: &'a str,
    /// `YYYY-MM-DD`.
    pub today: &'a str,
    /// Snapshot returned by `describe`, required for acceptance and confirmation.
    pub expected: Option<&'a PreparedReview>,
}

/// The displayed entry and its opaque content binding. Constructed by `describe`.
pub struct PreparedReview {
    pub text: String,
    expected_hash: String,
}

/// Apply `action` to the project entry `id`. `home` holds the local
/// acceptance store.
pub fn review(
    repo_root: &Path,
    store: Option<&Store>,
    home: Option<&Path>,
    id: &str,
    action: Action,
    reviewer: &Reviewer<'_>,
) -> Result<Outcome, String> {
    let acceptances = Acceptances::under(home);
    let name = if action == Action::Accept {
        super::clean_word(reviewer.name)
            .filter(|name| !crate::secrets::secret_like(name) && !name.contains('`'))
            .ok_or("engram_reviewer_name_invalid")?
    } else {
        String::new()
    };
    let today = reviewer.today;
    let mut outcome = None;
    crate::lessons::update_project_lessons(repo_root, |body| {
        if action != Action::Reject {
            let expected = reviewer.expected.ok_or_else(|| std::io::Error::new(
                std::io::ErrorKind::InvalidInput, "engram_review_snapshot_missing"))?;
            let parsed = super::parse_with_target(body, Scope::Project, Some(id));
            let entry = parsed.entry(id).map_err(|error| std::io::Error::new(
                std::io::ErrorKind::InvalidInput, error))?;
            if entry.acceptance_hash() != expected.expected_hash {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput,
                    "engram_review_changed: the lesson changed after display. Read it again before reviewing"));
            }
        }
        let result = edit(
            body,
            repo_root,
            store,
            &acceptances,
            id,
            action,
            today,
            &name,
        )
        .map_err(|code| std::io::Error::new(std::io::ErrorKind::InvalidInput, code))?;
        // Recorded before the file is written, so a failure leaves the file
        // as it was and a retry starts clean. A hash recorded for a write
        // that then fails names text that is not in the file and serves
        // nothing.
        if let Some(hash) = &result.accept {
            acceptances.record(hash).map_err(|error| {
                std::io::Error::other(format!("engram_acceptance_not_recorded: {error}"))
            })?;
        }
        let edited = result.body.clone();
        outcome = Some(result);
        Ok(Some(edited))
    })
    .map_err(|error| error.to_string())?;
    let edit = outcome.ok_or_else(|| "engram_review_not_applied".to_owned())?;
    let mut result = edit.outcome;
    if let Some(hash) = edit.accept {
        // A confirm on the same day at full strength leaves the hash as it
        // was, so the old hash is forgotten only when it differs.
        if let Some(previous) = edit.previous.filter(|previous| *previous != hash) {
            acceptances.forget(&previous);
        }
        result.served = true;
    }
    Ok(result)
}

/// The result of adding an anchor. The anchor's hash is written to the
/// lessons file and not printed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AnchorOutcome {
    pub id: String,
    pub target: String,
    pub status: String,
    /// The entry's text changed, so it needs `engram accept` again.
    pub needs_accept: bool,
}

/// Hash `target` in the current files and add it to the `Anchors` of the
/// project entry `id`. Only source files the indexer reads, and no secret
/// path, can be anchored, so this can't be used to learn the hash of lines
/// in a credentials file.
pub fn add_anchor(
    repo_root: &Path,
    store: Option<&Store>,
    id: &str,
    target: &str,
) -> Result<AnchorOutcome, String> {
    let target = parse_target(target).map_err(|error| error.code().to_owned())?;
    let anchor = anchor_for(repo_root, store, &target)?;
    let shown = match &target {
        super::AnchorTarget::Lines { path, start, end } if start == end => {
            format!("{path}#L{start}")
        }
        super::AnchorTarget::Lines { path, start, end } => format!("{path}#L{start}-L{end}"),
        super::AnchorTarget::Symbol { path, name } => format!("{path}#{name}"),
    };
    let mut outcome = None;
    crate::lessons::update_project_lessons_after_publish(
        repo_root,
        |body| {
            let (edited, result) = edit_anchors(repo_root, body, id, &anchor, &shown)
                .map_err(|code| std::io::Error::new(std::io::ErrorKind::InvalidInput, code))?;
            outcome = Some(result);
            Ok(Some(edited))
        },
        |before, after| auto::carry_provenance(repo_root, before, after, &[id]),
    )
    .map_err(|error| error.to_string())?;
    outcome.ok_or_else(|| "engram_review_not_applied".to_owned())
}

/// The most characters a lesson written with `engram lesson` may have.
pub const LESSON_MAX_CHARS: usize = 600;

/// The result of writing a candidate's lesson.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LessonOutcome {
    pub id: String,
    pub status: String,
}

/// Write `text` as the `Reusable lesson` of the candidate `id`. This is how
/// the planner fills in a pending lesson. A text the controller writes here
/// keeps the candidate's local provenance, so it can still be accepted by
/// `accept --auto`. The same edit made any other way loses it.
pub fn write_lesson(repo_root: &Path, id: &str, text: &str) -> Result<LessonOutcome, String> {
    let text = text.trim();
    if text.is_empty()
        || pending(text)
        || text.chars().count() > LESSON_MAX_CHARS
        || text.contains(['\n', '\r'])
    {
        return Err("engram_lesson_invalid".to_owned());
    }
    if crate::secrets::secret_like(text) {
        return Err("engram_lesson_secret_like".to_owned());
    }
    let mut outcome = None;
    crate::lessons::update_project_lessons_after_publish(
        repo_root,
        |body| {
            let (edited, result) = edit_lesson(body, id, text)
                .map_err(|code| std::io::Error::new(std::io::ErrorKind::InvalidInput, code))?;
            outcome = Some(result);
            Ok(Some(edited))
        },
        |before, after| auto::carry_provenance(repo_root, before, after, &[id]),
    )
    .map_err(|error| error.to_string())?;
    outcome.ok_or_else(|| "engram_review_not_applied".to_owned())
}

fn edit_lesson(body: &str, id: &str, text: &str) -> Result<(String, LessonOutcome), String> {
    let parsed = super::parse_with_target(body, Scope::Project, Some(id));
    let entry = parsed.entry(id)?;
    if entry.status != "candidate" {
        return Err("engram_not_a_candidate".into());
    }
    let updates = [("Reusable lesson", text.to_owned())];
    let edited = crate::lessons::set_fields(
        body,
        &crate::lessons::FieldEdit {
            start: (entry.source_line as usize)
                .checked_sub(1)
                .ok_or("engram_entry_unreadable")?,
            heading: None,
            updates: &updates,
            insert_before: None,
        },
    )
    .ok_or("engram_entry_unreadable")?;
    let reparsed = parse(&edited, Scope::Project);
    let after = reparsed
        .entries
        .iter()
        .find(|entry| entry.id == id)
        .ok_or("engram_review_would_invalidate_entry")?;
    if reparsed.entries.len() != parsed.entries.len() || after.lesson != text {
        return Err("engram_review_would_invalidate_entry".into());
    }
    Ok((
        edited,
        LessonOutcome {
            id: after.id.clone(),
            status: after.status.clone(),
        },
    ))
}

fn edit_anchors(
    repo_root: &Path,
    body: &str,
    id: &str,
    anchor: &Anchor,
    shown: &str,
) -> Result<(String, AnchorOutcome), String> {
    let parsed = super::parse_with_target(body, Scope::Project, Some(id));
    let entry = parsed.entry(id)?;
    if !matches!(entry.status.as_str(), "candidate" | "active") {
        return Err("engram_not_a_candidate".into());
    }
    if entry.anchors.contains(anchor) {
        return Err("engram_anchor_already_present".into());
    }
    if entry.anchors.len() >= MAX_ANCHORS {
        return Err("engram_anchor_limit".into());
    }
    let replaced = suggested_selector(repo_root, entry, anchor);
    let mut spans: Vec<String> = entry
        .anchors
        .iter()
        .filter(|existing| Some(*existing) != replaced)
        .map(|anchor| format!("`{}`", anchor.render()))
        .collect();
    spans.push(format!("`{}`", anchor.render()));
    debug_assert!(code_spans(&spans.join(", ")).is_some());
    let updates = [("Anchors", spans.join(", "))];
    let edited = crate::lessons::set_fields(
        body,
        &crate::lessons::FieldEdit {
            start: (entry.source_line as usize)
                .checked_sub(1)
                .ok_or("engram_entry_unreadable")?,
            heading: None,
            updates: &updates,
            insert_before: Some("Reusable lesson"),
        },
    )
    .ok_or("engram_entry_unreadable")?;
    let reparsed = parse(&edited, Scope::Project);
    let after = reparsed
        .entries
        .iter()
        .find(|entry| entry.id == id)
        .ok_or("engram_review_would_invalidate_entry")?;
    if reparsed.entries.len() != parsed.entries.len() || !after.anchors.contains(anchor) {
        return Err("engram_review_would_invalidate_entry".into());
    }
    Ok((
        edited,
        AnchorOutcome {
            id: after.id.clone(),
            target: shown.to_owned(),
            status: after.status.clone(),
            needs_accept: after.status == "active",
        },
    ))
}

fn suggested_selector<'a>(
    repo_root: &Path,
    entry: &'a Entry,
    anchor: &Anchor,
) -> Option<&'a Anchor> {
    if entry.status != "candidate" || entry.kind != crate::lessons::CHECK_FIXED_KIND {
        return None;
    }
    let path = match anchor {
        Anchor::Lines { path, .. } | Anchor::Symbol { path, .. } => path,
        Anchor::Selector { .. } => return None,
    };
    let selector = entry
        .anchors
        .iter()
        .find(|existing| matches!(existing, Anchor::Selector { pattern } if pattern == path))?;
    let repo = auto::local::repo_identity(repo_root)?;
    auto::local::Provenance::under(super::controller_home().as_deref())
        .contains(&repo, &auto::review_hash(entry))
        .then_some(selector)
}

/// The entry `id` as terminal-safe text for a person to read before they
/// accept or confirm it.
pub fn describe(repo_root: &Path, id: &str) -> Result<PreparedReview, String> {
    let body = super::read_lessons(
        repo_root,
        Path::new(super::PROJECT_LESSONS_PATH),
        super::PROJECT_MAX_BYTES,
    )
    .map_err(|status| format!("engram_lessons_{status}"))?;
    let parsed = super::parse_with_target(&body, Scope::Project, Some(id));
    let entry = parsed.entry(id)?;
    let escape = crate::terminal::escape;
    let anchors: Vec<String> = entry
        .anchors
        .iter()
        .map(|anchor| escape(&anchor.render()))
        .collect();
    let triggers: Vec<String> = entry
        .triggers
        .iter()
        .map(|trigger| escape(trigger))
        .collect();
    Ok(PreparedReview {
        expected_hash: entry.acceptance_hash(),
        text: format!(
            "{}  {}  {}\n  lesson:   {}\n  anchors:  {}\n  triggers: {}\n",
            escape(&entry.id),
            escape(&entry.status),
            escape(&entry.kind),
            escape(&entry.lesson),
            if anchors.is_empty() {
                "none".into()
            } else {
                anchors.join(", ")
            },
            if triggers.is_empty() {
                "none".into()
            } else {
                triggers.join(", ")
            },
        ),
    })
}

/// `git config user.name` in `repo_root`, the default `Accepted by`.
pub fn default_reviewer(repo_root: &Path) -> Option<String> {
    let output = crate::git::repository_git_command()
        .current_dir(repo_root)
        .args(["config", "user.name"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let name = String::from_utf8(output.stdout).ok()?;
    let name = name.trim();
    (output.status.success() && !name.is_empty()).then(|| name.to_owned())
}

struct Edit {
    body: String,
    outcome: Outcome,
    /// The hash to record once the file is written.
    accept: Option<String>,
    /// The hash the entry had before `confirm`, to forget.
    previous: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn edit(
    body: &str,
    repo_root: &Path,
    store: Option<&Store>,
    acceptances: &Acceptances,
    id: &str,
    action: Action,
    today: &str,
    reviewer: &str,
) -> Result<Edit, String> {
    let parsed = super::parse_with_target(body, Scope::Project, Some(id));
    let entry = parsed.entry(id)?;
    let mut updates: Vec<(&'static str, String)> = Vec::new();
    match action {
        Action::Accept => {
            if entry.servable(acceptances) {
                return Err("engram_already_accepted".into());
            }
            if !matches!(entry.status.as_str(), "candidate" | "active") {
                return Err("engram_not_a_candidate".into());
            }
            if pending(&entry.lesson) {
                return Err("engram_lesson_pending".into());
            }
            require_current_anchors(entry, repo_root, store)?;
            updates.push(("Status", "active".into()));
            updates.push(("Last verified", today.into()));
            updates.push(("Accepted by", format!("`{reviewer}`")));
        }
        Action::Reject => {
            require_status(entry, "candidate")?;
            updates.push(("Status", "resolved".into()));
            if pending(&entry.lesson) {
                updates.push(("Reusable lesson", format!("rejected in review on {today}")));
            }
        }
        Action::Confirm => {
            if !entry.servable(acceptances) {
                return Err("engram_not_accepted".into());
            }
            require_current_anchors(entry, repo_root, store)?;
            let strength = entry.strength.saturating_add(1).min(MAX_STRENGTH);
            updates.push(("Strength", strength.to_string()));
            updates.push(("Last verified", today.into()));
        }
    }
    let edited = crate::lessons::set_fields(
        body,
        &crate::lessons::FieldEdit {
            start: (entry.source_line as usize)
                .checked_sub(1)
                .ok_or("engram_entry_unreadable")?,
            heading: None,
            updates: &updates,
            insert_before: Some("Reusable lesson"),
        },
    )
    .ok_or("engram_entry_unreadable")?;
    let reparsed = parse(&edited, Scope::Project);
    let after = reparsed
        .entries
        .iter()
        .find(|entry| entry.id == id)
        .ok_or("engram_review_would_invalidate_entry")?;
    if reparsed.entries.len() != parsed.entries.len()
        || (action != Action::Reject && after.status != "active")
    {
        return Err("engram_review_would_invalidate_entry".into());
    }
    let accept = (action != Action::Reject).then(|| after.acceptance_hash());
    Ok(Edit {
        body: edited,
        outcome: Outcome {
            id: after.id.clone(),
            action: action.as_str(),
            status: after.status.clone(),
            strength: after.strength,
            last_verified: after.last_verified.clone(),
            accepted_by: after.accepted_by.clone(),
            served: false,
        },
        accept,
        previous: (action == Action::Confirm).then(|| entry.acceptance_hash()),
    })
}

fn require_status(entry: &Entry, expected: &str) -> Result<(), &'static str> {
    if entry.status == expected {
        Ok(())
    } else {
        Err("engram_not_a_candidate")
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
        // Only a match counts. An anchor that could not be checked, such as a
        // symbol with no index, is not evidence that the lesson still holds.
        match checker.check(anchor) {
            AnchorStatus::Verified => {}
            AnchorStatus::Unchecked => return Err("engram_anchor_unchecked"),
            _ => return Err("engram_anchor_not_current"),
        }
    }
    Ok(())
}

pub mod auto;

#[cfg(test)]
mod tests;
