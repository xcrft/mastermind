//! `engram accept --auto`: accept a candidate with no person in the loop.
//!
//! The deterministic gate is the boundary. It accepts only a candidate the
//! controller created on this machine for this repository, with every hashed
//! anchor verified against source files mmcg indexes, no secret-looking or
//! unsafe text by Unicode properties, a low strength, room in every cap group
//! and hashes that cover every field. A candidate committed to the repository
//! or copied from another one has no local record and is refused whatever
//! else it says.
//!
//! The verdict of the read-only reviewer agent is an extra filter on top. It
//! must carry a token this binary issued with the review packet: an HMAC
//! under a per-machine key over the repository, the lesson id, its review
//! hash, a single-use nonce and an expiry. A hand-written verdict, a verdict
//! for another repository or lesson text, a reused nonce and an expired
//! packet are refused.
//!
//! None of this is authentication of a person. A process that runs as the
//! user can read the key, run `review-packet` and write a verdict, or open a
//! pseudo-terminal and answer `engram accept`.

use super::super::{
    cap_groups, hashed_target_refused, matches, parse, pending, served_text_secret_like,
    Acceptances, Anchor, AnchorChecker, AnchorStatus, Entry, Scope, ScopeFilter, Selection,
    MAX_PER_GROUP,
};
use super::{edit, Action, Outcome};
use crate::store::Store;
use local::{Binding, Provenance, Seal};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

/// Written into `Accepted by` together with the reviewer name, and part of
/// every verdict, so a verdict for an older gate is refused.
pub const GATE_VERSION: &str = "engram-auto-v2";
/// `Accepted by` for a lesson the gate accepted.
pub const AUTO_REVIEWER: &str = "auto-review";
/// The schema of a reviewer verdict.
pub const VERDICT_SCHEMA: &str = "engram-review-v2";
/// The highest `Strength` the gate accepts. A person can raise it later with
/// `engram confirm`, so an automatic lesson never starts strong.
pub const AUTO_MAX_STRENGTH: u32 = 3;
/// How long a review packet's token holds.
pub const PACKET_TTL_SECS: u64 = 60 * 60;
const REASON_MAX_CHARS: usize = 600;
/// The largest verdict read. Anything longer is refused as malformed.
pub const VERDICT_MAX_BYTES: usize = 8 * 1024;
/// Source files the gate lists to resolve selectors. A larger repository
/// refuses lessons with selectors, so the walk stays bounded.
const MAX_SOURCE_FILES: usize = 20_000;

/// What the reviewer agent returns, saved to a file by the caller. Every
/// field but `verdict` and `reason` is copied from the packet.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Verdict {
    schema: String,
    gate: String,
    repo: String,
    id: String,
    review_hash: String,
    nonce: String,
    expires: u64,
    token: String,
    verdict: String,
    reason: String,
}

/// What the reviewer agent gets: the lesson, fenced and inert, the anchors
/// to read and what its verdict must copy. `nonce`, `expires` and `token`
/// are absent when a deterministic gate fails or the reader drops the entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReviewPacket {
    pub schema: &'static str,
    pub gate: &'static str,
    pub repo: String,
    pub id: String,
    pub review_hash: String,
    pub nonce: Option<String>,
    pub expires: Option<u64>,
    pub token: Option<String>,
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
/// sets them. A verdict's token covers this hash, so it holds only for this
/// text.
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

/// What the gate needs besides the lessons file.
struct Context<'a> {
    repo_root: &'a Path,
    repo: Option<String>,
    store: Option<&'a Store>,
    acceptances: Acceptances,
    provenance: Provenance,
}

impl<'a> Context<'a> {
    fn new(repo_root: &'a Path, store: Option<&'a Store>, home: Option<&Path>) -> Self {
        Self {
            repo_root,
            repo: local::repo_identity(repo_root),
            store,
            acceptances: Acceptances::under(home),
            provenance: Provenance::under(home),
        }
    }
}

/// The packet for `engram review-packet <id>`.
pub fn review_packet(
    repo_root: &Path,
    store: Option<&Store>,
    home: Option<&Path>,
    id: &str,
    now: u64,
) -> Result<ReviewPacket, String> {
    let body = read_project(repo_root)?;
    let parsed = parse(&body, Scope::Project);
    let context = Context::new(repo_root, store, home);
    let repo = context.repo.clone().unwrap_or_default();
    let Some(entry) = parsed.entries.iter().find(|entry| entry.id == id) else {
        return refused_entry_packet(&body, id, repo);
    };
    let gate_failures = gate(&body, &parsed.entries, entry, &context);
    let refused_path = gate_failures.contains(&"anchor_path_refused");
    let review_hash = review_hash(entry);
    let (nonce, expires, token) = if gate_failures.is_empty() {
        let seal = Seal::under(home);
        let expires = now + PACKET_TTL_SECS;
        let nonce = seal
            .issue_nonce(now, expires)
            .map_err(|error| format!("engram_review_nonce_unavailable: {error}"))?;
        let token = seal
            .token(&Binding {
                gate: GATE_VERSION,
                repo: &repo,
                id: &entry.id,
                review_hash: &review_hash,
                nonce: &nonce,
                expires,
            })
            .map_err(|error| {
                let cleanup = seal.discard_nonce(&nonce);
                match cleanup {
                    Ok(()) => format!("engram_review_key_unavailable: {error}"),
                    Err(cleanup) => format!(
                        "engram_review_key_unavailable: {error}; nonce_cleanup_failed: {cleanup}"
                    ),
                }
            })?;
        (Some(nonce), Some(expires), Some(token))
    } else {
        (None, None, None)
    };
    Ok(ReviewPacket {
        schema: VERDICT_SCHEMA,
        gate: GATE_VERSION,
        repo,
        id: entry.id.clone(),
        review_hash,
        nonce,
        expires,
        token,
        fenced: super::super::fenced_entry(entry),
        // A refused path is not shown, so the reviewer is never sent to it.
        anchors: if refused_path {
            Vec::new()
        } else {
            entry
                .anchors
                .iter()
                .filter(|anchor| anchor.hashed())
                .map(|anchor| super::super::inert_text(&anchor.render()))
                .collect()
        },
        gate_failures,
    })
}

/// A heading the reader dropped, because the entry looks like a secret or
/// does not parse, is reported as a gate failure and shows nothing.
fn refused_entry_packet(body: &str, id: &str, repo: String) -> Result<ReviewPacket, String> {
    if !has_heading(body, id) {
        return Err("engram_not_found_or_invalid".to_owned());
    }
    Ok(ReviewPacket {
        schema: VERDICT_SCHEMA,
        gate: GATE_VERSION,
        repo,
        id: id.to_owned(),
        review_hash: String::new(),
        nonce: None,
        expires: None,
        token: None,
        fenced: String::new(),
        anchors: Vec::new(),
        gate_failures: vec!["secret_like_or_invalid"],
    })
}

/// Carry provenance across one write the controller made to the entry
/// `ids[0]` (or an older id it replaced), from `before` to `after`. The new
/// text is recorded when this write created the entry, or when the text it
/// replaced was itself recorded, and the old record is then forgotten. An
/// entry that arrived any other way, such as in a commit, stays unrecorded
/// however often the controller touches it. A failure to record leaves the
/// lesson for a person.
pub(crate) fn carry_provenance(repo_root: &Path, before: &str, after: &str, ids: &[&str]) {
    let Some(id) = ids.first() else { return };
    let Some(repo) = local::repo_identity(repo_root) else {
        return;
    };
    let parsed = parse(after, Scope::Project);
    let Some(new) = parsed.entries.iter().find(|entry| entry.id == *id) else {
        return;
    };
    let provenance = Provenance::under(super::super::controller_home().as_deref());
    let old = parse(before, Scope::Project);
    let old = old
        .entries
        .iter()
        .find(|entry| ids.contains(&entry.id.as_str()));
    let held = match old {
        Some(old) => provenance.contains(&repo, &review_hash(old)),
        None => !ids.iter().any(|id| has_heading(before, id)),
    };
    if !held {
        return;
    }
    let new_hash = review_hash(new);
    if provenance.record(&repo, &new_hash).is_ok() {
        if let Some(old) = old.map(review_hash).filter(|old| *old != new_hash) {
            provenance.forget(&repo, &old);
        }
    }
}

fn has_heading(body: &str, id: &str) -> bool {
    let heading = format!("## {id}");
    body.lines().any(|line| line.trim_end() == heading)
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
    now: u64,
) -> Result<AutoOutcome, String> {
    let context = Context::new(repo_root, store, home);
    let seal = Seal::under(home);
    let reviewer = format!("{AUTO_REVIEWER} {GATE_VERSION}");
    let mut outcome = None;
    let mut accepted: Option<Outcome> = None;
    crate::lessons::update_project_lessons(repo_root, |body| {
        let parsed = parse(body, Scope::Project);
        let Some(entry) = parsed.entries.iter().find(|entry| entry.id == id) else {
            if has_heading(body, id) {
                outcome = Some(AutoOutcome {
                    id: id.to_owned(),
                    gate: GATE_VERSION,
                    accepted: false,
                    status: String::new(),
                    gate_failures: vec!["secret_like_or_invalid"],
                    verdict: "missing".to_owned(),
                    reason: None,
                    served: false,
                });
                return Ok(None);
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "engram_not_found_or_invalid",
            ));
        };
        let mut failures = gate(body, &parsed.entries, entry, &context);
        let repo = context.repo.clone().unwrap_or_default();
        let (verdict, reason) = match read_verdict(verdict_text, entry, &repo, &seal, now) {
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
            &context.acceptances,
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
        let hash = edited.accept.clone().unwrap_or_default();
        let bound = after
            .entries
            .iter()
            .find(|entry| entry.id == id)
            .is_some_and(|after| {
                review_hash(after) == before
                    && after.acceptance_hash() == hash
                    && after.accepted_by.as_deref() == Some(reviewer.as_str())
            });
        if !bound {
            let mut refused = result;
            refused.gate_failures.push("hash_not_bound");
            outcome = Some(refused);
            return Ok(None);
        }
        // Recorded before the file says `active`, so a failure here leaves
        // the candidate as it was and a retry starts clean.
        context.acceptances.record(&hash).map_err(|error| {
            std::io::Error::other(format!("engram_acceptance_not_recorded: {error}"))
        })?;
        accepted = Some(edited.outcome.clone());
        outcome = Some(result);
        Ok(Some(edited.body))
    })
    .map_err(|error| error.to_string())?;
    let mut result = outcome.ok_or_else(|| "engram_review_not_applied".to_owned())?;
    if let Some(written) = accepted {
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

/// Parse the verdict, check it names this lesson's current text in this
/// repository, then redeem its token. A token is checked last, so its nonce
/// is used up only by a verdict that is otherwise for this exact packet.
fn read_verdict(
    text: &str,
    entry: &Entry,
    repo: &str,
    seal: &Seal,
    now: u64,
) -> Result<Verdict, &'static str> {
    if text.len() > VERDICT_MAX_BYTES {
        return Err("verdict_malformed");
    }
    let verdict: Verdict = serde_json::from_str(text).map_err(|_| "verdict_malformed")?;
    if verdict.schema != VERDICT_SCHEMA || verdict.gate != GATE_VERSION {
        return Err("verdict_malformed");
    }
    let reason = verdict.reason.trim();
    if !matches!(verdict.verdict.as_str(), "accept" | "reject")
        || reason.is_empty()
        || reason.chars().count() > REASON_MAX_CHARS
        || crate::secrets::secret_like(reason)
    {
        return Err("verdict_malformed");
    }
    if verdict.id != entry.id {
        return Err("verdict_for_another_lesson");
    }
    if verdict.review_hash != review_hash(entry) {
        return Err("verdict_stale");
    }
    if repo.is_empty() || verdict.repo != repo {
        return Err("verdict_for_another_repository");
    }
    seal.redeem(
        &Binding {
            gate: GATE_VERSION,
            repo,
            id: &verdict.id,
            review_hash: &verdict.review_hash,
            nonce: &verdict.nonce,
            expires: verdict.expires,
        },
        &verdict.token,
        now,
    )?;
    Ok(verdict)
}

/// Every deterministic check that fails for `entry`, in a fixed order. A
/// refused anchor path ends the check at once, before any file is read or
/// any hash compared, so the answer is the same whatever the file holds.
fn gate(body: &str, entries: &[Entry], entry: &Entry, context: &Context<'_>) -> Vec<&'static str> {
    let mut checker = AnchorChecker::new(Some(context.repo_root), context.store);
    if entry.anchors.iter().any(|anchor| match anchor {
        Anchor::Selector { pattern } => crate::secrets::secret_path(pattern),
        Anchor::Lines { path, .. } | Anchor::Symbol { path, .. } => checker.refused(path),
    }) {
        return vec!["anchor_path_refused"];
    }
    let files = match source_files_reached(entry, context.repo_root) {
        Ok(files) => files,
        Err(code) => return vec![code],
    };
    let mut failures = Vec::new();
    if entry.status != "candidate" {
        failures.push("not_a_candidate");
    }
    let provenance = context
        .repo
        .as_deref()
        .is_some_and(|repo| context.provenance.contains(repo, &review_hash(entry)));
    if !provenance {
        failures.push("no_local_provenance");
    }
    if pending(&entry.lesson) {
        failures.push("lesson_pending");
    }
    failures.extend(anchor_failures(entry, &mut checker));
    if served_text_secret_like(entry) {
        failures.push("secret_like");
    }
    let raw = raw_entry(body, entry);
    let anchors: Vec<String> = entry.anchors.iter().map(Anchor::render).collect();
    let unsafe_text = std::iter::once(raw.as_str())
        .chain([entry.id.as_str(), &entry.kind, &entry.lesson])
        .chain(entry.task.as_deref())
        .chain(entry.triggers.iter().map(String::as_str))
        .chain(anchors.iter().map(String::as_str))
        .find_map(crate::text_safety::unsafe_text);
    failures.extend(unsafe_text);
    if entry.strength > AUTO_MAX_STRENGTH {
        failures.push("strength_too_high");
    }
    if group_full(entries, entry, &files, &context.acceptances) {
        failures.push("cap_group_full");
    }
    if !hash_binds_every_field(entry) {
        failures.push("hash_not_bound");
    }
    failures
}

/// At least one hashed anchor, and every one of them verified against the
/// current files.
fn anchor_failures(entry: &Entry, checker: &mut AnchorChecker<'_>) -> Vec<&'static str> {
    let mut failures = Vec::new();
    let hashed: Vec<&Anchor> = entry.anchors.iter().filter(|a| a.hashed()).collect();
    if hashed.is_empty() {
        failures.push("no_hashed_anchor");
    }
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

/// The repository source files `entry` can be served for: its hashed anchor
/// files, and every source file the indexer would read that one of its
/// selectors matches. A selector that matches no source file is refused like
/// a refused path, since its cap could not be counted.
fn source_files_reached(entry: &Entry, repo_root: &Path) -> Result<BTreeSet<String>, &'static str> {
    let mut files: BTreeSet<String> = entry
        .anchors
        .iter()
        .filter_map(|anchor| match anchor {
            Anchor::Lines { path, .. } | Anchor::Symbol { path, .. } => Some(path.clone()),
            Anchor::Selector { .. } => None,
        })
        .collect();
    let selectors: Vec<&Anchor> = entry
        .anchors
        .iter()
        .filter(|anchor| matches!(anchor, Anchor::Selector { .. }))
        .collect();
    if selectors.is_empty() {
        return Ok(files);
    }
    let sources = repository_sources(repo_root)?;
    for anchor in selectors {
        let alone = Entry {
            anchors: vec![anchor.clone()],
            triggers: Vec::new(),
            ..entry.clone()
        };
        let reached: Vec<&String> = sources
            .iter()
            .filter(|path| matches(&alone, &one_path(path)).0 > 0.0)
            .collect();
        if reached.is_empty() {
            return Err("anchor_path_refused");
        }
        files.extend(reached.into_iter().cloned());
    }
    Ok(files)
}

/// Files the indexer's walk reaches under `repo_root`, with its own ignore
/// rules, less secret paths, at most [`MAX_SOURCE_FILES`].
fn repository_sources(repo_root: &Path) -> Result<Vec<String>, &'static str> {
    let mut sources = Vec::new();
    for item in crate::indexer::source_walk_builder(repo_root).build() {
        let Ok(item) = item else { continue };
        if !item.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let Ok(relative) = item.path().strip_prefix(repo_root) else {
            continue;
        };
        let Some(relative) = relative.to_str() else {
            continue;
        };
        if hashed_target_refused(relative) {
            continue;
        }
        if sources.len() == MAX_SOURCE_FILES {
            return Err("too_many_source_files");
        }
        sources.push(relative.replace('\\', "/"));
    }
    Ok(sources)
}

fn one_path(path: &str) -> Selection {
    Selection {
        paths: vec![path.to_owned()],
        symbols: Vec::new(),
        triggers: Vec::new(),
        scope: ScopeFilter::Project,
        top: 1,
    }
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

/// The cap groups `entry` would fall in for a request that names any of
/// `files`: its task or own set, each trigger and symbol, and `path:` for each
/// file. The gate refuses when one of them already holds as many servable
/// lessons as one answer may serve, counted the same way for every other
/// lesson, so automatic accepts cannot build a flood under new spellings.
fn group_full(
    entries: &[Entry],
    entry: &Entry,
    files: &BTreeSet<String>,
    acceptances: &Acceptances,
) -> bool {
    let groups = groups_for(entry, files);
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for other in entries
        .iter()
        .filter(|other| other.id != entry.id && other.servable(acceptances))
    {
        for group in groups_for(other, files) {
            if groups.contains(&group) {
                *counts.entry(group).or_default() += 1;
            }
        }
    }
    counts.values().any(|count| *count >= MAX_PER_GROUP)
}

fn groups_for(entry: &Entry, files: &BTreeSet<String>) -> BTreeSet<String> {
    let mut matched: Vec<String> = files
        .iter()
        .filter(|file| matches(entry, &one_path(file)).0 > 0.0)
        .map(|file| format!("path:{file}"))
        .collect();
    matched.extend(
        entry
            .triggers
            .iter()
            .map(|trigger| format!("trigger:{trigger}")),
    );
    matched.extend(entry.anchors.iter().filter_map(|anchor| match anchor {
        Anchor::Symbol { name, .. } => Some(format!("symbol:{name}")),
        _ => None,
    }));
    cap_groups(entry, matched).into_iter().collect()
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
    type Hasher = fn(&Entry) -> String;
    type Tamper = fn(&str) -> String;
    thread_local! {
        pub static ACCEPT_HASH: Cell<Option<Hasher>> = const { Cell::new(None) };
        pub static TAMPER: Cell<Option<Tamper>> = const { Cell::new(None) };
    }
}

pub(crate) mod local;

#[cfg(test)]
mod tests;
