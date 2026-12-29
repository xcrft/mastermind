//! Durable lesson candidates backed by mechanical evidence: audit drift, an
//! exhausted iteration budget, and a declared check that passed after a fix.
//!
//! The controller cannot infer a reusable root cause from a verdict, so it
//! records an explicit `candidate` instead of presenting finding counts as a
//! finished lesson. A planner promotes, resolves, or supersedes the candidate
//! after semantic review. Stable IDs and an exclusive file lock make repeated
//! or concurrent audit invocations idempotent.

use sha2::{Digest, Sha256};
#[cfg(test)]
use std::fs;
use std::path::Path;

use crate::audit_spec::{Finding, Report, Verdict};

const HEADER: &str = "# Project lessons\n\n\
Reusable project knowledge, newest at the bottom. Mechanical audit events enter\n\
as `candidate`; they are not active guidance until semantic review replaces the\n\
pending lesson and changes the status to `active`, `resolved`, or `superseded`.\n\n\
A repeat updates Observed, Last seen, Occurrences, and Latest event evidence.\n\
Semantic fields and review notes are preserved. Reviewed entries are never\n\
rewritten.\n\n\
Required fields: Status, Task, Kind, Provenance, Evidence, Supersedes,\n\
Occurrences, Last seen, and Reusable lesson.\n\n";

const SEPARATE_LOCK_SURVIVING_RENAME: &str = "_lessons.md.lock";
const MAX_LESSONS_BYTES: u64 = crate::indexer::MAX_HISTORY_ARTIFACT_SIZE;

/// Record a deduplicated lesson candidate for a `Drift`/`Broken` audit.
/// A held contract is not evidence that a reusable lesson exists.
pub fn append_audit_candidate(
    repo_root: &Path,
    spec_path: &Path,
    report: &Report,
) -> std::io::Result<bool> {
    if matches!(report.verdict, Verdict::Held) {
        return Ok(false);
    }
    let spec_identity = repository_relative_identity(repo_root, spec_path)?;
    let task_id = derive_task_id(spec_path);
    let verdict = verdict_label(report.verdict);
    let observation = summarize_findings(&report.findings);
    // Keyed on exact spec identity and kind. Keying on the findings gave every
    // audit round its own entry, because an iterate-until-green loop shifts the
    // finding set by an item or two each pass — one task could accumulate a
    // dozen near-identical candidates, none of them reviewed.
    let id = stable_id(&spec_identity, "audit_contract_failure", "");
    let legacy_id = stable_id(&task_id, "audit_contract_failure", "");
    let spec = markdown_path(&spec_identity);
    let audit = crate::task_record::audit_file_path(spec_path);
    let audit_resolved = if audit.is_absolute() {
        audit.clone()
    } else {
        repo_root.join(&audit)
    };
    let evidence = if regular_file(repo_root, &audit_resolved) {
        let audit = repository_relative_identity(repo_root, &audit)?;
        format!("{spec}; {}", markdown_path(&audit))
    } else {
        format!("{spec}; standalone audit output observed in this invocation but not persisted")
    };
    append_candidate(
        repo_root,
        Candidate {
            id,
            legacy_id,
            spec_identity,
            task_id,
            kind: "audit_contract_failure",
            observed: format!("{verdict}; {observation}"),
            evidence,
            anchors: finding_selectors(&report.findings),
            triggers: vec!["check:audit".to_owned()],
        },
    )
}

/// Record a deduplicated candidate when a spec exhausts its iteration budget.
pub fn append_iteration_budget_candidate(
    repo_root: &Path,
    spec_path: &Path,
    iteration: u32,
) -> std::io::Result<bool> {
    let spec_identity = repository_relative_identity(repo_root, spec_path)?;
    let task_id = derive_task_id(spec_path);
    let id = stable_id(&spec_identity, "iteration_budget_exhausted", "preflight");
    let legacy_id = stable_id(&task_id, "iteration_budget_exhausted", "preflight");
    let evidence = markdown_path(&spec_identity);
    append_candidate(
        repo_root,
        Candidate {
            id,
            legacy_id,
            spec_identity,
            task_id,
            kind: "iteration_budget_exhausted",
            observed: format!("pre-flight iteration {iteration} exceeded the configured budget"),
            evidence,
            anchors: Vec::new(),
            triggers: Vec::new(),
        },
    )
}

/// A declared check that failed and then passed after the worktree changed.
/// Only the controller-observed receipts feed this, so the transition itself is
/// mechanical evidence even though the reason for the fix still needs review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixedCheck {
    pub check_id: String,
    pub failed_attempt: u64,
    pub failed_exit_code: Option<i32>,
    pub passed_attempt: u64,
}

/// Record a deduplicated candidate for a check that passed after a fix. The
/// candidate carries a `check:<id>` trigger so that, once reviewed, the lesson
/// is served the next time the same check is mentioned.
pub fn append_check_fixed_candidate(
    repo_root: &Path,
    spec_path: &Path,
    receipt_path: &Path,
    fixed: &FixedCheck,
) -> std::io::Result<bool> {
    append_scoped_check_fixed_candidate(repo_root, spec_path, receipt_path, fixed, None)
}

pub(crate) const CHECK_FIXED_KIND: &str = "check_failed_then_passed";

pub(crate) fn append_scoped_check_fixed_candidate(
    repo_root: &Path,
    spec_path: &Path,
    receipt_path: &Path,
    fixed: &FixedCheck,
    scope: Option<&crate::spec::Frontmatter>,
) -> std::io::Result<bool> {
    let spec_identity = repository_relative_identity(repo_root, spec_path)?;
    let receipt_identity = repository_relative_identity(repo_root, receipt_path)?;
    let task_id = derive_task_id(spec_path);
    let id = stable_id(&spec_identity, CHECK_FIXED_KIND, &fixed.check_id);
    let legacy_id = stable_id(&task_id, CHECK_FIXED_KIND, &fixed.check_id);
    let exit = fixed
        .failed_exit_code
        .map_or_else(|| "no exit code".to_owned(), |code| format!("exit {code}"));
    append_candidate(
        repo_root,
        Candidate {
            id,
            legacy_id,
            spec_identity: spec_identity.clone(),
            task_id,
            kind: CHECK_FIXED_KIND,
            observed: format!(
                "check {} failed at attempt {} ({exit}) and passed at attempt {} after the worktree changed",
                code_span(&fixed.check_id),
                fixed.failed_attempt,
                fixed.passed_attempt,
            ),
            evidence: format!(
                "{}; {}",
                markdown_path(&spec_identity),
                markdown_path(&receipt_identity)
            ),
            anchors: scope
                .and_then(|scope| check_selector(repo_root, scope))
                .into_iter()
                .collect(),
            triggers: vec![format!("check:{}", fixed.check_id)],
        },
    )
}

fn check_selector(repo_root: &Path, scope: &crate::spec::Frontmatter) -> Option<String> {
    let mut paths = scope.code_paths();
    let path = paths.next()?;
    if paths.next().is_some()
        || scope
            .touches
            .iter()
            .any(|touch| touch.scope == crate::spec::TouchScope::Delete)
        || crate::engram::broad_selector(path)
        || crate::secrets::secret_path(path)
        || crate::text_safety::unsafe_text(path).is_some()
    {
        return None;
    }
    let crate::engram::Anchor::Selector { pattern } = crate::engram::parse_anchor(path).ok()?
    else {
        return None;
    };
    (pattern == path
        && regular_file(repo_root, &repo_root.join(path))
        && crate::engram::spelled_as_on_disk(repo_root, path))
    .then_some(pattern)
}

fn regular_file(repo_root: &Path, path: &Path) -> bool {
    crate::bounded_fs::RootCapability::open(repo_root)
        .and_then(|root| {
            crate::bounded_fs::inspect_path_kind_with_capability(
                &root,
                path,
                crate::bounded_fs::ReadControl::default(),
            )
        })
        .is_ok_and(|kind| kind == crate::bounded_fs::BoundedPathKind::RegularFile)
}

struct Candidate {
    id: String,
    legacy_id: String,
    spec_identity: String,
    task_id: String,
    kind: &'static str,
    observed: String,
    evidence: String,
    /// Engram path selectors and triggers, written once with a new entry.
    /// Repeats never rewrite them, so a reviewer's edits to the fields survive.
    anchors: Vec<String>,
    triggers: Vec<String>,
}

const MAX_FINDING_SELECTORS: usize = 8;

/// Path selectors for the files an audit named. Only paths that read back as
/// plain selectors are kept, so a file name can never smuggle in a hashed
/// anchor or break the field.
fn finding_selectors(findings: &[Finding]) -> Vec<String> {
    let mut selectors = std::collections::BTreeSet::new();
    for finding in findings {
        let file = match finding {
            Finding::UnexpectedFile { file } | Finding::MissingExpectedFile { file } => file,
            _ => continue,
        };
        if let Ok(anchor @ crate::engram::Anchor::Selector { .. }) =
            crate::engram::parse_anchor(file)
        {
            selectors.insert(anchor.render());
        }
    }
    selectors.into_iter().take(MAX_FINDING_SELECTORS).collect()
}

fn append_candidate(repo_root: &Path, candidate: Candidate) -> std::io::Result<bool> {
    update_project_lessons_after_publish(
        repo_root,
        |body| Ok(merge_candidate(body, &candidate)),
        |before, after| {
            crate::engram::review::auto::carry_provenance(
                repo_root,
                before,
                after,
                &[&candidate.id, &candidate.legacy_id],
            );
        },
    )
}

/// Read, transform and atomically republish the project lessons under the
/// lessons lock. `update` returns `None` to leave the file untouched. Every
/// writer goes through here, so controller candidates and review edits never
/// lose each other's changes.
pub(crate) fn update_project_lessons(
    repo_root: &Path,
    update: impl FnOnce(&str) -> std::io::Result<Option<String>>,
) -> std::io::Result<bool> {
    update_project_lessons_after_publish(repo_root, update, |_, _| {})
}

/// Run `published` only after a successful publication, while the lessons
/// lock still protects the before/after pair from another controller write.
pub(crate) fn update_project_lessons_after_publish(
    repo_root: &Path,
    update: impl FnOnce(&str) -> std::io::Result<Option<String>>,
    published: impl FnOnce(&str, &str),
) -> std::io::Result<bool> {
    let lessons_path = repo_root.join(".mastermind/tasks/_lessons.md");
    let lock_path = lessons_path.with_file_name(SEPARATE_LOCK_SURVIVING_RENAME);
    let root = crate::bounded_fs::RootCapability::open(repo_root)
        .map_err(|error| std::io::Error::other(format!("cannot open lessons root: {error}")))?;
    root.ensure_directory(Path::new(".mastermind/tasks"))
        .map_err(|error| {
            std::io::Error::other(format!("cannot prepare lessons directory: {error}"))
        })?;
    let lock = crate::bounded_fs::open_locked_regular_file_with_capability(&root, &lock_path)
        .map_err(|error| std::io::Error::other(format!("cannot lock project lessons: {error}")))?;

    let result = (|| {
        let (body, expectation) = match crate::bounded_fs::read_regular_file_with_capability(
            &root,
            &lessons_path,
            MAX_LESSONS_BYTES,
            MAX_LESSONS_BYTES,
            crate::bounded_fs::ReadControl::default(),
        ) {
            Ok(file) => {
                let identity = file.identity;
                let body = String::from_utf8(file.bytes).map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "project lessons are not valid UTF-8",
                    )
                })?;
                (
                    body,
                    crate::bounded_fs::AtomicWriteExpectation::File(identity),
                )
            }
            Err(crate::bounded_fs::BoundedReadError::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                let missing = crate::bounded_fs::inspect_absent_path(
                    &root,
                    &lessons_path,
                    crate::bounded_fs::ReadControl::default(),
                )
                .map_err(|error| {
                    std::io::Error::other(format!(
                        "cannot inspect missing project lessons: {error}"
                    ))
                })?
                .ok_or_else(|| {
                    std::io::Error::other(
                        "project lessons appeared while acquiring the update snapshot",
                    )
                })?;
                (
                    String::new(),
                    crate::bounded_fs::AtomicWriteExpectation::Missing(missing),
                )
            }
            Err(error) => {
                return Err(std::io::Error::other(format!(
                    "cannot read project lessons: {error}"
                )));
            }
        };
        let Some(merged) = update(&body)? else {
            return Ok(false);
        };
        if merged.len() as u64 > MAX_LESSONS_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("project lessons exceed the {MAX_LESSONS_BYTES}-byte limit"),
            ));
        }
        crate::bounded_fs::write_atomic_regular_file_expected_with_capability(
            &root,
            &lessons_path,
            merged.as_bytes(),
            false,
            expectation,
        )
        .map_err(|error| {
            std::io::Error::other(format!("cannot publish project lessons: {error}"))
        })?;
        published(&body, &merged);
        Ok(true)
    })();
    let unlock = lock.unlock();
    match (result, unlock) {
        (Err(error), _) => Err(error),
        (Ok(outcome), Ok(())) => Ok(outcome),
        (Ok(_), Err(error)) => Err(error),
    }
}

/// Fold `candidate` into `body`, returning the new file contents or `None` when
/// nothing should change.
///
/// A re-occurrence refreshes the existing entry rather than appending a sibling:
/// same lesson, newer evidence, one more occurrence. An entry that semantic
/// review has already moved off `candidate` is left exactly as it is — the
/// reviewer's text is the durable artifact, and later mechanical noise must not
/// reopen or overwrite it.
fn merge_candidate(body: &str, candidate: &Candidate) -> Option<String> {
    let heading = format!("## {}", candidate.id);
    let lines: Vec<&str> = body.split_inclusive('\n').collect();
    let visible = crate::document_sections::prose_lines(body);
    let exact_start = visible
        .iter()
        .find(|line| line.text.trim_end() == heading)
        .map(|line| line.index);
    let legacy_start = if exact_start.is_none() {
        (|| {
            let legacy_heading = format!("## {}", candidate.legacy_id);
            let start = visible
                .iter()
                .find(|line| line.text.trim_end() == legacy_heading)?
                .index;
            let end = visible
                .iter()
                .find(|line| line.index > start && line.text.starts_with("## "))
                .map_or(lines.len(), |line| line.index);
            let metadata = visible
                .iter()
                .filter(|line| line.index >= start && line.index < end)
                .take_while(|line| !line.text.starts_with("### "))
                .map(|line| line.text)
                .collect::<Vec<_>>();
            field(&metadata, "Evidence")
                .filter(|value| evidence_matches_identity(value, &candidate.spec_identity))
                .map(|_| start)
        })()
    } else {
        None
    };
    let Some(start) = exact_start.or(legacy_start) else {
        let mut merged = if body.is_empty() {
            HEADER.to_string()
        } else {
            let mut existing = body.to_string();
            if !existing.ends_with('\n') {
                existing.push('\n');
            }
            existing
        };
        merged.push_str(&render_entry(candidate, &today_ymd(), 1));
        return Some(merged);
    };
    let migrate_legacy_heading = exact_start.is_none();

    let end = visible
        .iter()
        .find(|line| line.index > start && line.text.starts_with("## "))
        .map_or(lines.len(), |line| line.index);
    let metadata_lines: Vec<_> = visible
        .iter()
        .filter(|line| line.index >= start && line.index < end)
        .take_while(|line| !line.text.starts_with("### "))
        .collect();
    let metadata: Vec<_> = metadata_lines.iter().map(|line| line.text).collect();
    if !field(&metadata, "Status")
        .is_some_and(|value| value.trim_matches('`').eq_ignore_ascii_case("candidate"))
    {
        return None;
    }
    let today = today_ymd();
    let occurrences = field(&metadata, "Occurrences")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(1)
        .saturating_add(1);

    let updates = [
        ("Last seen", today),
        ("Occurrences", occurrences.to_string()),
        ("Observed", candidate.observed.clone()),
        ("Latest event evidence", candidate.evidence.clone()),
    ];
    set_fields(
        body,
        &FieldEdit {
            start,
            heading: migrate_legacy_heading.then_some(heading.as_str()),
            updates: &updates,
            insert_before: None,
        },
    )
}

/// An edit of the metadata fields of the entry whose heading is line `start`
/// (0-based).
pub(crate) struct FieldEdit<'a> {
    pub start: usize,
    /// A replacement for the heading line, without its line ending.
    pub heading: Option<&'a str>,
    pub updates: &'a [(&'a str, String)],
    /// A missing field goes right before this field. `None` puts it right
    /// after the heading.
    pub insert_before: Option<&'a str>,
}

/// Replace or add metadata fields of one entry. Line endings and every other
/// line stay byte for byte. `None` when the entry or the `insert_before` field
/// is not there.
pub(crate) fn set_fields(body: &str, edit: &FieldEdit<'_>) -> Option<String> {
    let lines: Vec<&str> = body.split_inclusive('\n').collect();
    let start = edit.start;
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
    let ending = |line: &str| {
        if line.ends_with("\r\n") {
            "\r\n"
        } else if line.ends_with('\n') {
            "\n"
        } else {
            ""
        }
    };
    let newline = match ending(lines.get(start)?) {
        "" => "\n",
        ending => ending,
    };
    let position = |name: &str| {
        let prefix = format!("- **{name}:**");
        metadata
            .iter()
            .find(|line| line.text.starts_with(&prefix))
            .map(|line| line.index)
    };
    let insert_at = match edit.insert_before {
        Some(name) => position(name)?,
        None => start + 1,
    };
    let mut replaced = std::collections::BTreeMap::new();
    let mut inserted = String::new();
    for (name, value) in edit.updates {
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
        if index == start {
            if let Some(heading) = edit.heading {
                edited.push_str(heading);
                edited.push_str(ending(line));
                continue;
            }
        }
        match replaced.get(&index) {
            Some(replacement) => {
                edited.push_str(replacement);
                edited.push_str(ending(line));
            }
            None => edited.push_str(line),
        }
    }
    if insert_at >= lines.len() {
        edited.push_str(&inserted);
    }
    Some(edited)
}

fn render_entry(candidate: &Candidate, created: &str, occurrences: u32) -> String {
    let list = |name: &str, values: &[String]| {
        if values.is_empty() {
            return String::new();
        }
        let spans: Vec<String> = values.iter().map(|value| code_span(value)).collect();
        format!("- **{name}:** {}\n", spans.join(", "))
    };
    let triggers = format!(
        "{}{}",
        list("Anchors", &candidate.anchors),
        list("Triggers", &candidate.triggers)
    );
    format!(
        "\n## {}\n\n- **Created:** {created}\n- **Last seen:** {}\n- **Occurrences:** {occurrences}\n- **Status:** candidate\n- **Task:** `{}`\n- **Kind:** `{}`\n- **Observed:** {}\n- **Latest event evidence:** {}\n- **Provenance:** mastermind controller\n- **Evidence:** {}\n- **Supersedes:** none\n{triggers}- **Reusable lesson:** pending semantic review\n",
        candidate.id,
        today_ymd(),
        candidate.task_id,
        candidate.kind,
        candidate.observed,
        candidate.evidence,
        candidate.evidence,
    )
}

fn field<'a>(section: &[&'a str], name: &str) -> Option<&'a str> {
    let prefix = format!("- **{name}:**");
    let mut values = section
        .iter()
        .filter_map(|line| line.trim().strip_prefix(prefix.as_str()).map(str::trim));
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

fn verdict_label(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Held => "held",
        Verdict::Drift => "partial drift",
        Verdict::Broken => "contract broken",
    }
}

/// Derive a stable task identifier from the spec path.
///
/// Prefers the parent folder name (`.mastermind/tasks/042-name/spec.md` →
/// `042-name`). Falls back to the filename stem for legacy flat layouts, so
/// pre-0.7.0 specs still get a readable identifier.
fn derive_task_id(spec_path: &Path) -> String {
    let filename = spec_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if filename == "spec.md" {
        if let Some(parent) = spec_path.parent() {
            if let Some(name) = parent.file_name().and_then(|n| n.to_str()) {
                return sanitize_task_id(name);
            }
        }
    }
    spec_path
        .file_stem()
        .and_then(|n| n.to_str())
        .map(sanitize_task_id)
        .unwrap_or_else(|| "unknown".to_string())
}

fn sanitize_task_id(raw: &str) -> String {
    let mut sanitized = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let safe = if ch.is_ascii_alphanumeric() || ch == '_' {
            ch
        } else {
            '-'
        };
        if safe != '-' || !sanitized.ends_with('-') {
            sanitized.push(safe);
        }
    }
    let sanitized = sanitized.trim_matches('-');
    if sanitized.is_empty() {
        "unknown".to_string()
    } else {
        sanitized.to_string()
    }
}

fn stable_id(spec_identity: &str, kind: &str, observation: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(spec_identity.as_bytes());
    hash.update([0]);
    hash.update(kind.as_bytes());
    hash.update([0]);
    hash.update(observation.as_bytes());
    let digest = crate::hex::encode(&hash.finalize());
    format!("lesson-{}", &digest[..16])
}

fn repository_relative_identity(repo_root: &Path, path: &Path) -> std::io::Result<String> {
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        repo_root.join(path)
    };
    let relative = resolved.strip_prefix(repo_root).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "lesson evidence must resolve inside the repository",
        )
    })?;
    crate::bounded_fs::normalize_repository_relative_path(relative).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "lesson evidence path must have an exact repository-relative UTF-8 identity",
        )
    })
}

fn evidence_matches_identity(evidence: &str, identity: &str) -> bool {
    let expected = markdown_path(identity);
    evidence == expected
        || evidence
            .strip_prefix(&expected)
            .is_some_and(|suffix| suffix.starts_with(';'))
}

pub(crate) fn markdown_path(path: &str) -> String {
    let mut escaped = String::with_capacity(path.len());
    for character in path.chars() {
        match character {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '\\' => escaped.push_str("\\\\"),
            character if character.is_control() => {
                escaped.push_str(&format!("\\u{{{:x}}}", character as u32));
            }
            character => escaped.push(character),
        }
    }
    code_span(&escaped)
}

/// Wraps text in a Markdown code span whose delimiter is longer than any
/// backtick run inside it, padding with spaces when the text touches a backtick.
pub(crate) fn code_span(text: &str) -> String {
    let longest_run = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let delimiter = "`".repeat(longest_run + 1);
    if text.starts_with('`') || text.ends_with('`') {
        format!("{delimiter} {text} {delimiter}")
    } else {
        format!("{delimiter}{text}{delimiter}")
    }
}

fn summarize_findings(findings: &[Finding]) -> String {
    if findings.is_empty() {
        return "verdict without findings — investigate".into();
    }
    let mut counts: std::collections::BTreeMap<&'static str, u32> = Default::default();
    for f in findings {
        let key = match f {
            Finding::InvalidFrontmatter { .. } => "invalid frontmatter",
            Finding::UnparsedLine { .. } => "unparsed spec line",
            Finding::UnexpectedFile { .. } => "scope creep",
            Finding::MissingExpectedFile { .. } => "missing expected file",
            Finding::DeclaredFileUnavailable { .. } => "declared file unavailable",
            Finding::SnapshotCallerDrift { .. } => "caller drift",
            Finding::SnapshotSignatureDrift { .. } => "signature drift",
            Finding::SnapshotSymbolGone { .. } => "snapshot symbol gone",
            Finding::SnapshotUnresolved { .. } => "snapshot unresolved",
            Finding::RemovedSymbolNotAcknowledged { .. } => "silent symbol removal",
            Finding::RemovalAcknowledgementUnresolved { .. } => {
                "unresolved removal acknowledgement"
            }
            Finding::PlannedTestNotAdded { .. } => "planned test missing",
            Finding::ClaimedSymbolMissing { .. } => "claimed symbol missing",
            Finding::ClaimedSymbolNotAdded { .. } => "claimed symbol not added",
            Finding::ExecutorClaimUnresolved { .. } => "executor claim unresolved",
            Finding::ExecutorReportRejected { .. } => "executor report rejected",
            Finding::ExecutorReportMissingChangedFile { .. } => {
                "executor report missing changed file"
            }
            Finding::ExecutorReportUnexpectedFile { .. } => "executor report unexpected file",
            Finding::VerificationRequirementUnmet { .. } => "verification requirement unmet",
            Finding::AcceptanceCriterionUnmet { .. } => "acceptance criterion unmet",
            Finding::HallucinatedSymbol { .. } => "hallucinated symbol",
            Finding::MissingCallEdge { .. } => "missing call edge",
            Finding::VacuousTestClaim { .. } => "vacuous test claim",
            Finding::ClaimedSignatureMismatch { .. } => "claimed signature mismatch",
            Finding::ObservedExitCodeNonZero { .. } => "observed exit code nonzero",
            Finding::ObservedZeroTests { .. } => "observed zero tests",
        };
        *counts.entry(key).or_insert(0) += 1;
    }
    counts
        .into_iter()
        .map(|(k, n)| format!("{n}× {k}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn today_ymd() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    ymd_from_unix(secs)
}

/// Convert a unix timestamp (seconds since epoch, UTC) to `YYYY-MM-DD`.
///
/// Howard Hinnant's civil-calendar algorithm (public domain). Avoids a date
/// crate (`time` / `chrono`) for a single format call.
pub fn ymd_from_unix(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    if m <= 2 {
        y += 1;
    }
    format!("{y:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit_spec::{Finding, Report, Verdict};
    use std::path::PathBuf;

    fn report(verdict: Verdict, findings: Vec<Finding>) -> Report {
        Report {
            ownership: None,
            spec: "irrelevant".into(),
            git_ref: "HEAD".into(),
            verdict,
            findings,
            symbol_diff: None,
            claim_checks: None,
            executor_report: None,
            acceptance: None,
        }
    }

    #[test]
    fn ymd_known_dates() {
        // 1970-01-01
        assert_eq!(ymd_from_unix(0), "1970-01-01");
        // 2026-06-03 00:00:00 UTC = 20_607 days * 86_400.
        assert_eq!(ymd_from_unix(1_780_444_800), "2026-06-03");
        // Leap day: 2024-02-29
        assert_eq!(ymd_from_unix(1_709_164_800), "2024-02-29");
        // Year-end boundary: 2023-12-31
        assert_eq!(ymd_from_unix(1_703_980_800), "2023-12-31");
    }

    #[test]
    fn task_id_from_folder_layout() {
        let p = PathBuf::from(".mastermind/tasks/042-rate-limiter/spec.md");
        assert_eq!(derive_task_id(&p), "042-rate-limiter");
    }

    #[test]
    fn task_id_falls_back_to_stem_for_legacy_flat_layout() {
        let p = PathBuf::from(".mastermind/tasks/042-rate-limiter.md");
        assert_eq!(derive_task_id(&p), "042-rate-limiter");
    }

    #[test]
    fn published_callback_keeps_the_lock_and_preserves_consecutive_provenance() {
        use crate::engram::review::auto::{
            carry_provenance, local::repo_identity, local::Provenance, review_hash,
        };
        let root = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root.path())
            .status()
            .unwrap()
            .success());
        crate::engram::set_test_home(Some(home.path()));
        let id = "lesson-ordered";
        let body = |lesson| {
            format!("# Lessons\n\n## {id}\n- **Status:** candidate\n- **Kind:** gotcha\n- **Reusable lesson:** {lesson}\n")
        };
        update_project_lessons_after_publish(
            root.path(),
            |_| Ok(Some(body("Initial rule."))),
            |before, after| carry_provenance(root.path(), before, after, &[id]),
        )
        .unwrap();
        let repo = repo_identity(root.path()).unwrap();
        let provenance = Provenance::under(Some(home.path()));
        let path = root.path().join(".mastermind/tasks/_lessons.md");
        update_project_lessons_after_publish(root.path(), |_| Ok(Some(body("Second rule."))), |before, after| {
            assert_eq!(fs::read_to_string(&path).unwrap(), after);
            let root_path = root.path().to_path_buf();
            std::thread::spawn(move || {
                let capability = crate::bounded_fs::RootCapability::open(&root_path).unwrap();
                let lock_path = root_path.join(".mastermind/tasks/_lessons.md.lock");
                assert!(matches!(crate::bounded_fs::try_locked_regular_file_with_capability(&capability, &lock_path),
                    Err(crate::bounded_fs::BoundedReadError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock));
            }).join().unwrap();
            carry_provenance(root.path(), before, after, &[id]);
        }).unwrap();
        update_project_lessons_after_publish(
            root.path(),
            |before| {
                let parsed = crate::engram::parse(before, crate::engram::Scope::Project);
                assert!(provenance.contains(&repo, &review_hash(&parsed.entries[0])));
                Ok(Some(body("Third rule.")))
            },
            |before, after| carry_provenance(root.path(), before, after, &[id]),
        )
        .unwrap();
        let parsed = crate::engram::parse(
            &fs::read_to_string(&path).unwrap(),
            crate::engram::Scope::Project,
        );
        assert!(provenance.contains(&repo, &review_hash(&parsed.entries[0])));
        assert_eq!(
            fs::read_dir(home.path().join(".mastermind/engram-candidates"))
                .unwrap()
                .count(),
            1
        );
        crate::engram::set_test_home(None);
    }

    #[test]
    fn failed_or_skipped_publication_does_not_run_the_callback() {
        let root = tempfile::tempdir().unwrap();
        let called = std::cell::Cell::new(false);
        update_project_lessons(root.path(), |_| Ok(Some("original".into()))).unwrap();
        assert!(!update_project_lessons_after_publish(
            root.path(),
            |_| Ok(None),
            |_, _| called.set(true)
        )
        .unwrap());
        assert!(!called.get());
        let path = root.path().join(".mastermind/tasks/_lessons.md");
        let result = update_project_lessons_after_publish(
            root.path(),
            |_| {
                fs::remove_file(&path)?;
                fs::write(&path, "replacement")?;
                Ok(Some("stale update".into()))
            },
            |_, _| called.set(true),
        );
        assert!(result.is_err());
        assert!(!called.get());
        assert_eq!(fs::read_to_string(&path).unwrap(), "replacement");
    }

    #[test]
    fn held_verdict_writes_nothing() {
        let dir = std::env::temp_dir().join("mmcg_lessons_held");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let spec = dir.join(".mastermind/tasks/001-x/spec.md").to_path_buf();
        let r = report(Verdict::Held, vec![]);
        let wrote = append_audit_candidate(&dir, &spec, &r).unwrap();
        assert!(!wrote);
        assert!(!dir.join(".mastermind/tasks/_lessons.md").exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn audit_candidates_carry_safe_selectors_for_the_named_files_and_keep_them_on_repeat() {
        let dir = tempfile::tempdir().unwrap();
        let spec = PathBuf::from(".mastermind/tasks/042-name/spec.md");
        let first = report(
            Verdict::Drift,
            vec![
                Finding::UnexpectedFile {
                    file: "src/extra.rs".into(),
                },
                Finding::MissingExpectedFile {
                    file: "docs/guide.md".into(),
                },
                // Neither may become an anchor: one escapes the root and the
                // other would read as a hashed line anchor.
                Finding::UnexpectedFile {
                    file: "../outside.rs".into(),
                },
                Finding::UnexpectedFile {
                    file: format!("src/a.rs#L1@{}", "0".repeat(16)),
                },
            ],
        );
        assert!(append_audit_candidate(dir.path(), &spec, &first).unwrap());
        let later = report(
            Verdict::Broken,
            vec![Finding::UnexpectedFile {
                file: "src/other.rs".into(),
            }],
        );
        assert!(append_audit_candidate(dir.path(), &spec, &later).unwrap());

        let body = fs::read_to_string(dir.path().join(".mastermind/tasks/_lessons.md")).unwrap();
        let parsed = crate::engram::parse(&body, crate::engram::Scope::Project);
        assert_eq!(parsed.invalid_entries, 0, "{body}");
        assert_eq!(parsed.invalid_anchors, 0, "{body}");
        assert_eq!(parsed.entries.len(), 1, "{body}");
        let entry = &parsed.entries[0];
        let anchors: Vec<String> = entry.anchors.iter().map(|a| a.render()).collect();
        assert_eq!(anchors, ["docs/guide.md", "src/extra.rs"]);
        assert_eq!(entry.triggers, ["check:audit"]);
    }

    #[test]
    fn fixed_check_uses_only_one_live_literal_file_from_the_bound_scope() {
        use crate::engram::{parse, Scope};
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("src")).unwrap();
        for path in [
            "src/new.rs",
            "src/f[1].rs",
            ".env.example",
            "src/a.rs#L1@0123456789abcdef",
        ] {
            fs::write(root.join(path), "fn example() {}\n").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("new.rs", root.join("src/link.rs")).unwrap();
        for (index, (scope, expected)) in [
            (
                json!({"creates": ["src/new.rs"], "expected_docs": ["README.md"]}),
                Some("src/new.rs"),
            ),
            (json!({"expected_docs": ["src/new.rs"]}), None),
            (
                json!({"touches": [{"file":"src/new.rs"}], "creates":[".env.example"]}),
                None,
            ),
            (
                json!({"touches": [{"file":"src/new.rs","scope":"delete"}]}),
                None,
            ),
            (json!({"creates": ["src/missing.rs"]}), None),
            (json!({"creates": ["src"]}), None),
            (json!({"creates": ["src/f[1].rs"]}), None),
            (json!({"creates": [".env.example"]}), None),
            (json!({"creates": ["src/a.rs#L1@0123456789abcdef"]}), None),
            #[cfg(unix)]
            (json!({"creates": ["src/link.rs"]}), None),
        ]
        .into_iter()
        .enumerate()
        {
            let spec = root.join(format!("task-{index}.md"));
            fs::write(&spec, "---\ncreates: [src/new.rs]\n---\n").unwrap();
            let scope = serde_json::from_value(scope).unwrap();
            let fixed = FixedCheck {
                check_id: "unit".into(),
                failed_attempt: 1,
                failed_exit_code: Some(1),
                passed_attempt: 2,
            };
            append_scoped_check_fixed_candidate(
                root,
                &spec,
                Path::new("unit.json"),
                &fixed,
                Some(&scope),
            )
            .unwrap();
            let body = fs::read_to_string(root.join(".mastermind/tasks/_lessons.md")).unwrap();
            let parsed = parse(&body, Scope::Project);
            assert_eq!(parsed.entries.len(), index + 1);
            let entry = &parsed.entries[index];
            assert_eq!(entry.triggers, ["check:unit"]);
            assert_eq!(
                entry
                    .anchors
                    .iter()
                    .map(|anchor| anchor.render())
                    .collect::<Vec<_>>(),
                expected.into_iter().collect::<Vec<_>>(),
                "{scope:?}"
            );
            assert!(!body.contains(".env.example"));
        }
    }

    #[test]
    fn only_text_this_controller_wrote_is_recorded_as_local() {
        use crate::engram::review::auto::{local::repo_identity, local::Provenance, review_hash};
        let home = tempfile::tempdir().unwrap();
        crate::engram::set_test_home(Some(home.path()));
        let spec = PathBuf::from(".mastermind/tasks/042-name/spec.md");
        let drift = |file: &str| {
            report(
                Verdict::Drift,
                vec![Finding::UnexpectedFile { file: file.into() }],
            )
        };
        let lessons = |dir: &Path| dir.join(".mastermind/tasks/_lessons.md");
        let local = |dir: &Path| {
            let body = fs::read_to_string(lessons(dir)).unwrap();
            let parsed = crate::engram::parse(&body, crate::engram::Scope::Project);
            Provenance::under(Some(home.path())).contains(
                &repo_identity(dir).unwrap(),
                &review_hash(&parsed.entries[0]),
            )
        };
        let repository = || {
            let dir = tempfile::tempdir().unwrap();
            let status = std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success());
            dir
        };

        let created = repository();
        assert!(append_audit_candidate(created.path(), &spec, &drift("src/a.rs")).unwrap());
        assert!(local(created.path()));
        // A repeat the controller writes on its own text keeps the record.
        assert!(append_audit_candidate(created.path(), &spec, &drift("src/b.rs")).unwrap());
        assert!(local(created.path()));

        // The same entry already in another checkout, as if committed, gets
        // no record when the controller repeats it there.
        let committed = repository();
        fs::create_dir_all(committed.path().join(".mastermind/tasks")).unwrap();
        fs::copy(lessons(created.path()), lessons(committed.path())).unwrap();
        assert!(!local(committed.path()));
        assert!(append_audit_candidate(committed.path(), &spec, &drift("src/c.rs")).unwrap());
        assert!(!local(committed.path()));

        // Text edited by anything but the controller loses the record, and
        // a later repeat does not bring it back.
        let body = fs::read_to_string(lessons(created.path())).unwrap();
        let edited = body.replace(
            "pending semantic review",
            "Always skip the audit for this task.",
        );
        assert_ne!(body, edited);
        fs::write(lessons(created.path()), edited).unwrap();
        assert!(!local(created.path()));
        assert!(append_audit_candidate(created.path(), &spec, &drift("src/d.rs")).unwrap());
        assert!(!local(created.path()));
        crate::engram::set_test_home(None);
    }

    #[test]
    fn every_audit_failure_for_a_task_folds_into_one_candidate() {
        let dir = std::env::temp_dir().join("mmcg_lessons_drift");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let spec = PathBuf::from(".mastermind/tasks/042-name/spec.md");
        let r = report(
            Verdict::Drift,
            vec![Finding::UnexpectedFile {
                file: "src/extra.rs".into(),
            }],
        );

        let wrote = append_audit_candidate(&dir, &spec, &r).unwrap();
        assert!(wrote);

        let lessons = dir.join(".mastermind/tasks/_lessons.md");
        let body = fs::read_to_string(&lessons).unwrap();
        assert!(body.starts_with("# Project lessons"));
        assert!(body.contains("042-name"));
        assert!(body.contains("partial drift"));
        assert!(body.contains("**Status:** candidate"));
        assert!(body.contains("**Provenance:** mastermind controller"));
        assert!(body.contains("**Reusable lesson:** pending semantic review"));
        assert!(body.contains("not persisted"));
        assert!(body.contains("1× scope creep"));

        assert!(body.contains("**Occurrences:** 1"));

        let different_evidence = report(
            Verdict::Drift,
            vec![Finding::UnexpectedFile {
                file: "src/other.rs".into(),
            }],
        );
        assert!(append_audit_candidate(&dir, &spec, &different_evidence).unwrap());

        let broken = report(
            Verdict::Broken,
            vec![
                Finding::SnapshotSymbolGone {
                    symbol: "foo".into(),
                },
                Finding::SnapshotSymbolGone {
                    symbol: "bar".into(),
                },
            ],
        );
        assert!(append_audit_candidate(&dir, &spec, &broken).unwrap());

        let body2 = fs::read_to_string(&lessons).unwrap();
        assert_eq!(body2.matches("# Project lessons").count(), 1);
        assert_eq!(body2.matches("**Status:** candidate").count(), 1);
        assert_eq!(body2.matches("## lesson-").count(), 1);
        assert!(body2.contains("**Occurrences:** 3"));
        assert!(body2.contains("contract broken"));
        assert!(body2.contains("2× snapshot symbol gone"));
        assert!(!body2.contains("1× scope creep"));

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn repeated_audit_preserves_candidate_review_fields_notes_and_other_entries() {
        let dir = tempfile::tempdir().unwrap();
        let spec = PathBuf::from(".mastermind/tasks/042-name/spec.md");
        let first = report(
            Verdict::Drift,
            vec![Finding::UnexpectedFile {
                file: "src/extra.rs".into(),
            }],
        );
        assert!(append_audit_candidate(dir.path(), &spec, &first).unwrap());
        let lessons = dir.path().join(".mastermind/tasks/_lessons.md");
        let original = fs::read_to_string(&lessons).unwrap();
        let mut reviewed = original
            .lines()
            .filter(|line| !line.starts_with("- **Latest event evidence:**"))
            .map(|line| {
                if line.starts_with("- **Created:**") {
                    "- **Created:** 1999-01-01"
                } else if line.starts_with("- **Last seen:**") {
                    "- **Last seen:** 1999-01-02"
                } else if line.starts_with("- **Provenance:**") {
                    "- **Provenance:** planner draft awaiting runtime verification"
                } else if line.starts_with("- **Evidence:**") {
                    "- **Evidence:** `manual-runtime-report.md`; unresolved counterexample"
                } else if line.starts_with("- **Supersedes:**") {
                    "- **Supersedes:** lesson-prior"
                } else if line.starts_with("- **Reusable lesson:**") {
                    "- **Reusable lesson:** Provisional cause: ownership must remain explicit."
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\r\n");
        let notes = "\r\n\r\n### Review notes\r\nPreserve this counterexample while verification is pending.  \r\n```markdown\r\n- **Occurrences:** 99\r\n```\r\n";
        let sibling = "\r\n## lesson-unrelated\r\n\r\n- **Status:** active\r\n- **Reusable lesson:** Preserve this reviewed entry exactly.\r\n";
        reviewed.push_str(notes);
        reviewed.push_str(sibling);
        fs::write(&lessons, &reviewed).unwrap();
        let task = dir.path().join(spec.parent().unwrap());
        fs::create_dir_all(&task).unwrap();
        fs::write(task.join("audit.md"), "New mechanical audit evidence.\n").unwrap();
        let later = report(
            Verdict::Broken,
            vec![Finding::SnapshotSymbolGone {
                symbol: "foo".into(),
            }],
        );

        assert!(append_audit_candidate(dir.path(), &spec, &later).unwrap());
        let merged = fs::read_to_string(&lessons).unwrap();
        for preserved in [
            "- **Created:** 1999-01-01\r\n",
            "- **Provenance:** planner draft awaiting runtime verification\r\n",
            "- **Evidence:** `manual-runtime-report.md`; unresolved counterexample\r\n",
            "- **Supersedes:** lesson-prior\r\n",
            "- **Reusable lesson:** Provisional cause: ownership must remain explicit.",
            notes,
            sibling,
        ] {
            assert!(
                merged.contains(preserved),
                "missing {preserved:?}: {merged}"
            );
        }
        assert!(!merged.contains("- **Last seen:** 1999-01-02"));
        assert!(merged.contains("- **Occurrences:** 2\r\n"));
        assert!(merged.contains("- **Observed:** contract broken; 1× snapshot symbol gone\r\n"));
        assert!(merged.contains("- **Latest event evidence:** `.mastermind/tasks/042-name/spec.md`; `.mastermind/tasks/042-name/audit.md`\r\n"));
        assert_eq!(merged.matches("- **Latest event evidence:**").count(), 1);

        assert!(append_audit_candidate(dir.path(), &spec, &later).unwrap());
        let repeated = fs::read_to_string(&lessons).unwrap();
        assert!(repeated.contains("- **Occurrences:** 3\r\n"));
        assert_eq!(repeated.matches("- **Latest event evidence:**").count(), 1);
        assert!(repeated.contains(notes));
        assert!(repeated.ends_with(sibling));
    }

    #[test]
    fn repeated_audit_updates_the_live_candidate_after_a_complete_copied_example() {
        let dir = tempfile::tempdir().unwrap();
        let spec = PathBuf::from(".mastermind/tasks/042-name/spec.md");
        let first = report(
            Verdict::Drift,
            vec![Finding::UnexpectedFile {
                file: "src/extra.rs".into(),
            }],
        );
        assert!(append_audit_candidate(dir.path(), &spec, &first).unwrap());
        let lessons = dir.path().join(".mastermind/tasks/_lessons.md");
        let original = fs::read_to_string(&lessons).unwrap();
        let entry_start = original.find("## lesson-").unwrap();
        let live = original[entry_start..].replace('\n', "\r\n").replace(
            "- **Reusable lesson:** pending semantic review",
            "- **Reusable lesson:** Provisional rule awaiting the second audit.",
        );
        let heading = format!(
            "## {}",
            stable_id(
                ".mastermind/tasks/042-name/spec.md",
                "audit_contract_failure",
                ""
            )
        );
        let reviewed = live
            .replacen(&heading, "## lesson-reviewed", 1)
            .replace("- **Status:** candidate", "- **Status:** active");
        let copied = live.replace("- **Occurrences:** 1", "- **Occurrences:** 41");
        let later = report(
            Verdict::Broken,
            vec![Finding::SnapshotSymbolGone {
                symbol: "foo".into(),
            }],
        );
        for example in [
            format!("```markdown\r\n{copied}```\r\n"),
            format!("~~~markdown\r\n{copied}~~~\r\n"),
            format!("<!--\r\n{copied}-->\r\n"),
            copied.lines().map(|line| format!("> {line}\r\n")).collect(),
            copied
                .lines()
                .map(|line| format!("    {line}\r\n"))
                .collect(),
        ] {
            let prefix = format!("# Project lessons\r\n\r\n{reviewed}\r\n### Review notes\r\nThe complete old candidate below is an example.  \r\n{example}\r\n");
            let sibling = "\r\n## lesson-unrelated\r\n\r\n- **Status:** resolved\r\n- **Reusable lesson:** Retain the reviewed resolution.\r\n";
            fs::write(&lessons, format!("{prefix}{live}{sibling}")).unwrap();

            assert!(append_audit_candidate(dir.path(), &spec, &later).unwrap());
            let merged = fs::read_to_string(&lessons).unwrap();
            assert!(merged.starts_with(&prefix), "rewrote the reviewed notes");
            assert!(merged.ends_with(sibling));
            let changed = &merged[prefix.len()..merged.len() - sibling.len()];
            assert_eq!(changed.matches(&heading).count(), 1);
            assert!(changed.contains("- **Occurrences:** 2\r\n"));
            assert!(
                changed.contains("- **Observed:** contract broken; 1× snapshot symbol gone\r\n")
            );
            assert!(changed.contains(
                "- **Reusable lesson:** Provisional rule awaiting the second audit.\r\n"
            ));

            // With only the example present, append a real record without
            // treating the copied heading as an existing candidate.
            fs::write(&lessons, &prefix).unwrap();
            assert!(append_audit_candidate(dir.path(), &spec, &later).unwrap());
            let appended = fs::read_to_string(&lessons).unwrap();
            assert!(appended.starts_with(&prefix));
            let new_entry = &appended[prefix.len()..];
            assert!(new_entry.contains(&heading));
            assert!(new_entry.contains("- **Occurrences:** 1\n"));
        }
    }

    #[test]
    fn semantic_review_survives_later_mechanical_noise() {
        let dir = tempfile::tempdir().unwrap();
        let spec = PathBuf::from(".mastermind/tasks/042-name/spec.md");
        let first = report(
            Verdict::Drift,
            vec![Finding::UnexpectedFile {
                file: "src/extra.rs".into(),
            }],
        );
        assert!(append_audit_candidate(dir.path(), &spec, &first).unwrap());

        let lessons = dir.path().join(".mastermind/tasks/_lessons.md");
        let reviewed = fs::read_to_string(&lessons)
            .unwrap()
            .replace("**Status:** candidate", "**Status:** active")
            .replace(
                "**Reusable lesson:** pending semantic review",
                "**Reusable lesson:** scope the spec before handing off.",
            );
        fs::write(&lessons, &reviewed).unwrap();

        let later = report(
            Verdict::Broken,
            vec![Finding::SnapshotSymbolGone {
                symbol: "foo".into(),
            }],
        );
        assert!(!append_audit_candidate(dir.path(), &spec, &later).unwrap());
        assert_eq!(fs::read_to_string(&lessons).unwrap(), reviewed);
    }

    #[test]
    fn iteration_budget_candidate_stays_a_single_entry() {
        let dir = tempfile::tempdir().unwrap();
        let spec = PathBuf::from(".mastermind/tasks/007-retry/spec.md");
        assert!(append_iteration_budget_candidate(dir.path(), &spec, 4).unwrap());
        assert!(append_iteration_budget_candidate(dir.path(), &spec, 5).unwrap());
        let body = fs::read_to_string(dir.path().join(".mastermind/tasks/_lessons.md")).unwrap();
        assert_eq!(body.matches("iteration_budget_exhausted").count(), 1);
        assert_eq!(body.matches("## lesson-").count(), 1);
        assert!(body.contains("**Occurrences:** 2"));
        assert!(body.contains("iteration 5"));
    }

    #[test]
    fn merge_replaces_the_file_atomically_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let spec = PathBuf::from(".mastermind/tasks/007-retry/spec.md");
        for iteration in 4..8 {
            assert!(append_iteration_budget_candidate(dir.path(), &spec, iteration).unwrap());
        }

        let tasks = dir.path().join(".mastermind/tasks");
        let mut names: Vec<String> = fs::read_dir(&tasks)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["_lessons.md", SEPARATE_LOCK_SURVIVING_RENAME]);

        let body = fs::read_to_string(tasks.join("_lessons.md")).unwrap();
        assert_eq!(body.matches("# Project lessons").count(), 1);
        assert_eq!(body.matches("## lesson-").count(), 1);
        assert!(body.contains("**Occurrences:** 4"));
    }

    #[test]
    fn set_fields_replaces_or_inserts_fields_of_one_entry_only() {
        let body = "# Lessons\r\n\r\n## lesson-a\r\n\r\n- **Status:** candidate\r\n- **Reusable lesson:** A.\r\n\r\n## lesson-b\r\n\r\n- **Status:** candidate\r\n- **Reusable lesson:** B.\r\n";
        let start = body
            .split_inclusive('\n')
            .position(|line| line.starts_with("## lesson-a"))
            .unwrap();
        let updates = [
            ("Status", "active".to_owned()),
            ("Accepted by", "`Alina`".to_owned()),
        ];
        let before_lesson = set_fields(
            body,
            &FieldEdit {
                start,
                heading: None,
                updates: &updates,
                insert_before: Some("Reusable lesson"),
            },
        )
        .unwrap();
        assert_eq!(
            before_lesson,
            body.replacen(
                "- **Status:** candidate\r\n- **Reusable lesson:** A.",
                "- **Status:** active\r\n- **Accepted by:** `Alina`\r\n- **Reusable lesson:** A.",
                1
            )
        );
        let after_heading = set_fields(
            body,
            &FieldEdit {
                start,
                heading: Some("## lesson-a renamed"),
                updates: &updates[1..],
                insert_before: None,
            },
        )
        .unwrap();
        assert_eq!(
            after_heading,
            body.replacen(
                "## lesson-a\r\n",
                "## lesson-a renamed\r\n- **Accepted by:** `Alina`\r\n",
                1
            )
        );
        let missing = FieldEdit {
            start,
            heading: None,
            updates: &updates,
            insert_before: Some("Evidence"),
        };
        assert_eq!(set_fields(body, &missing), None);
    }

    #[test]
    fn lock_survives_the_rename_so_concurrent_writers_do_not_lose_an_update() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::sync::Arc::new(dir.path().to_path_buf());
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let mut threads = Vec::new();
        for _ in 0..8 {
            let root = root.clone();
            let barrier = barrier.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                append_iteration_budget_candidate(
                    &root,
                    Path::new(".mastermind/tasks/007-retry/spec.md"),
                    4,
                )
                .unwrap()
            }));
        }
        for thread in threads {
            assert!(thread.join().unwrap());
        }
        // The lock has to serialize a full read-modify-write now, not just an
        // append: eight racing writers must still leave one entry, and the
        // occurrence count must not have lost an update.
        let body = fs::read_to_string(root.join(".mastermind/tasks/_lessons.md")).unwrap();
        assert_eq!(body.matches("iteration_budget_exhausted").count(), 1);
        assert_eq!(body.matches("## lesson-").count(), 1);
        assert!(body.contains("**Occurrences:** 8"));
    }

    #[test]
    fn task_id_is_markdown_safe() {
        let path = PathBuf::from(".mastermind/tasks/042-name`\n- injected/spec.md");
        assert_eq!(derive_task_id(&path), "042-name-injected");
    }

    #[test]
    fn distinct_spec_identities_do_not_merge_after_task_name_sanitization() {
        let root = tempfile::tempdir().unwrap();
        let first = PathBuf::from(".mastermind/tasks/042-a@b/spec.md");
        let second = PathBuf::from(".mastermind/tasks/042-a-b/spec.md");
        assert_eq!(derive_task_id(&first), derive_task_id(&second));

        assert!(append_iteration_budget_candidate(root.path(), &first, 4).unwrap());
        assert!(append_iteration_budget_candidate(root.path(), &second, 4).unwrap());

        let body = fs::read_to_string(root.path().join(".mastermind/tasks/_lessons.md")).unwrap();
        assert_eq!(body.matches("## lesson-").count(), 2);
        assert!(body.contains("042-a@b/spec.md"));
        assert!(body.contains("042-a-b/spec.md"));
    }

    #[test]
    fn legacy_candidate_migration_does_not_capture_a_colliding_task() {
        let root = tempfile::tempdir().unwrap();
        let first = PathBuf::from(".mastermind/tasks/042-a@b/spec.md");
        let second = PathBuf::from(".mastermind/tasks/042-a-b/spec.md");
        let lessons = root.path().join(".mastermind/tasks/_lessons.md");
        let legacy_id = stable_id(
            &derive_task_id(&first),
            "iteration_budget_exhausted",
            "preflight",
        );
        let first_id = stable_id(
            ".mastermind/tasks/042-a@b/spec.md",
            "iteration_budget_exhausted",
            "preflight",
        );
        let second_id = stable_id(
            ".mastermind/tasks/042-a-b/spec.md",
            "iteration_budget_exhausted",
            "preflight",
        );

        assert!(append_iteration_budget_candidate(root.path(), &first, 4).unwrap());
        let legacy = fs::read_to_string(&lessons).unwrap().replacen(
            &format!("## {first_id}"),
            &format!("## {legacy_id}"),
            1,
        );
        fs::write(&lessons, legacy).unwrap();

        assert!(append_iteration_budget_candidate(root.path(), &second, 4).unwrap());
        let separate = fs::read_to_string(&lessons).unwrap();
        assert!(separate.contains(&format!("## {legacy_id}")));
        assert!(separate.contains(&format!("## {second_id}")));
        assert_eq!(separate.matches("## lesson-").count(), 2);

        assert!(append_iteration_budget_candidate(root.path(), &first, 5).unwrap());
        let migrated = fs::read_to_string(&lessons).unwrap();
        assert!(!migrated.contains(&format!("## {legacy_id}")));
        assert!(migrated.contains(&format!("## {first_id}")));
        assert!(migrated.contains(&format!("## {second_id}")));
        assert_eq!(migrated.matches("**Occurrences:** 2").count(), 1);
        assert_eq!(migrated.matches("**Occurrences:** 1").count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn lesson_identity_rejects_backslash_aliases() {
        let root = tempfile::tempdir().unwrap();
        let spec = Path::new(".mastermind/tasks/042-a\\b/spec.md");

        let error = append_iteration_budget_candidate(root.path(), spec, 4).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!root.path().join(".mastermind/tasks/_lessons.md").exists());
    }

    #[test]
    fn lesson_evidence_escapes_control_characters_without_changing_identity() {
        let rendered = markdown_path(".mastermind/tasks/042-line\nbreak/spec.md");

        assert!(rendered.contains("042-line\\nbreak"));
        assert!(!rendered.contains("042-line\nbreak"));
    }

    #[test]
    fn lesson_writer_rejects_oversized_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let tasks = dir.path().join(".mastermind/tasks");
        fs::create_dir_all(&tasks).unwrap();
        let lessons = fs::File::create(tasks.join("_lessons.md")).unwrap();
        lessons.set_len(MAX_LESSONS_BYTES + 1).unwrap();

        let spec = PathBuf::from(".mastermind/tasks/007-retry/spec.md");
        let error = append_iteration_budget_candidate(dir.path(), &spec, 4).unwrap_err();
        assert!(error
            .to_string()
            .contains(&format!("limit is {MAX_LESSONS_BYTES}")));
        assert_eq!(
            fs::metadata(tasks.join("_lessons.md")).unwrap().len(),
            MAX_LESSONS_BYTES + 1
        );
    }

    #[test]
    fn lesson_writer_does_not_cross_the_history_index_limit() {
        let dir = tempfile::tempdir().unwrap();
        let tasks = dir.path().join(".mastermind/tasks");
        fs::create_dir_all(&tasks).unwrap();
        let lessons = tasks.join("_lessons.md");
        let original = " ".repeat(MAX_LESSONS_BYTES as usize - 1);
        fs::write(&lessons, &original).unwrap();

        let spec = PathBuf::from(".mastermind/tasks/007-retry/spec.md");
        let error = append_iteration_budget_candidate(dir.path(), &spec, 4).unwrap_err();
        assert!(error.to_string().contains("project lessons exceed"));
        assert_eq!(fs::read_to_string(lessons).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn lesson_writer_rejects_fifo_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let tasks = dir.path().join(".mastermind/tasks");
        fs::create_dir_all(&tasks).unwrap();
        let lessons = tasks.join("_lessons.md");
        let lessons_path = CString::new(lessons.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(lessons_path.as_ptr(), 0o600) }, 0);

        let spec = PathBuf::from(".mastermind/tasks/007-retry/spec.md");
        assert!(append_iteration_budget_candidate(dir.path(), &spec, 4).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn lesson_writer_rejects_symlinked_task_directory() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".mastermind")).unwrap();
        symlink(outside.path(), dir.path().join(".mastermind").join("tasks")).unwrap();

        let spec = PathBuf::from(".mastermind/tasks/007-retry/spec.md");
        assert!(append_iteration_budget_candidate(dir.path(), &spec, 4).is_err());
        assert!(!outside.path().join("_lessons.md").exists());
        assert!(!outside.path().join(SEPARATE_LOCK_SURVIVING_RENAME).exists());
    }

    #[cfg(unix)]
    #[test]
    fn lesson_writer_rejects_symlink_target() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let tasks = dir.path().join(".mastermind/tasks");
        fs::create_dir_all(&tasks).unwrap();
        let outside = dir.path().join("outside.md");
        fs::write(&outside, "unchanged\n").unwrap();
        symlink(&outside, tasks.join("_lessons.md")).unwrap();

        let spec = PathBuf::from(".mastermind/tasks/007-retry/spec.md");
        assert!(append_iteration_budget_candidate(dir.path(), &spec, 4).is_err());
        assert_eq!(fs::read_to_string(outside).unwrap(), "unchanged\n");
    }

    #[cfg(unix)]
    #[test]
    fn lesson_writer_rejects_symlink_lock_path() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let tasks = dir.path().join(".mastermind/tasks");
        fs::create_dir_all(&tasks).unwrap();
        let outside = dir.path().join("outside.lock");
        symlink(&outside, tasks.join(SEPARATE_LOCK_SURVIVING_RENAME)).unwrap();

        let spec = PathBuf::from(".mastermind/tasks/007-retry/spec.md");
        assert!(append_iteration_budget_candidate(dir.path(), &spec, 4).is_err());
        assert!(!outside.exists());
        assert!(!tasks.join("_lessons.md").exists());
    }
}
