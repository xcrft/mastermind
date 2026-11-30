//! `mastermind verify-spec` — pre-execution gate.
//!
//! **Deterministic, mechanical** version of the planner's pre-handoff
//! prompt-discipline checks. The planner still does semantic judgment; this
//! catches the symbol-missing / file-missing / section-empty / oversized-blast-
//! radius class of bugs at the contract level.
//!
//! Verdict semantics:
//! - `pass`  — no errors, no warnings
//! - `warn`  — warnings only (e.g. large blast radius)
//! - `fail`  — ≥1 error (missing symbol, missing file, empty mandatory section)
//!
//! Exit codes: 0 / 0 / 1. Warnings don't fail the gate by design — a 38-caller
//! blast radius is a flag for the planner to read, not a block.

use crate::spec::{self, ParsedSpec, SymbolClaim, TouchEntry};
use crate::spec_removals;
use crate::spec_symbols::{self, Resolved, Scope, Unresolved};
use crate::store::Store;
use crate::terminal::escape as escape_terminal;
use serde::Serialize;
use std::path::Path;
use std::time::Instant;

/// `blast_radius` warning threshold. 30 is empirical — touching a function with
/// >30 callers is rarely "small"; the planner should acknowledge it in Notes.
pub const BLAST_RADIUS_WARN: u32 = 30;

/// Sections the spec template marks `*(MANDATORY ...)*` (minus "for non-trivial
/// work" / "for production" qualifiers we can't evaluate). All must be present
/// AND non-empty for verdict `pass`.
pub const MANDATORY_SECTIONS: &[&str] = &[
    "Goals",
    "Alternatives Considered",
    "Tests Plan",
    "Documentation Plan",
    "Observability Plan",
    "Performance Considerations",
];

/// Sections required only for lite mode (minimal spec).
pub const LITE_MANDATORY_SECTIONS: &[&str] = &["Goals"];
pub const VERIFIED_MANDATORY_SECTIONS: &[&str] = &[
    "Goals",
    "Scope",
    "Acceptance Criteria",
    "Tests Plan",
    "Final Verification",
];
/// Strict contracts retain the verified contract and add the evidence required
/// to evaluate a high-risk change and its rollback.
pub const STRICT_MANDATORY_SECTIONS: &[&str] = &[
    "Goals",
    "Scope",
    "Acceptance Criteria",
    "Tests Plan",
    "Final Verification",
    "Alternatives Considered",
    "Risk Register",
    "Evidence Ledger",
    "Documentation Plan",
    "Observability Plan",
    "Performance Considerations",
    "Rollback / Migration",
];

/// Mandatory sections to enforce for the spec's declared `mode` (frontmatter).
/// Falls back to `MANDATORY_SECTIONS` when no mode is declared (back-compat with
/// hand-written specs predating the `mode:` field).
pub fn mandatory_sections_for_mode(mode: Option<&str>) -> &'static [&'static str] {
    match mode {
        Some("lite") => LITE_MANDATORY_SECTIONS,
        Some("verified") => VERIFIED_MANDATORY_SECTIONS,
        Some("strict") => STRICT_MANDATORY_SECTIONS,
        _ => MANDATORY_SECTIONS,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexCheckStatus {
    Evaluated,
    NotEvaluated,
}

/// Tagged finding: `kind` is the machine-readable category, fields are the
/// evidence. JSON-friendly (serde flattens enum + extra fields).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Finding {
    /// A YAML frontmatter block was present but could not be parsed as a
    /// contract. It must not fall back to legacy inference.
    InvalidFrontmatter { reason: String },
    /// Spec names a symbol the index doesn't know about.
    MissingSymbol {
        symbol: String,
        section: String,
        raw: String,
    },
    /// Spec references a file path that doesn't exist on disk.
    MissingFile { file: String },
    /// A file declaration cannot establish its required preflight state.
    DeclaredFileUnavailable {
        file: Option<String>,
        reason: String,
    },
    /// A `## ...` section the template marks MANDATORY is missing or empty.
    EmptyMandatorySection { section: String },
    /// A normalized `## ...` heading appears more than once, so the contract is
    /// ambiguous and must be merged before it can be verified.
    DuplicateSection { section: String },
    /// A line the gates read but could not parse.
    UnparsedLine { reason: String, line: String },
    /// Pre-edit snapshot symbol has many callers — proceed with awareness.
    LargeBlastRadius {
        symbol: String,
        callers: u32,
        threshold: u32,
    },
    /// Pre-edit snapshot caller count doesn't match the live index. Snapshots go
    /// stale; planner should re-grab via `mmcg_callers` before handing off.
    SnapshotCallerCountDrift {
        symbol: String,
        spec_says: u32,
        index_says: u32,
    },
    /// Pre-edit snapshot signature doesn't match the live index. Same staleness
    /// signal — something changed the signature between the planner's
    /// `mmcg_search` and now.
    SnapshotSignatureDrift {
        symbol: String,
        spec_says: String,
        index_says: Option<String>,
    },
    /// The declared snapshot has no unique, usable identity in the index.
    SnapshotUnresolved {
        symbol: String,
        reason: String,
        matches: Option<usize>,
    },
    /// FIND block payload not in the target file — spec is stale or the executor
    /// fails at phase 1. Whitespace-sensitive substring match.
    FindBlockMismatch {
        file: String,
        phase: Option<String>,
        find_text_preview: String,
    },
    /// The literal precondition could not be checked against a stable, bounded input.
    FindBlockUnavailable {
        file: Option<String>,
        phase: Option<String>,
        reason: String,
    },
    /// VERIFY command's first token isn't a binary on `$PATH` — `cargo test`
    /// when `cargo` isn't installed, `pnpm` when the project uses `npm`, etc.
    /// Warning only — could be a project-local script the executor knows about.
    VerifyCommandNotFound { command: String, executable: String },
    /// A `frontmatter.touches[].symbols` symbol not found at the declared file
    /// path. Unlike `MissingSymbol`, this is file-scoped, so it catches monorepo
    /// leaf-name collisions the heuristic misses (`handleWebhook` exists in many
    /// controllers — but not at `src/billing/billing.controller.ts`).
    MissingSymbolAtFile {
        symbol: String,
        file: String,
        language: Option<String>,
    },
    /// A `--strict` requirement unmet (missing frontmatter, unscoped touch, no
    /// verify command, index required…). Only emitted in strict mode.
    StrictViolation { reason: String },
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub spec: String,
    pub verdict: Verdict,
    /// Whether live symbol existence, snapshot, and blast-radius checks ran.
    pub index_checks: IndexCheckStatus,
    pub errors: Vec<Finding>,
    pub warnings: Vec<Finding>,
}

impl Report {
    pub fn render_text(&self) -> String {
        let mut out = String::new();
        let marker = match self.verdict {
            Verdict::Pass => "✅",
            Verdict::Warn => "⚠️",
            Verdict::Fail => "❌",
        };
        out.push_str(&format!(
            "{marker} {:?} — {}\n  errors: {}, warnings: {}\n",
            self.verdict,
            escape_terminal(&self.spec),
            self.errors.len(),
            self.warnings.len(),
        ));
        match self.index_checks {
            IndexCheckStatus::Evaluated => {
                out.push_str("  index-backed checks: evaluated\n\n");
            }
            IndexCheckStatus::NotEvaluated => out.push_str(
                "  index-backed checks: not evaluated (no populated, current index; symbol existence, snapshots, and blast radius were skipped)\n\n",
            ),
        }
        for e in &self.errors {
            out.push_str(&format!("  ❌ {}\n", escape_terminal(&render_finding(e))));
        }
        for w in &self.warnings {
            out.push_str(&format!("  ⚠️  {}\n", escape_terminal(&render_finding(w))));
        }
        out
    }

    pub fn has_failures(&self) -> bool {
        !self.errors.is_empty()
    }

    /// Fold a hard error in and force verdict to Fail. Layers `--strict` /
    /// `--require-index` findings onto a report after `run`.
    pub fn push_error(&mut self, finding: Finding) {
        self.errors.push(finding);
        self.verdict = Verdict::Fail;
    }
}

fn render_finding(f: &Finding) -> String {
    match f {
        Finding::InvalidFrontmatter { reason } => {
            format!("invalid_frontmatter: {reason} — repair the YAML contract")
        }
        Finding::MissingSymbol {
            symbol, section, ..
        } => {
            format!("missing_symbol: {symbol} (claimed in {section}) — no declaration matches its scope")
        }
        Finding::MissingFile { file } => format!("missing_file: `{file}` not on disk"),
        Finding::DeclaredFileUnavailable { file, reason } => {
            format!("declared_file_unavailable: `{}` — file declaration could not be satisfied ({reason})", file.as_deref().unwrap_or("<no valid target>"))
        }
        Finding::EmptyMandatorySection { section } => {
            format!("empty_mandatory_section: `{section}` is missing or empty")
        }
        Finding::DuplicateSection { section } => {
            format!(
                "duplicate_section: `{section}` appears more than once — merge it into one heading"
            )
        }
        Finding::UnparsedLine { reason, line } => {
            format!("unparsed_line: {reason}: `{line}` — rewrite it in the template form")
        }
        Finding::LargeBlastRadius {
            symbol,
            callers,
            threshold,
        } => {
            format!(
                "large_blast_radius: `{symbol}` has {callers} callers (warn threshold {threshold})"
            )
        }
        Finding::SnapshotCallerCountDrift {
            symbol,
            spec_says,
            index_says,
        } => {
            format!("snapshot_caller_count_drift: spec says {symbol} has {spec_says} callers, index says {index_says} — refresh the snapshot caller count")
        }
        Finding::SnapshotSignatureDrift {
            symbol,
            spec_says,
            index_says,
        } => {
            let live = index_says.as_deref().unwrap_or("<no signature stored>");
            format!("snapshot_signature_drift: spec says {symbol} signature is {spec_says}, index says {live} — refresh the declaration snapshot")
        }
        Finding::SnapshotUnresolved {
            symbol,
            reason,
            matches,
        } => {
            let count = matches
                .map(|count| format!(" ({count} matching declarations)"))
                .unwrap_or_default();
            format!("snapshot_unresolved: {symbol}: {reason}{count} — verify the index and declaration scope")
        }
        Finding::FindBlockMismatch {
            file,
            phase,
            find_text_preview,
        } => {
            let phase_label = phase.as_deref().unwrap_or("(no phase label)");
            format!("find_block_mismatch: {phase_label} → `{file}` doesn't contain the FIND text (preview: `{find_text_preview}`) — spec is stale or the file changed")
        }
        Finding::FindBlockUnavailable {
            file,
            phase,
            reason,
        } => {
            let file = file.as_deref().unwrap_or("<no target file>");
            let phase = phase.as_deref().unwrap_or("(no phase label)");
            format!(
                "find_block_unavailable: {phase} → `{file}` — FIND could not be checked ({reason})"
            )
        }
        Finding::VerifyCommandNotFound {
            command,
            executable,
        } => {
            format!("verify_command_not_found: `{command}` — executable `{executable}` not on PATH")
        }
        Finding::MissingSymbolAtFile {
            symbol,
            file,
            language,
        } => {
            let lang = language.as_deref().unwrap_or("<any>");
            format!("missing_symbol_at_file: {symbol} not found at {file} (language={lang})")
        }
        Finding::StrictViolation { reason } => format!("strict_violation: {reason}"),
    }
}

/// `--strict`-only requirements: a code-touching spec must carry YAML
/// frontmatter scoping what it changes (`touches`/`creates`/`expected_docs`), scope each
/// touch to a file, and declare ≥1 runnable verify command. Returns violations
/// as `StrictViolation` findings for the caller to fold in.
pub fn strict_check(spec: &ParsedSpec) -> Vec<Finding> {
    let mut out = Vec::new();
    match &spec.frontmatter {
        None => out.push(Finding::StrictViolation {
            reason: "no YAML frontmatter — a strict spec needs a `---` block with touches / verify / breaking_changes".into(),
        }),
        Some(fm) => {
            if !fm.has_file_scope() {
                out.push(Finding::StrictViolation {
                    reason: "frontmatter declares no `touches`, `creates` or `expected_docs` — scope what the spec changes".into(),
                });
            }
            for t in &fm.touches {
                if t.file.trim().is_empty() {
                    out.push(Finding::StrictViolation {
                        reason: "a `touches` entry has an empty `file`".into(),
                    });
                } else if t.scope == spec::TouchScope::Symbols && t.symbols.is_empty() {
                    out.push(Finding::StrictViolation {
                        reason: format!(
                            "touch `{}` names no `symbols` — list the symbols it changes or declare `scope: file` with a reason",
                            t.file
                        ),
                    });
                }
            }
            if spec.declared_verify_commands().is_empty() {
                out.push(Finding::StrictViolation {
                    reason: "no verify command — declare at least one `verify[].cmd` the executor must run".into(),
                });
            }
        }
    }
    out
}

/// Run all Phase A checks against a parsed spec, using `store` as live truth and
/// `repo_root` to resolve file existence. `store` optional — `None` skips the
/// symbol-existence + blast-radius checks (verify-spec outside an indexed project).
pub fn run(spec: &ParsedSpec, store: Option<&Store>, repo_root: &Path) -> Report {
    run_internal(spec, store, repo_root, Phase::Preflight, None)
}

/// Retry file admission against the controller's retained task inputs.
pub(crate) fn run_reapproval(
    spec: &ParsedSpec,
    store: Option<&Store>,
    repo_root: &Path,
    files: &[crate::git::WorkingTreeChangedFile],
    baseline: crate::declared_files::DeletionBaseline<'_>,
) -> Report {
    run_internal(
        spec,
        store,
        repo_root,
        Phase::Reapproval(files, baseline),
        None,
    )
}

/// Check completed work without reapplying literal pre-edit FIND conditions.
/// The audit appends its shared declared-file findings after checking receipts.
pub(crate) fn run_postflight(
    spec: &ParsedSpec,
    store: Option<&Store>,
    repo_root: &Path,
    removals: Option<&spec_removals::Plan>,
) -> Report {
    run_internal(spec, store, repo_root, Phase::Postflight, removals)
}

enum Phase<'a> {
    Preflight,
    Reapproval(
        &'a [crate::git::WorkingTreeChangedFile],
        crate::declared_files::DeletionBaseline<'a>,
    ),
    Postflight,
}

fn run_internal(
    spec: &ParsedSpec,
    store: Option<&Store>,
    repo_root: &Path,
    phase: Phase<'_>,
    removals: Option<&spec_removals::Plan>,
) -> Report {
    let deadline = Instant::now() + crate::git::git_timeout();
    let mut errors: Vec<Finding> = Vec::new();
    let mut warnings: Vec<Finding> = Vec::new();

    if let Err(reason) = crate::verification_receipts::validate_declarations(spec) {
        errors.push(Finding::InvalidFrontmatter { reason });
    }
    if let Err(reason) = crate::acceptance::validate(spec) {
        errors.push(Finding::InvalidFrontmatter { reason });
    }

    if let Some(reason) = &spec.frontmatter_error {
        errors.push(Finding::InvalidFrontmatter {
            reason: reason.clone(),
        });
    }
    errors.extend(
        spec.duplicate_section_keys
            .iter()
            .cloned()
            .map(|section| Finding::DuplicateSection { section }),
    );
    errors.extend(
        spec.unparsed_lines
            .iter()
            .map(|line| Finding::UnparsedLine {
                reason: line.reason.to_string(),
                line: line.line.clone(),
            }),
    );

    // 1. Mandatory sections non-empty.
    let spec_mode = spec.frontmatter.as_ref().and_then(|f| f.mode.as_deref());
    for section in mandatory_sections_for_mode(spec_mode) {
        match spec::section_body(spec, section) {
            None => errors.push(Finding::EmptyMandatorySection {
                section: section.to_string(),
            }),
            Some(body) => {
                if body_is_effectively_empty(section, body) {
                    errors.push(Finding::EmptyMandatorySection {
                        section: section.to_string(),
                    });
                }
            }
        }
    }

    // 3. Pre-edit snapshot symbols: existence, caller-count drift, blast radius.
    //    Two sources, both contribute findings:
    //    a) heuristic `## Pre-edit snapshot` bullets with lexical qualification
    //    b) frontmatter `touches[].symbols` with file+language scoping —
    //       constrains matching snapshots to the declared file and language.
    if let Some(store) = store {
        for claim in &spec.pre_edit_snapshot {
            check_symbol_claim(claim, spec, store, removals, &mut errors, &mut warnings);
        }
        if let Some(fm) = &spec.frontmatter {
            for touch in &fm.touches {
                check_frontmatter_touch(touch, store, removals, &mut errors, &mut warnings);
            }
        }
    }

    // 5. VERIFY commands — first token resolvable on `$PATH`. Soft warn: might be
    //    a project-local script (`./scripts/check.sh`) that looks unresolved but
    //    is fine. Covers heuristic phase-block `**VERIFY**: ...` lines AND
    //    frontmatter `verify[]` `cmd:` entries (label-only entries skipped).
    for cmd in spec.declared_verify_commands() {
        check_verify_command(cmd, &mut warnings);
    }

    // FIND describes pre-edit contents. Successful replacement may remove it.
    if !matches!(phase, Phase::Postflight) {
        let interrupted = || store.is_some_and(Store::work_interrupted);
        let control = crate::bounded_fs::ReadControl {
            deadline: Some(deadline),
            interrupted: Some(&interrupted),
        };
        let file_issues = match phase {
            Phase::Reapproval(files, baseline) => crate::declared_files::preflight_with_deletions(
                spec, repo_root, control, files, baseline,
            ),
            _ => crate::declared_files::preflight(spec, repo_root, control),
        };
        errors.extend(file_issues.iter().map(declared_file_finding));
        errors.extend(crate::find_checks::check(
            &spec.find_blocks,
            repo_root,
            control,
        ));
    }

    let verdict = if !errors.is_empty() {
        Verdict::Fail
    } else if !warnings.is_empty() {
        Verdict::Warn
    } else {
        Verdict::Pass
    };
    Report {
        spec: spec.path.clone(),
        verdict,
        index_checks: if store.is_some() {
            IndexCheckStatus::Evaluated
        } else {
            IndexCheckStatus::NotEvaluated
        },
        errors,
        warnings,
    }
}

pub(crate) fn declared_file_finding(issue: &crate::declared_files::Issue) -> Finding {
    if let (Some(file), "target_missing") = (&issue.file, issue.reason) {
        Finding::MissingFile { file: file.clone() }
    } else {
        Finding::DeclaredFileUnavailable {
            file: issue.file.clone(),
            reason: issue.reason.into(),
        }
    }
}

fn check_symbol_claim(
    claim: &SymbolClaim,
    spec: &ParsedSpec,
    store: &Store,
    removals: Option<&spec_removals::Plan>,
    errors: &mut Vec<Finding>,
    warnings: &mut Vec<Finding>,
) {
    if skip_removed_claim(
        &claim.name,
        &spec_symbols::snapshot_scopes(spec, claim),
        &spec_symbols::touched_file_scopes(spec, &claim.name),
        claim.signature.as_deref(),
        removals,
        errors,
    ) {
        return;
    }
    match spec_symbols::resolve_snapshot(store, spec, claim) {
        Ok(resolved) => check_resolved_claim(
            &claim.name,
            claim.callers,
            claim.signature.as_deref(),
            resolved,
            store,
            errors,
            warnings,
        ),
        Err(error) if error.reason == "missing" => errors.push(Finding::MissingSymbol {
            symbol: claim.name.clone(),
            section: "Pre-edit snapshot".to_string(),
            raw: claim.raw.clone(),
        }),
        Err(error) => errors.push(unresolved_finding(&claim.name, error)),
    }
}

fn unresolved_finding(name: &str, error: Unresolved) -> Finding {
    Finding::SnapshotUnresolved {
        symbol: name.to_string(),
        reason: error.reason.to_string(),
        matches: error.matches,
    }
}

fn skip_removed_claim(
    name: &str,
    scopes: &[Scope<'_>],
    touched: &[Scope<'_>],
    signature: Option<&str>,
    removals: Option<&spec_removals::Plan>,
    errors: &mut Vec<Finding>,
) -> bool {
    let Some(removals) = removals else {
        return false;
    };
    match removals.accepts_snapshot(name, scopes, touched, signature) {
        Ok(accepted) => accepted,
        Err(error) => {
            errors.push(Finding::SnapshotUnresolved {
                symbol: name.to_string(),
                reason: spec_symbols::baseline_reason(error.reason),
                matches: error.matches,
            });
            true
        }
    }
}

fn check_resolved_claim(
    name: &str,
    callers: Option<u32>,
    signature: Option<&str>,
    resolved: Resolved,
    store: &Store,
    errors: &mut Vec<Finding>,
    warnings: &mut Vec<Finding>,
) {
    if let Some(declared) = signature {
        if resolved.symbol.signature.as_deref() != Some(declared) {
            errors.push(Finding::SnapshotSignatureDrift {
                symbol: name.to_string(),
                spec_says: declared.to_string(),
                index_says: resolved.symbol.signature.clone(),
            });
        }
    }
    // Counts retain the graph's name/type-candidate scope. Qualification
    // selects the declaration for signature checks, not definition-bound edges.
    let live_callers =
        match store.callers_of(&resolved.symbol.name, resolved.language.as_deref(), None) {
            Ok(rows) => rows.len() as u32,
            Err(_) => {
                errors.push(Finding::SnapshotUnresolved {
                    symbol: name.to_string(),
                    reason: "caller_query_failed".to_string(),
                    matches: None,
                });
                return;
            }
        };
    if let Some(declared) = callers {
        if declared != live_callers {
            errors.push(Finding::SnapshotCallerCountDrift {
                symbol: name.to_string(),
                spec_says: declared,
                index_says: live_callers,
            });
        }
    }
    if live_callers >= BLAST_RADIUS_WARN {
        warnings.push(Finding::LargeBlastRadius {
            symbol: name.to_string(),
            callers: live_callers,
            threshold: BLAST_RADIUS_WARN,
        });
    }
}

fn check_frontmatter_touch(
    touch: &TouchEntry,
    store: &Store,
    removals: Option<&spec_removals::Plan>,
    errors: &mut Vec<Finding>,
    warnings: &mut Vec<Finding>,
) {
    for sym in &touch.symbols {
        let name = sym.name();
        let file = sym.file().unwrap_or(&touch.file);
        let language = sym.language().or(touch.language.as_deref());
        let scope = Scope {
            name,
            file: Some(file),
            language,
        };
        if skip_removed_claim(name, &[scope], &[], sym.signature(), removals, errors) {
            continue;
        }
        match spec_symbols::resolve(store, name, &[scope]) {
            Ok(resolved) => check_resolved_claim(
                name,
                sym.callers(),
                sym.signature(),
                resolved,
                store,
                errors,
                warnings,
            ),
            Err(error) if error.reason == "missing" => errors.push(Finding::MissingSymbolAtFile {
                symbol: name.to_string(),
                file: file.to_string(),
                language: language.map(str::to_string),
            }),
            Err(error) => errors.push(unresolved_finding(name, error)),
        }
    }
}

/// Check that a VERIFY command's first token resolves on `$PATH`. Skips
/// shell-syntactic intros (`cd …`, `pushd …`) and project-local `./` or `/`
/// paths — both common and not actually missing.
fn check_verify_command(command: &str, warnings: &mut Vec<Finding>) {
    let first = match command.split_whitespace().next() {
        Some(t) => t,
        None => return,
    };
    // Skip project-local paths (`./scripts/foo.sh`) — files, not PATH-resolved
    // binaries. Existence is the executor's problem, not ours.
    if first.starts_with("./") || first.starts_with('/') {
        return;
    }
    // Skip shell builtins that wrap a real command.
    if matches!(first, "cd" | "pushd" | "popd" | "exec" | "env" | "time") {
        return;
    }
    if which_on_path(first).is_some() {
        return;
    }
    warnings.push(Finding::VerifyCommandNotFound {
        command: command.to_string(),
        executable: first.to_string(),
    });
}

/// Bare-bones `which(1)` — walks `$PATH`, checks each entry for the binary.
/// Returns the resolved absolute path or None.
fn which_on_path(binary: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        // Windows: try common executable extensions when none is present.
        if cfg!(windows) && !binary.contains('.') {
            for ext in ["exe", "cmd", "bat"] {
                let c = dir.join(format!("{binary}.{ext}"));
                if is_executable_file(&c) {
                    return Some(c);
                }
            }
        }
    }
    None
}

/// A regular file that is also runnable. On Unix a `$PATH` name without the
/// execute bit isn't a resolvable command, so existence is the wrong check; on
/// Windows runnability isn't in the mode, so existence is the best signal.
fn is_executable_file(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.is_file()
            && p.metadata()
                .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

/// Body is effectively empty when it has no prose beyond whitespace or template
/// placeholder bullets (`- <thing>` with angle-bracket hints). Final Verification
/// may instead contain concrete shell commands in a fenced block.
fn body_is_effectively_empty(section: &str, body: &str) -> bool {
    if section == "Final Verification" && has_concrete_fenced_command(body) {
        return false;
    }
    let prose = crate::document_sections::prose_lines(body);
    let stripped: String = prose
        .iter()
        .map(|line| line.text.trim())
        .filter(|l| !l.is_empty())
        .filter(|line| !is_markdown_structure(line))
        // Drop unchanged template placeholders: lines with balanced angle-bracket
        // hints like `- <Alt 1 short name>` or `<symbol>`.
        .filter(|l| {
            let open = l.matches('<').count();
            let close = l.matches('>').count();
            !(open > 0 && open == close)
        })
        .collect::<Vec<_>>()
        .join("\n");
    stripped.trim().is_empty()
}

fn is_markdown_structure(line: &str) -> bool {
    let compact = line.chars().filter(|character| !character.is_whitespace());
    let mut count = 0;
    let mut marker = None;
    for character in compact {
        if marker.is_none() {
            marker = Some(character);
        }
        if Some(character) != marker {
            return line.starts_with("### ");
        }
        count += 1;
    }
    line.starts_with("### ") || (count >= 3 && matches!(marker, Some('-' | '_' | '*')))
}

fn has_concrete_fenced_command(body: &str) -> bool {
    let mut fence: Option<(u8, usize)> = None;
    for raw in body.lines() {
        let indent = raw.bytes().take_while(|byte| *byte == b' ').count();
        let text = &raw[indent..];
        let marker = text.as_bytes().first().copied();
        let width = text
            .bytes()
            .take_while(|byte| Some(*byte) == marker)
            .count();
        if let Some((character, opening_width)) = fence {
            if indent <= 3
                && marker == Some(character)
                && width >= opening_width
                && text[width..].trim_matches([' ', '\t']).is_empty()
            {
                fence = None;
            } else {
                let command = text.trim();
                let open = command.matches('<').count();
                let placeholders = open > 0 && open == command.matches('>').count();
                if !command.is_empty() && !command.starts_with('#') && !placeholders {
                    return true;
                }
            }
            continue;
        }
        if indent > 3 || text.starts_with('\t') {
            continue;
        }
        if let Some(character @ (b'`' | b'~')) = marker {
            if width >= 3 && (character != b'`' || !text[width..].contains('`')) {
                fence = Some((character, width));
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn preflight_finding_text_uses_the_serialized_finding_kind() {
        let finding = Finding::SnapshotCallerCountDrift {
            symbol: "submit".into(),
            spec_says: 1,
            index_says: 2,
        };
        let value = serde_json::to_value(&finding).unwrap();

        assert_eq!(value["kind"], "snapshot_caller_count_drift");
        assert!(render_finding(&finding).starts_with("snapshot_caller_count_drift:"));

        let finding = Finding::StrictViolation {
            reason: "missing frontmatter".into(),
        };
        let value = serde_json::to_value(&finding).unwrap();
        assert_eq!(value["kind"], "strict_violation");
        assert!(render_finding(&finding).starts_with("strict_violation:"));
    }

    fn tmp() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        // See `doctor.rs::tmp()` — same parallel-collision fix. Atomic counter
        // gives a distinct dir per call; `process::id()` + nanos remain for
        // cross-process uniqueness and debuggability.
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "mmcg-verify-{}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn fails_when_mandatory_sections_empty() {
        let root = tmp();
        let body = "# T\n## Goals\nx\n## Tests Plan\n\n## Documentation Plan\n";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        assert_eq!(r.verdict, Verdict::Fail);
        // Empty section + missing ones.
        assert!(r.errors.iter().any(
            |e| matches!(e, Finding::EmptyMandatorySection { section } if section == "Tests Plan")
        ));
        assert!(r.errors.iter().any(|e| matches!(e, Finding::EmptyMandatorySection { section } if section == "Alternatives Considered")));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn mandatory_sections_require_prose() {
        let root = tmp();
        let body = "\
---
mode: verified
---
## Goals
- Observable outcome
## Scope
<!--
- Hidden scope
-->
~~~text
- Example scope
~~~
> - Quoted scope
    - Indented scope
## Acceptance Criteria
- Observable behavior
## Tests Plan
- focused test
## Final Verification
- repository gate
";
        let spec = spec::parse_str("t.md", body);
        let report = run(&spec, None, &root);

        assert!(report.errors.iter().any(
            |error| matches!(error, Finding::EmptyMandatorySection { section } if section == "Scope")
        ));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn final_verification_accepts_concrete_fenced_commands_only() {
        assert!(!body_is_effectively_empty(
            "Final Verification",
            "```bash\ncargo test -p mmcg\n```"
        ));
        assert!(body_is_effectively_empty(
            "Final Verification",
            "```bash\n<focused test command>\n```"
        ));
    }

    #[test]
    fn markdown_structure_does_not_fill_a_mandatory_section() {
        assert!(body_is_effectively_empty(
            "Goals",
            "### Placeholder detail\n\n---\n"
        ));
    }

    #[test]
    fn invalid_frontmatter_cannot_fall_back_to_legacy_validation() {
        let root = tmp();
        let body = "\
---
mode: strcit
---

## Goals
- Observable outcome
## Alternatives Considered
- One option
## Tests Plan
- focused test
## Documentation Plan
- documentation impact
## Observability Plan
- observability impact
## Performance Considerations
- performance impact
";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        assert!(
            r.errors.iter().any(|error| matches!(
                error,
                Finding::InvalidFrontmatter { reason } if reason == "frontmatter_invalid"
            )),
            "invalid YAML must fail instead of using legacy requirements: {:?}",
            r.errors
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn fails_when_mentioned_file_missing() {
        let root = tmp();
        // Spec mentions a nonexistent file + valid mandatory sections.
        let body = "\
## Goals
Edit `src/missing.rs`
## Alternatives Considered
- a — rejected
## Tests Plan
- test_x
## Documentation Plan
- update README.md
## Observability Plan
- n/a
## Performance Considerations
- O(1)
";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        assert!(r
            .errors
            .iter()
            .any(|e| matches!(e, Finding::MissingFile { file } if file == "src/missing.rs")));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn template_placeholder_bullets_count_as_empty() {
        let root = tmp();
        // Section body is only template placeholders — should count as empty.
        let body = "\
## Goals
1. Real goal
## Alternatives Considered
- <Alt 1 short name> — rejected because <concrete reason>
- <Alt 2 short name> — rejected because <reason>
## Tests Plan
- test_x
## Documentation Plan
- update README
## Observability Plan
- n/a
## Performance Considerations
- O(1)
";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        assert!(r
            .errors
            .iter()
            .any(|e| matches!(e, Finding::EmptyMandatorySection { section } if section == "Alternatives Considered")));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn flags_stale_find_block_against_file() {
        let root = tmp();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/foo.rs"), "fn renamed() {}\n").unwrap();
        let body = "\
## Goals
1. Touch `src/foo.rs`
## Alternatives Considered
- A
## Tests Plan
- t
## Documentation Plan
- d
## Observability Plan
- n/a
## Performance Considerations
- O(1)
## Phase 1: change
### 1.1 edit
**File:** `src/foo.rs`
FIND:
```rust
fn old_name() {}
```
";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        assert!(r.errors.iter().any(|e| matches!(
            e,
            Finding::FindBlockMismatch { file, .. } if file == "src/foo.rs"
        )));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verify_command_check_handles_local_paths_and_missing_bins() {
        let root = tmp();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/foo.rs"), "// stub").unwrap();
        let body = "\
## Goals
1. Edit `src/foo.rs`
## Alternatives Considered
- A
## Tests Plan
- t
## Documentation Plan
- d
## Observability Plan
- n/a
## Performance Considerations
- O(1)
## Phase 1: x
**File:** `src/foo.rs`
FIND:
```
// stub
```
VERIFY: `./scripts/local-script.sh`
VERIFY: `definitely-not-on-path-12345`
";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        // ./scripts/... is project-local — no warning expected
        let local_warned = r.warnings.iter().any(|w| {
            matches!(
                w,
                Finding::VerifyCommandNotFound { executable, .. } if executable.starts_with("./")
            )
        });
        assert!(!local_warned, "./scripts/ paths should not be PATH-checked");
        // The missing-binary one should warn
        assert!(r.warnings.iter().any(|w| matches!(
            w,
            Finding::VerifyCommandNotFound { executable, .. } if executable == "definitely-not-on-path-12345"
        )));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn frontmatter_touch_catches_file_scoped_missing_symbol() {
        use crate::indexer::Indexer;
        let root = tmp();
        // Monorepo collision: same leaf name `handleWebhook` in two files.
        fs::create_dir_all(root.join("src/billing")).unwrap();
        fs::create_dir_all(root.join("src/legacy")).unwrap();
        // The "right" file does NOT contain handleWebhook (yet) — spec is wrong
        // about where it lives; legacy has it. Heuristic check passes (exists
        // somewhere); scoped check should fail.
        fs::write(
            root.join("src/billing/billing.ts"),
            "export function unrelated() {}\n",
        )
        .unwrap();
        fs::write(
            root.join("src/legacy/legacy.ts"),
            "export function handleWebhook(req, res) {}\n",
        )
        .unwrap();

        let db = root.join("idx.db");
        let mut store = Store::open(&db).unwrap();
        Indexer::new(&root).index_all(&mut store, false).unwrap();
        drop(store);

        // Frontmatter declares handleWebhook in billing.ts. Mandatory sections
        // all present to isolate the frontmatter check.
        let body = "---
id: \"1\"
touches:
  - file: src/billing/billing.ts
    language: typescript
    symbols:
      - name: handleWebhook
---

## Goals
- Add `handleWebhook` to `src/billing/billing.ts`
## Alternatives Considered
- a — rejected
## Tests Plan
- t
## Documentation Plan
- d
## Observability Plan
- n/a
## Performance Considerations
- O(1)
";
        let s = spec::parse_str("t.md", body);
        let store = Store::open(&db).unwrap();
        let r = run(&s, Some(&store), &root);
        assert_eq!(r.index_checks, IndexCheckStatus::Evaluated);
        // Heuristic would PASS (exists somewhere); scoped check must fail.
        assert!(
            r.errors.iter().any(|e| matches!(
                e,
                Finding::MissingSymbolAtFile { symbol, file, .. }
                    if symbol == "handleWebhook" && file == "src/billing/billing.ts"
            )),
            "expected MissingSymbolAtFile finding; got {:?}",
            r.errors
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn frontmatter_verify_cmd_is_path_checked() {
        let root = tmp();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/x.rs"), "fn x(){}").unwrap();
        let body = "---
id: \"1\"
verify:
  - typecheck
  - cmd: \"definitely-not-on-path-87654\"
---

## Goals
- Edit `src/x.rs`
## Alternatives Considered
- A
## Tests Plan
- t
## Documentation Plan
- d
## Observability Plan
- n/a
## Performance Considerations
- O(1)
";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        // Label-only `typecheck` should NOT warn (no cmd); the bogus `cmd:` entry SHOULD.
        assert!(r.warnings.iter().any(|w| matches!(
            w,
            Finding::VerifyCommandNotFound { executable, .. } if executable == "definitely-not-on-path-87654"
        )));
        assert!(!r.warnings.iter().any(|w| matches!(
            w,
            Finding::VerifyCommandNotFound { executable, .. } if executable == "typecheck"
        )));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn frontmatter_authoritative_ignores_prose_path_mentions() {
        // Regression: prose like ``do not touch `README.md` `` used to flag
        // README.md as a claimed file (heuristic union path). With frontmatter
        // file scope, heuristic mentioned_files is ignored — frontmatter wins.
        let root = tmp();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/x.rs"), "fn x(){}").unwrap();
        // No README.md on disk — prose mention would flag MissingFile under the
        // old union behavior.
        let body = "---
id: \"1\"
touches:
  - file: src/x.rs
---

## Goals
- Edit `src/x.rs`. Do not touch `README.md` or `docs/guide.md`.
## Alternatives Considered
- A
## Tests Plan
- t
## Documentation Plan
- d
## Observability Plan
- n/a
## Performance Considerations
- O(1)
";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        // Heuristic would flag README.md and docs/guide.md missing. Frontmatter
        // authoritative → only src/x.rs in scope (and exists).
        assert!(
            !r.errors
                .iter()
                .any(|e| matches!(e, Finding::MissingFile { file } if file == "README.md")),
            "prose mention of README.md should not be treated as a claimed file"
        );
        assert!(
            !r.errors
                .iter()
                .any(|e| matches!(e, Finding::MissingFile { file } if file == "docs/guide.md")),
            "prose mention of docs/guide.md should not be treated as a claimed file"
        );
        assert_eq!(r.verdict, Verdict::Pass);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn frontmatter_expected_docs_are_existence_checked() {
        let root = tmp();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/x.rs"), "fn x(){}").unwrap();
        // README.md exists, docs/missing.md doesn't.
        fs::write(root.join("README.md"), "# x").unwrap();
        let body = "---
id: \"1\"
expected_docs:
  - README.md
  - docs/missing.md
---

## Goals
- Edit `src/x.rs`
## Alternatives Considered
- A
## Tests Plan
- t
## Documentation Plan
- d
## Observability Plan
- n/a
## Performance Considerations
- O(1)
";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        assert!(r
            .errors
            .iter()
            .any(|e| matches!(e, Finding::MissingFile { file } if file == "docs/missing.md")));
        assert!(!r
            .errors
            .iter()
            .any(|e| matches!(e, Finding::MissingFile { file } if file == "README.md")));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn passes_clean_spec_without_store() {
        let root = tmp();
        // Create the mentioned file so MissingFile doesn't trigger.
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/foo.rs"), "fn x() {}").unwrap();
        let body = "\
## Goals
1. Add accessor in `src/foo.rs`
## Alternatives Considered
- A — rejected: reason
## Tests Plan
- test_x
## Documentation Plan
- update README
## Observability Plan
- n/a
## Performance Considerations
- O(1)
";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        assert_eq!(r.verdict, Verdict::Pass);
        assert_eq!(r.index_checks, IndexCheckStatus::NotEvaluated);
        assert!(r.render_text().contains(
            "index-backed checks: not evaluated (no populated, current index; symbol existence, snapshots, and blast radius were skipped)"
        ));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn strict_check_flags_spec_without_frontmatter() {
        let s = spec::parse_str("t.md", "## Goals\n- x\n## Tests Plan\n- t\n");
        let findings = strict_check(&s);
        assert!(
            findings.iter().any(|f| matches!(
                f,
                Finding::StrictViolation { reason } if reason.contains("frontmatter")
            )),
            "expected a frontmatter strict violation, got {findings:?}"
        );
    }

    #[test]
    fn strict_check_passes_a_well_scoped_frontmatter_spec() {
        let body = "\
---
touches:
  - file: src/foo.rs
    language: rust
    symbols:
      - name: foo
verify:
  - cmd: cargo test
---
## Goals
- x
";
        let s = spec::parse_str("t.md", body);
        assert!(
            strict_check(&s).is_empty(),
            "well-scoped frontmatter spec should pass strict, got {:?}",
            strict_check(&s)
        );
    }

    #[test]
    fn strict_check_requires_explicit_file_scope_for_symbol_free_touches() {
        for file in [
            "README.md",
            "pipeline.yaml",
            "analysis.ipynb",
            "tests/test_api.py",
        ] {
            let body = format!(
                "---\ntouches:\n  - file: {file}\n    scope: file\n    reason: Add file-level coverage without changing an existing symbol\nverify:\n  - cmd: git diff --check\n---\n## Goals\nUpdate the declared file.\n"
            );
            let parsed = spec::parse_str("spec.md", &body);
            assert!(parsed.frontmatter_error.is_none(), "{file}");
            assert!(strict_check(&parsed).is_empty(), "{file}");

            let implicit = body.replace("    scope: file\n", "").replace(
                "    reason: Add file-level coverage without changing an existing symbol\n",
                "",
            );
            let parsed = spec::parse_str("spec.md", &implicit);
            assert!(strict_check(&parsed).iter().any(|finding| matches!(
                finding, Finding::StrictViolation { reason } if reason.contains("names no `symbols`")
            )), "implicit scope must remain strict for {file}");
        }
    }

    #[test]
    fn strict_check_rejects_comment_only_verify_declarations() {
        let body = "\
---
touches:
  - file: src/foo.rs
    symbols:
      - name: foo
verify:
  - cmd: \"# deferred\"
---

## Goals
- Change foo
";
        let s = spec::parse_str("t.md", body);
        assert!(
            strict_check(&s).iter().any(|finding| matches!(
                finding,
                Finding::StrictViolation { reason } if reason.contains("no verify command")
            )),
            "a shell comment must not satisfy the strict verification gate"
        );
    }

    #[test]
    fn lite_mode_goals_section_passes() {
        let root = tmp();
        let body = "\
---
id: \"1\"
mode: lite
---

## Goals

Do the thing

## Scope

- **File:** `src/foo.rs`
";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        assert!(
            !r.errors.iter().any(|e| matches!(
                e,
                Finding::EmptyMandatorySection { section } if section == "Goals"
            )),
            "lite spec with ## Goals populated should NOT flag Goals as missing; got {:?}",
            r.errors
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn lite_mode_does_not_require_standard_sections() {
        let root = tmp();
        let body = "\
---
id: \"1\"
mode: lite
---

## Goals

Do the thing
";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        let standard_only = [
            "Alternatives Considered",
            "Tests Plan",
            "Documentation Plan",
            "Observability Plan",
            "Performance Considerations",
        ];
        for section in &standard_only {
            assert!(
                !r.errors.iter().any(|e| matches!(
                    e,
                    Finding::EmptyMandatorySection { section: s } if s == section
                )),
                "lite mode should not require `{section}`; got {:?}",
                r.errors
            );
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn verified_mode_requires_compact_contract_not_strict_ceremony() {
        let root = tmp();
        let body = "\
---
id: \"1\"
mode: verified
---

## Goals
- Observable outcome
## Scope
- Bounded change
## Acceptance Criteria
- [ ] Behavior is observable
## Tests Plan
- focused test
## Final Verification
- repository gate
";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        assert!(
            !r.has_failures(),
            "verified compact contract should pass without strict sections: {:?}",
            r.errors
        );
        for strict_only in [
            "Alternatives Considered",
            "Documentation Plan",
            "Observability Plan",
            "Performance Considerations",
        ] {
            assert!(!r.errors.iter().any(|error| matches!(
                error,
                Finding::EmptyMandatorySection { section } if section == strict_only
            )));
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn strict_mode_requires_verified_contract_and_high_risk_evidence() {
        let root = tmp();
        let body = "\
---
id: \"1\"
mode: strict
---

## Goals
- Observable outcome
## Scope
- Bounded change
## Acceptance Criteria
- [ ] Behavior is observable
## Tests Plan
- focused test
## Final Verification
- repository gate
";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        for strict_only in [
            "Alternatives Considered",
            "Risk Register",
            "Evidence Ledger",
            "Documentation Plan",
            "Observability Plan",
            "Performance Considerations",
            "Rollback / Migration",
        ] {
            assert!(
                r.errors.iter().any(|error| matches!(
                    error,
                    Finding::EmptyMandatorySection { section } if section == strict_only
                )),
                "strict mode must require `{strict_only}`; got {:?}",
                r.errors
            );
        }
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn rejects_duplicate_normalized_contract_sections() {
        let root = tmp();
        let body = "\
---
id: \"1\"
mode: verified
---

## Goals
- Observable outcome
## Scope
- First boundary
## Scope *(MANDATORY)*
- Conflicting boundary
## Acceptance Criteria
- [ ] Behavior is observable
## Tests Plan
- focused test
## Final Verification
- repository gate
";
        let s = spec::parse_str("t.md", body);
        let r = run(&s, None, &root);
        assert!(
            r.errors.iter().any(|error| matches!(
                error,
                Finding::DuplicateSection { section } if section == "scope"
            )),
            "duplicate contract headings must fail verification: {:?}",
            r.errors
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn an_unparsed_snapshot_line_fails_without_an_index() {
        let root = tmp();
        let body = "\
---
id: \"1\"
mode: verified
---

## Goals
- Observable outcome
## Scope
- Boundary
## Acceptance Criteria
- [ ] Behavior is observable
## Pre-edit Snapshot
- `helper` — callers: 9
## Tests Plan
- focused test
## Final Verification
- repository gate
";
        let r = run(&spec::parse_str("t.md", body), None, &root);
        assert_eq!(r.verdict, Verdict::Fail);
        assert!(
            r.errors.iter().any(|error| matches!(
                error,
                Finding::UnparsedLine { reason, .. } if reason == "snapshot_caller_count_unparsed"
            )),
            "{:?}",
            r.errors
        );
        fs::remove_dir_all(&root).ok();
    }
}
