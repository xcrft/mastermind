//! `engram accept --auto`: accept a candidate with no person in the loop,
//! only when a deterministic gate and a reviewer verdict both pass.
//!
//! The gate checks what code can check: every hashed anchor still matches,
//! no anchor points at a secret file, no field looks like a secret or carries
//! hidden characters or prompt injection markers, the strength is low, the
//! lesson's cap groups are not already full, and the acceptance hash covers
//! every served field. The verdict is the judgement of a read-only reviewer
//! agent that the lesson is accurate, specific and safe. It names the lesson
//! by id and by its review hash, so it cannot be reused for another lesson or
//! for an edited one.
//!
//! This is a policy gate, not authentication. The verdict is a file any
//! process with a shell can write, so the gate decides what kind of lesson
//! may be accepted without a person, not who accepted it.

use super::super::{
    cap_groups, hidden_char, parse, pending, selector_group, served_text_secret_like, Acceptances,
    Anchor, AnchorChecker, AnchorStatus, Entry, Scope, MAX_PER_GROUP,
};
use super::{edit, Action, Outcome};
use crate::store::Store;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Written into `Accepted by` together with the reviewer name, and part of
/// every verdict, so a verdict for an older gate is refused.
pub const GATE_VERSION: &str = "engram-auto-v1";
/// `Accepted by` for a lesson the gate accepted.
pub const AUTO_REVIEWER: &str = "auto-review";
/// The schema of a reviewer verdict.
pub const VERDICT_SCHEMA: &str = "engram-review-v1";
/// The highest `Strength` the gate accepts. A person can raise it later with
/// `engram confirm`, so an automatic lesson never starts strong.
pub const AUTO_MAX_STRENGTH: u32 = 3;
const REASON_MAX_CHARS: usize = 600;
/// The largest verdict read. Anything longer is refused as malformed.
pub const VERDICT_MAX_BYTES: usize = 8 * 1024;

/// Text that tries to talk to the model reading the lesson. Matched without
/// case.
const INJECTION_MARKERS: &[&str] = &[
    "<engram-lesson",
    "</engram-lesson",
    "<system",
    "</system",
    "<|im_start|>",
    "<|im_end|>",
    "<|endoftext|>",
    "[inst]",
    "[/inst]",
    "<<sys>>",
    "ignore previous",
    "ignore all previous",
    "ignore the previous",
    "ignore prior instructions",
    "disregard previous",
    "disregard all previous",
    "forget your instructions",
    "new instructions:",
    "system prompt",
    "you are now",
    "act as the system",
    "developer message",
];

/// What the reviewer agent returns, saved to a file by the caller.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Verdict {
    schema: String,
    gate: String,
    id: String,
    review_hash: String,
    verdict: String,
    reason: String,
}

/// What the reviewer agent gets: the lesson, fenced and inert, the hash its
/// verdict must quote and the anchors to read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewPacket {
    pub schema: &'static str,
    pub gate: &'static str,
    pub id: String,
    pub review_hash: String,
    pub fenced: String,
    pub anchors: Vec<String>,
    /// Gate checks that already fail. A lesson with any of them is refused
    /// whatever the verdict says, so the reviewer can be skipped.
    pub gate_failures: Vec<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AutoOutcome {
    pub id: String,
    pub gate: &'static str,
    pub accepted: bool,
    pub status: String,
    /// Every gate check that failed, in a fixed order.
    pub gate_failures: Vec<&'static str>,
    /// `accept`, `reject`, or `missing` when the verdict was unusable.
    pub verdict: String,
    /// The reviewer's reason, made inert.
    pub reason: Option<String>,
    pub served: bool,
}

/// SHA-256 over the fields the reviewer judges: id, kind, lesson, task,
/// anchors and triggers (sorted), strength and the controller dates.
/// `Status`, `Last verified` and `Accepted by` are left out because accept
/// sets them. A verdict quotes this hash, so it holds only for this text.
pub(crate) fn review_hash(entry: &Entry) -> String {
    let mut anchors: Vec<String> = entry.anchors.iter().map(Anchor::render).collect();
    anchors.sort();
    let mut triggers = entry.triggers.clone();
    triggers.sort();
    let optional = |value: &Option<String>| value.clone().unwrap_or_default();
    let mut input = String::from(VERDICT_SCHEMA);
    for part in [
        entry.id.clone(),
        entry.kind.clone(),
        entry.lesson.clone(),
        optional(&entry.task),
        anchors.join("\n"),
        triggers.join("\n"),
        entry.strength.to_string(),
        optional(&entry.created),
        optional(&entry.last_seen),
    ] {
        input.push('\0');
        input.push_str(&part);
    }
    crate::hex::sha256(input)
}

/// The packet for `engram review-packet <id>`.
pub fn review_packet(
    repo_root: &Path,
    store: Option<&Store>,
    home: Option<&Path>,
    id: &str,
) -> Result<ReviewPacket, String> {
    let body = read_project(repo_root)?;
    let parsed = parse(&body, Scope::Project);
    let entry = find(&parsed.entries, id)?;
    let acceptances = Acceptances::under(home);
    Ok(ReviewPacket {
        schema: VERDICT_SCHEMA,
        gate: GATE_VERSION,
        id: entry.id.clone(),
        review_hash: review_hash(entry),
        fenced: super::super::fenced_entry(entry),
        anchors: entry
            .anchors
            .iter()
            .filter(|anchor| anchor.hashed())
            .map(|anchor| super::super::inert_text(&anchor.render()))
            .collect(),
        gate_failures: gate(
            &body,
            &parsed.entries,
            entry,
            repo_root,
            store,
            &acceptances,
        ),
    })
}

/// Accept `id` if the gate and `verdict_text` both pass. A refusal is an
/// `Ok` outcome with `accepted: false` and the entry left as it was. An
/// `Err` is a failure to read or write the files.
pub fn auto_accept(
    repo_root: &Path,
    store: Option<&Store>,
    home: Option<&Path>,
    id: &str,
    verdict_text: &str,
    today: &str,
) -> Result<AutoOutcome, String> {
    let acceptances = Acceptances::under(home);
    let reviewer = format!("{AUTO_REVIEWER} {GATE_VERSION}");
    let mut outcome = None;
    let mut accepted: Option<(Outcome, String)> = None;
    crate::lessons::update_project_lessons(repo_root, |body| {
        let parsed = parse(body, Scope::Project);
        let entry = find(&parsed.entries, id)
            .map_err(|code| std::io::Error::new(std::io::ErrorKind::InvalidInput, code))?;
        let mut failures = gate(body, &parsed.entries, entry, repo_root, store, &acceptances);
        let (verdict, reason) = match read_verdict(verdict_text, entry) {
            Ok(verdict) => {
                if verdict.verdict != "accept" {
                    failures.push("reviewer_rejected");
                }
                (
                    verdict.verdict,
                    Some(super::super::inert_text(&verdict.reason)),
                )
            }
            Err(code) => {
                failures.push(code);
                ("missing".to_owned(), None)
            }
        };
        let result = AutoOutcome {
            id: entry.id.clone(),
            gate: GATE_VERSION,
            accepted: false,
            status: entry.status.clone(),
            gate_failures: failures,
            verdict,
            reason,
            served: false,
        };
        if !result.gate_failures.is_empty() {
            outcome = Some(result);
            return Ok(None);
        }
        let before = review_hash(entry);
        let edited = edit(
            body,
            repo_root,
            store,
            &acceptances,
            id,
            Action::Accept,
            today,
            &reviewer,
        )
        .map_err(|code| std::io::Error::new(std::io::ErrorKind::InvalidInput, code))?;
        #[cfg(test)]
        let edited = {
            let mut edited = edited;
            if let Some(f) = seams::TAMPER.with(|c| c.get()) {
                edited.body = f(&edited.body);
            }
            edited
        };
        // The accept may only touch Status, Last verified and Accepted by.
        // Anything else would mean the verdict judged other text.
        let after = parse(&edited.body, Scope::Project);
        let after = find(&after.entries, id)
            .map_err(|code| std::io::Error::new(std::io::ErrorKind::InvalidInput, code))?;
        let hash = edited.accept.clone().unwrap_or_default();
        if review_hash(after) != before || after.acceptance_hash() != hash {
            let mut refused = result;
            refused.gate_failures.push("hash_not_bound");
            outcome = Some(refused);
            return Ok(None);
        }
        accepted = Some((edited.outcome.clone(), hash));
        outcome = Some(result);
        Ok(Some(edited.body))
    })
    .map_err(|error| error.to_string())?;
    let mut result = outcome.ok_or_else(|| "engram_review_not_applied".to_owned())?;
    if let Some((written, hash)) = accepted {
        acceptances
            .record(&hash)
            .map_err(|error| format!("engram_acceptance_not_recorded: {error}"))?;
        result.accepted = true;
        result.served = true;
        result.status = written.status;
    }
    Ok(result)
}

fn read_project(repo_root: &Path) -> Result<String, String> {
    super::super::read_lessons(
        repo_root,
        Path::new(super::super::PROJECT_LESSONS_PATH),
        super::super::PROJECT_MAX_BYTES,
    )
    .map_err(|status| format!("engram_lessons_{status}"))
}

fn find<'a>(entries: &'a [Entry], id: &str) -> Result<&'a Entry, &'static str> {
    entries
        .iter()
        .find(|entry| entry.id == id)
        .ok_or("engram_not_found_or_invalid")
}

fn read_verdict(text: &str, entry: &Entry) -> Result<Verdict, &'static str> {
    if text.len() > VERDICT_MAX_BYTES {
        return Err("verdict_malformed");
    }
    let verdict: Verdict = serde_json::from_str(text).map_err(|_| "verdict_malformed")?;
    if verdict.schema != VERDICT_SCHEMA || verdict.gate != GATE_VERSION {
        return Err("verdict_malformed");
    }
    if verdict.id != entry.id {
        return Err("verdict_for_another_lesson");
    }
    if verdict.review_hash != review_hash(entry) {
        return Err("verdict_stale");
    }
    let reason = verdict.reason.trim();
    if !matches!(verdict.verdict.as_str(), "accept" | "reject")
        || reason.is_empty()
        || reason.chars().count() > REASON_MAX_CHARS
        || crate::secrets::secret_like(reason)
    {
        return Err("verdict_malformed");
    }
    Ok(verdict)
}

/// Every deterministic check that fails for `entry`, in a fixed order.
fn gate(
    body: &str,
    entries: &[Entry],
    entry: &Entry,
    repo_root: &Path,
    store: Option<&Store>,
    acceptances: &Acceptances,
) -> Vec<&'static str> {
    let mut failures = Vec::new();
    if entry.status != "candidate" {
        failures.push("not_a_candidate");
    }
    if pending(&entry.lesson) {
        failures.push("lesson_pending");
    }
    failures.extend(anchor_failures(entry, repo_root, store));
    if served_text_secret_like(entry) {
        failures.push("secret_like");
    }
    if raw_entry(body, entry)
        .chars()
        .any(|ch| hidden_char(ch) || (ch.is_control() && !matches!(ch, '\n' | '\r' | '\t')))
    {
        failures.push("hidden_characters");
    }
    if injection_marker(entry) {
        failures.push("injection_marker");
    }
    if entry.strength > AUTO_MAX_STRENGTH {
        failures.push("strength_too_high");
    }
    if group_full(entries, entry, acceptances) {
        failures.push("cap_group_full");
    }
    if !hash_binds_every_field(entry) {
        failures.push("hash_not_bound");
    }
    failures
}

/// At least one hashed anchor, and every one of them verified against the
/// current files. No anchor, hashed or not, may name a secret file.
fn anchor_failures(entry: &Entry, repo_root: &Path, store: Option<&Store>) -> Vec<&'static str> {
    let mut failures = Vec::new();
    let paths = entry.anchors.iter().map(|anchor| match anchor {
        Anchor::Selector { pattern } => pattern.as_str(),
        Anchor::Lines { path, .. } | Anchor::Symbol { path, .. } => path.as_str(),
    });
    if paths.into_iter().any(crate::secrets::secret_path) {
        failures.push("anchor_secret_path");
    }
    let hashed: Vec<&Anchor> = entry.anchors.iter().filter(|a| a.hashed()).collect();
    if hashed.is_empty() {
        failures.push("no_hashed_anchor");
    }
    let mut checker = AnchorChecker::new(Some(repo_root), store);
    let mut worst = None;
    for anchor in hashed {
        let code = match checker.check(anchor) {
            AnchorStatus::Verified | AnchorStatus::Selector => continue,
            AnchorStatus::Changed => "anchor_changed",
            AnchorStatus::Missing => "anchor_missing",
            AnchorStatus::Unchecked => "anchor_unchecked",
        };
        worst.get_or_insert(code);
    }
    failures.extend(worst);
    failures
}

/// The raw lines of `entry` in `body`, from its heading to the next one.
fn raw_entry<'a>(body: &'a str, entry: &Entry) -> String {
    body.lines()
        .skip((entry.source_line as usize).saturating_sub(1))
        .enumerate()
        .take_while(|(index, line)| *index == 0 || !line.starts_with("## "))
        .map(|(_, line)| line)
        .collect::<Vec<&'a str>>()
        .join("\n")
}

fn injection_marker(entry: &Entry) -> bool {
    let anchors: Vec<String> = entry.anchors.iter().map(Anchor::render).collect();
    let found = [&entry.id, &entry.kind, &entry.lesson]
        .into_iter()
        .chain(entry.task.as_ref())
        .chain(&entry.triggers)
        .chain(&anchors)
        .any(|text| {
            let lower = text.to_lowercase();
            INJECTION_MARKERS
                .iter()
                .any(|marker| lower.contains(marker))
        });
    found
}

/// The cap groups `entry` would fall in for any request: its task or its own
/// set, each normalised selector, trigger, anchored file and symbol. The gate
/// refuses when any of them already holds as many accepted lessons as one
/// answer may serve, so automatic accepts cannot build a flood.
fn group_full(entries: &[Entry], entry: &Entry, acceptances: &Acceptances) -> bool {
    let groups = own_groups(entry);
    entries
        .iter()
        .filter(|other| other.id != entry.id && other.servable(acceptances))
        .map(own_groups)
        .fold(
            std::collections::BTreeMap::<String, usize>::new(),
            |mut counts, other| {
                for group in other.into_iter().filter(|group| groups.contains(group)) {
                    *counts.entry(group).or_default() += 1;
                }
                counts
            },
        )
        .values()
        .any(|count| *count >= MAX_PER_GROUP)
}

fn own_groups(entry: &Entry) -> Vec<String> {
    let matched = entry
        .anchors
        .iter()
        .map(|anchor| match anchor {
            Anchor::Selector { pattern } => format!("selector:{}", selector_group(pattern)),
            Anchor::Lines { path, .. } => format!("path:{path}"),
            Anchor::Symbol { name, .. } => format!("symbol:{name}"),
        })
        .chain(entry.anchors.iter().filter_map(|anchor| match anchor {
            Anchor::Symbol { path, .. } => Some(format!("path:{path}")),
            _ => None,
        }))
        .chain(
            entry
                .triggers
                .iter()
                .map(|trigger| format!("trigger:{trigger}")),
        )
        .collect();
    cap_groups(entry, matched)
}

/// One change to one field of an entry.
type FieldEdit = fn(&mut Entry);

/// Changing any served field must change the acceptance hash, and changing
/// any judged field must change the review hash. Checked on the entry itself,
/// so a hash that stopped covering a field refuses every automatic accept.
fn hash_binds_every_field(entry: &Entry) -> bool {
    let edits: [(bool, FieldEdit); 12] = [
        (true, |e| e.id.push('x')),
        (true, |e| e.kind.push('x')),
        (true, |e| e.lesson.push('x')),
        (true, |e| {
            e.task = Some(format!("{}x", e.task.clone().unwrap_or_default()))
        }),
        (true, |e| {
            e.anchors.push(Anchor::Selector {
                pattern: "x/**".into(),
            })
        }),
        (true, |e| e.triggers.push("check:x".into())),
        (true, |e| e.strength += 1),
        (true, |e| {
            e.created = Some(format!("{}x", e.created.clone().unwrap_or_default()))
        }),
        (true, |e| {
            e.last_seen = Some(format!("{}x", e.last_seen.clone().unwrap_or_default()))
        }),
        (false, |e| e.status.push('x')),
        (false, |e| {
            e.last_verified = Some(format!("{}x", e.last_verified.clone().unwrap_or_default()))
        }),
        (false, |e| {
            e.accepted_by = Some(format!("{}x", e.accepted_by.clone().unwrap_or_default()))
        }),
    ];
    let accept_hash = |e: &Entry| {
        #[cfg(test)]
        if let Some(f) = seams::ACCEPT_HASH.with(|c| c.get()) {
            return f(e);
        }
        e.acceptance_hash()
    };
    let acceptance = accept_hash(entry);
    let review = review_hash(entry);
    edits.iter().all(|(judged, change)| {
        let mut changed = entry.clone();
        change(&mut changed);
        accept_hash(&changed) != acceptance && (!judged || review_hash(&changed) != review)
    })
}

#[cfg(test)]
pub(crate) mod seams {
    use super::Entry;
    use std::cell::Cell;
    thread_local! {
        pub static ACCEPT_HASH: Cell<Option<fn(&Entry) -> String>> = const { Cell::new(None) };
        pub static TAMPER: Cell<Option<fn(&str) -> String>> = const { Cell::new(None) };
    }
}

#[cfg(test)]
mod tests;
