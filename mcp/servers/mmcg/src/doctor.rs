//! `mastermind doctor` — environment health-check for setup adoption.
//!
//! Runs fail-soft checks against the project at `root` (CWD by default) and
//! prints a structured report. Checks are independent — one failure does NOT
//! abort the rest. Exit code 0 unless any check returns `Fail`.
//!
//! Checks (in order):
//!
//! | # | Name                  | Catches                                                |
//! |---|-----------------------|--------------------------------------------------------|
//! | 1 | `mmcg binary`          | sanity — we're running, report our version             |
//! | 2 | `PATH entries`         | names relative entries, which executable lookup skips   |
//! | 3 | `index database`       | selected index is a valid current-schema database       |
//! | 4 | `index repository`     | selected index belongs to the requested repository     |
//! | 5 | `symbols indexed`      | non-empty index (catches "I ran init but not index")   |
//! | 6 | `index freshness`      | structural, concept, and durable-history data is current |
//! | 7 | `gitignore`            | `.mastermind/` is excluded from VCS                    |
//! | 8 | `CLAUDE.md`, `AGENTS.md` | managed workflow block matches the template in each saved client's file |
//! | 9 | `MCP config`           | mmcg registered in `~/.claude.json` (user) or `./.mcp.json` (project) |
//! | 10 | `permission rules`    | client settings, repository skills, subagents and MCP servers that let code run or secrets leave without asking |
//! | 11 | `client hooks`        | hooks Mastermind did not install, and hooks that download and run code |
//! | 12 | `MCP serve handshake` | spawning `mastermind serve` responds to `initialize` + `tools/list` |
//! | 13 | `subagent MCP scoping` | every subagent `mcpServers:` entry names a registered server |
//! | 14 | `subagent runtime contract` | Mastermind agents pin model, tools, turns, effort, and exact mmcg access |
//! | 15 | `style profile`       | author's `~/.mastermind/style.md` has fallen behind their commits |
//! | 16 | `profile budget`      | the configured `mmcg_profile` budget cannot deliver every eligible rule |
//! | 17 | `Claude hook readiness` | optional native registration, capture, session, refiner and miner state |
//! | 18 | `Codex hook readiness` | the same independent boundaries for Codex |
//! | 19 | `capture fence markers` | capture markers in every project, and prefixes with no known grant |
//! | 20 | `project lessons`      | malformed, secret-like, truncated or unreadable project lessons |
//!
//! Human-readable by default; `--json` switches to a machine-parseable format.

use serde::Serialize;
use std::path::Path;

use crate::terminal::escape as escape_terminal;

const DOCTOR_FRESHNESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const DOCTOR_PROJECT_FILE_LIMIT: u64 = 1024 * 1024;

/// Per-check verdict. Order matters — Display picks the marker by severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub status: Status,
    /// One-line summary printed next to the marker.
    pub message: String,
    /// Optional second line — suggested remediation when status != Ok.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub root: String,
    pub checks: Vec<Check>,
    pub summary: Summary,
}

#[derive(Debug, Serialize)]
pub struct Summary {
    pub ok: u32,
    pub warn: u32,
    pub fail: u32,
}

enum DoctorIndex {
    Missing,
    Invalid(String),
    Ready {
        store: Box<crate::store::Store>,
        size: u64,
    },
}

impl DoctorIndex {
    fn inspect(index_path: &Path) -> Self {
        let metadata = match std::fs::symlink_metadata(index_path) {
            Ok(metadata) if metadata.file_type().is_file() => metadata,
            Ok(_) => return Self::Invalid("selected path is not a regular file".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Self::Missing,
            Err(error) => return Self::Invalid(format!("can't inspect db: {error}")),
        };
        let deadline = std::time::Instant::now() + DOCTOR_FRESHNESS_TIMEOUT;
        let store =
            match crate::store::Store::open_read_only_with_deadline(index_path, Some(deadline)) {
                Ok(store) => store,
                Err(error) => return Self::Invalid(format!("can't open db read-only: {error}")),
            };
        match store.schema_current() {
            Ok(true) => Self::Ready {
                size: store
                    .source_snapshot_database_len()
                    .unwrap_or(metadata.len()),
                store: Box::new(store),
            },
            Ok(false) => Self::Invalid("schema is missing or outdated".into()),
            Err(error) => Self::Invalid(format!("can't inspect schema: {error}")),
        }
    }
}

impl Report {
    pub fn from_checks(root: &Path, checks: Vec<Check>) -> Self {
        let summary = Summary {
            ok: checks.iter().filter(|c| c.status == Status::Ok).count() as u32,
            warn: checks.iter().filter(|c| c.status == Status::Warn).count() as u32,
            fail: checks.iter().filter(|c| c.status == Status::Fail).count() as u32,
        };
        Self {
            root: root.display().to_string(),
            checks,
            summary,
        }
    }

    pub fn render_text(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "mastermind doctor — checking environment at {}\n\n",
            escape_terminal(&self.root)
        ));
        let name_width = self
            .checks
            .iter()
            .map(|c| c.name.chars().count())
            .max()
            .unwrap_or(20);
        for c in &self.checks {
            let marker = match c.status {
                Status::Ok => "✅",
                Status::Warn => "⚠️ ",
                Status::Fail => "❌",
            };
            out.push_str(&format!(
                "  {marker} {name:<width$}  {msg}\n",
                marker = marker,
                name = c.name,
                width = name_width,
                msg = escape_terminal(&c.message),
            ));
            if let Some(hint) = &c.hint {
                out.push_str(&format!("       → {}\n", escape_terminal(hint)));
            }
        }
        out.push_str(&format!(
            "\n{} ok, {} warn, {} fail\n",
            self.summary.ok, self.summary.warn, self.summary.fail
        ));
        out
    }

    pub fn has_failures(&self) -> bool {
        self.summary.fail > 0
    }

    pub fn render_explain(&self, binary: &std::path::Path, index_path: &std::path::Path) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "mastermind doctor --explain — environment at {}\n\n",
            escape_terminal(&self.root)
        ));

        out.push_str("Paths:\n");
        out.push_str(&format!(
            "  binary        {}\n",
            escape_terminal(&binary.display().to_string())
        ));
        out.push_str(&format!(
            "  index         {}\n",
            escape_terminal(&index_path.display().to_string())
        ));

        let home = std::env::home_dir();
        let user_cfg = home
            .as_ref()
            .map(|h| h.join(".claude.json"))
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(home dir unknown)".into());
        out.push_str(&format!(
            "  ~/.claude.json  {}\n",
            escape_terminal(&user_cfg)
        ));
        out.push('\n');

        let name_width = self
            .checks
            .iter()
            .map(|c| c.name.chars().count())
            .max()
            .unwrap_or(20);
        for c in &self.checks {
            let marker = match c.status {
                Status::Ok => "✅",
                Status::Warn => "⚠️ ",
                Status::Fail => "❌",
            };
            out.push_str(&format!(
                "  {marker} {name:<width$}  {msg}\n",
                marker = marker,
                name = c.name,
                width = name_width,
                msg = escape_terminal(&c.message),
            ));
            if let Some(hint) = &c.hint {
                out.push_str(&format!("       → {}\n", escape_terminal(hint)));
            } else if c.status == Status::Ok {
                out.push_str("       → OK\n");
            }
        }
        out.push_str(&format!(
            "\n{} ok, {} warn, {} fail\n",
            self.summary.ok, self.summary.warn, self.summary.fail
        ));

        if self.summary.fail > 0 || self.summary.warn > 0 {
            out.push_str("\nCommon fixes:\n");
            out.push_str("  No index       run `mastermind init` or `mastermind index .`\n");
            out.push_str("  No MCP config  run `mastermind init`\n");
            out.push_str("  Stale index    run `mastermind index .` or start `mastermind watch`\n");
            out.push_str("  Not ignored    run `mastermind init`\n");
            out.push_str("  Broad rule     narrow it in the client settings file doctor names\n");
        }
        out
    }
}

/// Run every check against `root` using the selected index database.
pub fn run_with_index(root: &Path, mmcg_binary: &Path, index_path: &Path) -> Report {
    let workflow_audit = crate::workflow_audit::audit_workflow_for_doctor(root);
    let index = DoctorIndex::inspect(index_path);
    let locations = crate::permission_lint::Locations::from_environment(root);
    let hooks = crate::permission_lint::hooks::read_all(&locations);
    let mut checks = vec![
        check_binary(),
        check_path_entries(),
        check_index_db(index_path, &index),
        check_index_root(root, index_path, &index),
        check_symbols_indexed(root, &index),
        check_index_freshness(root, &index),
        check_gitignore(root),
    ];
    checks.extend(instruction_checks(root));
    checks.extend([
        check_mcp_config(root),
        crate::permission_lint::check(&locations),
        crate::permission_lint::hooks::check(&hooks),
        check_mcp_handshake(index_path, mmcg_binary, &index),
        check_workflow_mcp_contract(&workflow_audit),
        check_workflow_runtime_contract(&workflow_audit),
        check_style_profile(root),
        check_profile_budget(root),
        hook_readiness_check(
            "claude",
            crate::miner::hooks::readiness::report("claude", root),
            &crate::permission_lint::hooks::counts(&hooks, "claude"),
        ),
        hook_readiness_check(
            "codex",
            crate::miner::hooks::readiness::report("codex", root),
            &crate::permission_lint::hooks::counts(&hooks, "codex"),
        ),
        capture_fence_check(crate::miner::hooks::readiness::capture_fence_directory()),
        check_project_lessons(root),
    ]);
    Report::from_checks(root, checks)
}

fn capture_fence_check(report: Result<serde_json::Value, Box<dyn std::error::Error>>) -> Check {
    let name = "capture fence markers";
    let report = match report {
        Ok(report) => report,
        Err(error) => {
            return Check {
                name,
                status: Status::Warn,
                message: format!("the shared marker directory is unreadable: {error}"),
                hint: None,
            }
        }
    };
    let markers = report["markers"].as_u64().unwrap_or(0);
    if markers == 0 {
        return Check {
            name,
            status: Status::Ok,
            message: "no capture markers in any project".into(),
            hint: None,
        };
    }
    let unknown = report["unknown_prefixes"].as_u64().unwrap_or(0);
    let mut hint = "a marker is a delivery that is running or never reached the journal; inspect `mastermind miner hooks status --client <client>` in each project and run `mastermind miner hooks recover --client <client>` there".to_owned();
    for detail in report["prefix_details"].as_array().into_iter().flatten() {
        let (prefix, count, age) = (
            detail["prefix"].as_str().unwrap_or(""),
            &detail["markers"],
            &detail["oldest_marker_age_seconds"],
        );
        match (detail["client"].as_str(), detail["project_root"].as_str()) {
            (Some(client), Some(root)) if detail["project_exists"] == false => {
                hint.push_str(&format!(
                    "; {count} markers (oldest {age}s) belong to {root}, which no longer exists: run `mastermind miner hooks recover --client {client} --project-root '{root}'`"
                ));
            }
            (Some(_), Some(_)) => {}
            _ => hint.push_str(&format!(
                "; {count} markers (oldest {age}s) have no known grant: once no client session uses that project, remove the files starting with {prefix} from ~/.mastermind/.persona-capture"
            )),
        }
    }
    Check {
        name,
        status: Status::Warn,
        message: format!(
            "{markers} markers in {} prefixes, oldest {}s, {unknown} {} with no known grant",
            report["prefixes"],
            report["oldest_marker_age_seconds"],
            if unknown == 1 { "prefix" } else { "prefixes" },
        ),
        hint: Some(hint),
    }
}

fn hook_readiness_check(
    client: &str,
    report: Result<serde_json::Value, Box<dyn std::error::Error>>,
    hooks: &crate::permission_lint::hooks::HookCounts,
) -> Check {
    let name = if client == "claude" {
        "Claude hook readiness"
    } else {
        "Codex hook readiness"
    };
    let hint = Some(format!(
        "inspect `mastermind miner hooks status --client {client}` for each boundary and client activation instructions"
    ));
    let report = match report {
        Ok(report) => report,
        Err(error) => {
            // The error is the actionable part, for example a journal written
            // by a newer mmcg that this binary refuses to read.
            return Check {
                name,
                status: Status::Warn,
                message: format!(
                    "hook readiness is unavailable, no provider or worker was started: {error}"
                ),
                hint,
            };
        }
    };
    if report["configured"] == false {
        let mut message = if report["platform"] == "unsupported" {
            "optional, Mastermind hooks not configured, native hooks and managed mining require Unix".to_string()
        } else {
            "optional, Mastermind hooks not configured, capture and mining are not enabled by this check".to_string()
        };
        // Other hooks are reviewed by the `client hooks` check.
        if hooks.other() > 0 {
            message.push_str(&format!(
                "; {} other {} configured, see client hooks",
                hooks.other(),
                if hooks.other() == 1 {
                    "hook is"
                } else {
                    "hooks are"
                }
            ));
        }
        return Check {
            name,
            status: Status::Ok,
            message,
            hint: None,
        };
    }
    let component = |name: &str| report[name]["status"].as_str().unwrap_or("unavailable");
    let warning = report["configured"].is_null()
        || report["warnings"]
            .as_array()
            .is_none_or(|warnings| !warnings.is_empty());
    Check {
        name,
        status: if warning { Status::Warn } else { Status::Ok },
        message: format!(
            "registration={}{} | capture={} | session={} | refiner={} | miner={} (optional services)",
            component("native_registration"),
            if report["native_registration"]["local_hooks_disabled"] == true { " (disabled)" } else { "" },
            component("capture"), component("activation"), component("refiner"), component("mining"),
        ),
        hint: if warning { hint } else { None },
    }
}

/// Nudge a re-mine when the author's style profile has fallen behind their
/// commits. An absent profile is fine — the feature is opt-in — so it's Ok.
const STYLE_REFRESH_HINT: &str = "refresh with `mastermind miner profile`";

fn check_style_profile(root: &Path) -> Check {
    use crate::miner::profile::Staleness;
    match crate::miner::profile::staleness(root) {
        Staleness::Absent => Check {
            name: "style profile",
            status: Status::Ok,
            message: "none — `mastermind miner profile` to seed (optional)".into(),
            hint: None,
        },
        Staleness::Unmined => Check {
            name: "style profile",
            status: Status::Ok,
            message: "available globally; current repository has not contributed (optional)".into(),
            hint: None,
        },
        Staleness::Legacy => Check {
            name: "style profile",
            status: Status::Warn,
            message: "legacy format — refresh removes identity metadata and preserves the new profile contract".into(),
            hint: Some(STYLE_REFRESH_HINT.into()),
        },
        Staleness::Invalid { reason } => Check {
            name: "style profile",
            status: Status::Fail,
            message: format!("unusable — {reason}"),
            hint: Some(
                "restore regular ~/.mastermind/style.md and style.db files, then refresh the profile"
                    .into(),
            ),
        },
        Staleness::Unverifiable { mined_through } => Check {
            name: "style profile",
            status: Status::Warn,
            message: format!(
                "stored mine point is outside the current history (mined through {mined_through})"
            ),
            hint: Some(STYLE_REFRESH_HINT.into()),
        },
        Staleness::Fresh { mined_through } => Check {
            name: "style profile",
            status: Status::Ok,
            message: format!("fresh (mined through {mined_through})"),
            hint: None,
        },
        Staleness::Stale {
            mined_through,
            new_commits,
        } => Check {
            name: "style profile",
            status: Status::Warn,
            message: format!("{new_commits} new commits since last mined ({mined_through})"),
            hint: Some(STYLE_REFRESH_HINT.into()),
        },
    }
}

const PROFILE_BUDGET_CHECK_NAME: &str = "profile budget";

/// Warn when the configured profile budget cannot deliver every eligible,
/// source-verified rule of the whole-profile selection (no paths, role or
/// workflow) for the first configured reader. Ok when every rule fits, or
/// when no profile store, grant or reader is configured at all.
fn check_profile_budget(root: &Path) -> Check {
    let not_configured = || Check {
        name: PROFILE_BUDGET_CHECK_NAME,
        status: Status::Ok,
        message: "not configured — no profile store, grant or reader".into(),
        hint: None,
    };
    let budget = crate::onboarding::profile_budget_tokens(root);
    let reader = ["claude", "codex"].into_iter().find_map(|client| {
        crate::miner::hooks::configured_profile_client(root, client, false).ok()?
    });
    let Some(reader) = reader else {
        return not_configured();
    };
    match crate::miner::profile::delivery_summary(root, &reader, budget) {
        Ok(Some(summary)) => profile_budget_check(&summary, budget),
        Ok(None) => not_configured(),
        Err(error) => Check {
            name: PROFILE_BUDGET_CHECK_NAME,
            status: Status::Warn,
            message: format!("could not be measured — {error}"),
            hint: None,
        },
    }
}

/// Pure message/status/hint logic for the "profile budget" check, taking only
/// the already-measured summary and the configured budget.
/// Mirrors `miner::profile::MAX_FEEDBACK_TO_REVALIDATE`: eligible rows beyond
/// this rank are never attempted for verification, independent of budget.
const FEEDBACK_VERIFICATION_LIMIT: usize = 64;

fn profile_budget_check(summary: &crate::miner::profile::DeliverySummary, budget: usize) -> Check {
    let scope_note = " (whole profile; path-, role- and workflow-scoped rules excluded)";
    let over_cap = summary.eligible.saturating_sub(FEEDBACK_VERIFICATION_LIMIT);
    let attempted = summary.eligible.min(FEEDBACK_VERIFICATION_LIMIT);
    let unverified = attempted.saturating_sub(summary.deliverable);
    let mut shortfall_notes = String::new();
    if over_cap > 0 {
        shortfall_notes.push_str(&format!(
            " ({over_cap} beyond the {FEEDBACK_VERIFICATION_LIMIT}-rule verification limit)"
        ));
    }
    if unverified > 0 {
        shortfall_notes.push_str(&format!(
            " ({unverified} accepted rule(s) could not be source-verified)"
        ));
    }
    if summary.fitting >= summary.eligible {
        return Check {
            name: PROFILE_BUDGET_CHECK_NAME,
            status: Status::Ok,
            message: format!(
                "{} of {} rules fit the {budget}-token profile budget{scope_note}{shortfall_notes}",
                summary.fitting, summary.eligible
            ),
            hint: None,
        };
    }
    // Hint only when the budget is the limit; it cannot recover capped or unverified rules.
    let budget_limited = summary.fitting < summary.deliverable;
    let (needed_note, hint) = if budget_limited {
        let needed = if summary.tokens_needed > 8000 {
            "more than 8000".to_string()
        } else {
            summary.tokens_needed.to_string()
        };
        (
            format!(
                "; {needed} tokens cover the full ranked set and reviewed habits ({} above budget)",
                summary.tokens_needed.saturating_sub(budget)
            ),
            Some(format!(
                "mastermind init --profile-budget {}",
                summary.tokens_needed.clamp(256, 8000)
            )),
        )
    } else {
        (String::new(), None)
    };
    Check {
        name: PROFILE_BUDGET_CHECK_NAME,
        status: Status::Warn,
        message: format!(
            "{} of {} rules fit the {budget}-token profile budget{scope_note}{shortfall_notes}{needed_note}",
            summary.fitting, summary.eligible
        ),
        hint,
    }
}

// ----- individual checks ---------------------------------------------------

fn check_binary() -> Check {
    Check {
        name: "mmcg binary",
        status: Status::Ok,
        message: format!("v{}", env!("CARGO_PKG_VERSION")),
        hint: None,
    }
}

fn check_path_entries() -> Check {
    let path = std::env::var_os("PATH");
    let Some(path) = path else {
        return Check {
            name: "PATH entries",
            status: Status::Fail,
            message: "PATH is not set".into(),
            hint: Some("native client setup cannot resolve a binary without PATH".into()),
        };
    };
    match crate::setup::describe_unsafe_path_entries(&path) {
        None => Check {
            name: "PATH entries",
            status: Status::Ok,
            message: format!("{} absolute entries", std::env::split_paths(&path).count()),
            hint: None,
        },
        Some(detail) => Check {
            name: "PATH entries",
            status: Status::Warn,
            message: detail,
            hint: None,
        },
    }
}

fn check_index_db(index_path: &Path, index: &DoctorIndex) -> Check {
    match index {
        DoctorIndex::Ready { size, .. } => Check {
            name: "index database",
            status: Status::Ok,
            message: format!("{} ({})", index_path.display(), format_bytes(*size)),
            hint: None,
        },
        DoctorIndex::Missing => Check {
            name: "index database",
            status: Status::Fail,
            message: format!("{} not found", index_path.display()),
            hint: Some("run `mastermind init` then `mastermind index .`".into()),
        },
        DoctorIndex::Invalid(error) => Check {
            name: "index database",
            status: Status::Fail,
            message: format!("{} is unusable: {error}", index_path.display()),
            hint: Some("rebuild with `mastermind index .` or pass the correct `--index`".into()),
        },
    }
}

fn check_index_root(root: &Path, index_path: &Path, index: &DoctorIndex) -> Check {
    let store = match index {
        DoctorIndex::Ready { store, .. } => store,
        DoctorIndex::Missing => {
            return Check {
                name: "index repository",
                status: Status::Warn,
                message: "skipped — no index database".into(),
                hint: None,
            };
        }
        DoctorIndex::Invalid(_) => {
            return Check {
                name: "index repository",
                status: Status::Warn,
                message: "skipped — index database is unusable".into(),
                hint: None,
            };
        }
    };
    match crate::indexer::validate_index_root(store, root) {
        Ok(()) => match store.source_snapshot_unchanged() {
            Ok(true) => Check {
                name: "index repository",
                status: Status::Ok,
                message: format!("{} belongs to {}", index_path.display(), root.display()),
                hint: None,
            },
            Ok(false) => Check {
                name: "index repository",
                status: Status::Warn,
                message: "index changed while doctor was inspecting it".into(),
                hint: Some("rerun `mastermind doctor` for a stable snapshot".into()),
            },
            Err(error) => Check {
                name: "index repository",
                status: Status::Fail,
                message: format!("can't verify index snapshot: {error}"),
                hint: Some("inspect the index path, then rerun `mastermind doctor`".into()),
            },
        },
        Err(error) => Check {
            name: "index repository",
            status: Status::Fail,
            message: error.to_string(),
            hint: Some(
                "pass the correct `--index` or rebuild the index for this repository".into(),
            ),
        },
    }
}

fn check_symbols_indexed(root: &Path, index: &DoctorIndex) -> Check {
    let store = match index {
        DoctorIndex::Ready { store, .. } => store,
        DoctorIndex::Missing => {
            return Check {
                name: "symbols indexed",
                status: Status::Warn,
                message: "skipped — no index database".into(),
                hint: None,
            };
        }
        DoctorIndex::Invalid(_) => {
            return Check {
                name: "symbols indexed",
                status: Status::Warn,
                message: "skipped — index database is unusable".into(),
                hint: None,
            };
        }
    };
    // Counts from another repository's index say nothing about this one.
    if crate::indexer::validate_index_root(store, root).is_err() {
        return Check {
            name: "symbols indexed",
            status: Status::Warn,
            message: "skipped — index repository does not match the requested root".into(),
            hint: None,
        };
    }
    let (file_count, symbol_count) = match store
        .file_count()
        .and_then(|files| store.symbol_count().map(|symbols| (files, symbols)))
    {
        Ok(counts) => counts,
        Err(error) => {
            return Check {
                name: "symbols indexed",
                status: Status::Fail,
                message: format!("can't query index counts: {error}"),
                hint: Some("rebuild the index with `mastermind index .`".into()),
            };
        }
    };
    match store.source_snapshot_unchanged() {
        Ok(true) => {}
        Ok(false) => {
            return Check {
                name: "symbols indexed",
                status: Status::Warn,
                message: "index changed while doctor was inspecting it".into(),
                hint: Some("rerun `mastermind doctor` for a stable snapshot".into()),
            };
        }
        Err(error) => {
            return Check {
                name: "symbols indexed",
                status: Status::Fail,
                message: format!("can't verify index snapshot: {error}"),
                hint: Some("inspect the index path, then rerun `mastermind doctor`".into()),
            };
        }
    }
    if file_count == 0 || symbol_count == 0 {
        // The root and freshness checks already cover an index built from the
        // wrong place or out of date, so an empty current index means the
        // project has no source in a supported language.
        Check {
            name: "symbols indexed",
            status: Status::Ok,
            message: format!(
                "{file_count} files, {symbol_count} symbols: no source in a supported language, so code graph tools return nothing here"
            ),
            hint: None,
        }
    } else {
        Check {
            name: "symbols indexed",
            status: Status::Ok,
            message: format!("{symbol_count} symbols across {file_count} files"),
            hint: None,
        }
    }
}

/// Check the structural graph and both derived corpora against live inputs.
fn check_index_freshness(root: &Path, index: &DoctorIndex) -> Check {
    let store = match index {
        DoctorIndex::Ready { store, .. } => store,
        DoctorIndex::Missing => {
            return Check {
                name: "index freshness",
                status: Status::Warn,
                message: "skipped — no index database".into(),
                hint: None,
            };
        }
        DoctorIndex::Invalid(_) => {
            return Check {
                name: "index freshness",
                status: Status::Warn,
                message: "skipped — index database is unusable".into(),
                hint: None,
            };
        }
    };
    if crate::indexer::validate_index_root(store, root).is_err() {
        return Check {
            name: "index freshness",
            status: Status::Warn,
            message: "skipped — index repository does not match the requested root".into(),
            hint: None,
        };
    }
    let deadline = std::time::Instant::now() + DOCTOR_FRESHNESS_TIMEOUT;
    let freshness = match crate::task_status::scan_index_freshness(root, store, deadline) {
        Ok(freshness) => freshness,
        Err(error) => {
            return Check {
                name: "index freshness",
                status: Status::Fail,
                message: error,
                hint: Some("rebuild the index with `mastermind index .`".into()),
            };
        }
    };
    match store.source_snapshot_unchanged() {
        Ok(true) => {}
        Ok(false) => {
            return Check {
                name: "index freshness",
                status: Status::Warn,
                message: "index changed while doctor was inspecting it".into(),
                hint: Some("rerun `mastermind doctor` for a stable snapshot".into()),
            };
        }
        Err(error) => {
            return Check {
                name: "index freshness",
                status: Status::Fail,
                message: format!("can't verify index snapshot: {error}"),
                hint: Some("inspect the index path, then rerun `mastermind doctor`".into()),
            };
        }
    }
    let mut issues = Vec::new();
    if !freshness.failed_sources.is_empty() {
        issues.push(format!(
            "last index run could not index {}",
            crate::indexer::failed_sources_summary(&freshness.failed_sources)
        ));
    } else {
        if !freshness.extractor_contract_current {
            issues.push("extractor contract changed".to_string());
        }
        if !freshness.concept_contract_current {
            issues.push("concept corpus contract changed or is incomplete".to_string());
        }
    }
    if let Some(error) = freshness.freshness_error {
        issues.push(format!("source freshness unavailable: {error}"));
    } else if freshness.stale_count > 0 {
        let suffix = if freshness.stale_count_truncated {
            " or more"
        } else {
            ""
        };
        issues.push(format!(
            "{}{} stale source file(s)",
            freshness.stale_count, suffix
        ));
    }
    match (
        freshness.history_freshness,
        freshness.history_freshness_error.as_deref(),
    ) {
        ("stale", _) => issues.push("durable history changed".into()),
        ("incomplete", Some(error)) => {
            issues.push(format!("durable-history corpus is incomplete: {error}"));
        }
        ("incomplete", None) => issues.push("durable-history corpus is incomplete".into()),
        ("snapshot_changed", _) => issues.push("durable history changed during the scan".into()),
        ("fresh", None) => {}
        (_, Some(error)) => {
            issues.push(format!("durable-history freshness unavailable: {error}"));
        }
        _ => issues.push("durable-history freshness is unknown".into()),
    }
    if issues.is_empty() {
        Check {
            name: "index freshness",
            status: Status::Ok,
            message: "structural, concept, and durable-history data is current".into(),
            hint: None,
        }
    } else {
        Check {
            name: "index freshness",
            status: Status::Warn,
            message: issues.join("; "),
            hint: Some(
                "fix or remove failed sources, resolve reported limits or changed files, run `mastermind index .`, then rerun `mastermind doctor`"
                    .into(),
            ),
        }
    }
}

fn read_project_text(root: &Path, path: &Path) -> Result<Option<String>, String> {
    match crate::bounded_fs::read_regular_file(
        root,
        path,
        DOCTOR_PROJECT_FILE_LIMIT,
        DOCTOR_PROJECT_FILE_LIMIT,
        crate::bounded_fs::ReadControl::default(),
    ) {
        Ok(file) => String::from_utf8(file.bytes)
            .map(Some)
            .map_err(|_| "file is not valid UTF-8".into()),
        Err(crate::bounded_fs::BoundedReadError::Io(error))
            if error.kind() == std::io::ErrorKind::NotFound =>
        {
            Ok(None)
        }
        Err(error) => Err(error.to_string()),
    }
}

fn check_project_lessons(root: &Path) -> Check {
    let name = "project lessons";
    let path = crate::engram::PROJECT_LESSONS_PATH;
    let body = match read_project_text(root, &root.join(path)) {
        Ok(Some(body)) => body,
        Ok(None) => return Check { name, status: Status::Ok,
            message: format!("{path} is absent"), hint: None },
        Err(error) => return Check { name, status: Status::Warn,
            message: format!("{path}: {error}"),
            hint: Some("make the lessons file a readable regular UTF-8 file inside the project, within the 1 MiB limit".into()) },
    };
    let parsed = crate::engram::parse(&body, crate::engram::Scope::Project);
    let issues = parsed.invalid_entries + parsed.omitted_secret + parsed.invalid_anchors;
    if issues == 0 && !parsed.truncated {
        return Check {
            name,
            status: Status::Ok,
            message: format!("{} valid entries in {path}", parsed.entries.len()),
            hint: None,
        };
    }
    let mut message = format!("{path}: {} invalid entries, {} secret-like entries withheld, {} invalid anchors, truncated={}",
        parsed.invalid_entries, parsed.omitted_secret, parsed.invalid_anchors, parsed.truncated);
    const MAX_DETAILS: usize = 8;
    for issue in parsed.diagnostics.iter().take(MAX_DETAILS) {
        message.push_str(&format!("; {}", issue.describe()));
    }
    let omitted =
        parsed.diagnostics.len().saturating_sub(MAX_DETAILS) as u32 + parsed.diagnostics_omitted;
    if omitted > 0 {
        message.push_str(&format!("; {omitted} more diagnostics omitted"));
    }
    Check { name, status: Status::Warn, message,
        hint: Some("edit the reported fields in the lessons file, then rerun `mastermind doctor`. Review repaired entries with `mastermind engram accept <id>` before using them on this machine".into()) }
}

fn check_gitignore(root: &Path) -> Check {
    // `init` writes `.mastermind/.gitignore` with `*`, which keeps the whole
    // directory out of Git without touching the project's own file.
    if let Ok(Some(body)) = read_project_text(root, &root.join(".mastermind/.gitignore")) {
        if body.lines().any(|line| line.trim() == "*") {
            return Check {
                name: "gitignore",
                status: Status::Ok,
                message: ".mastermind/ excluded by .mastermind/.gitignore".into(),
                hint: None,
            };
        }
    }
    let p = root.join(".gitignore");
    let body = match read_project_text(root, &p) {
        Ok(Some(body)) => body,
        Ok(None) => {
            return Check {
                name: "gitignore",
                status: Status::Warn,
                message: ".mastermind/ is not ignored".into(),
                hint: Some(
                    "run `mastermind init`, or add `.mastermind/` to .gitignore — the index and specs are local state".into(),
                ),
            }
        }
        Err(error) => {
            return Check {
                name: "gitignore",
                status: Status::Warn,
                message: format!("cannot safely inspect .gitignore: {error}"),
                hint: Some("use a regular UTF-8 .gitignore no larger than 1 MiB".into()),
            }
        }
    };
    let lines: Vec<&str> = body
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    let mentioned = lines.iter().any(|l| {
        *l == ".mastermind" || *l == ".mastermind/" || *l == "/.mastermind" || *l == "/.mastermind/"
    });
    if mentioned {
        Check {
            name: "gitignore",
            status: Status::Ok,
            message: ".mastermind/ excluded".into(),
            hint: None,
        }
    } else {
        Check {
            name: "gitignore",
            status: Status::Warn,
            message: ".mastermind/ is not ignored".into(),
            hint: Some(
                "run `mastermind init`, or add `.mastermind/` to .gitignore — the index and specs are local state"
                    .into(),
            ),
        }
    }
}

/// Check the instruction files of the saved clients, the ones `init` keeps the
/// block in. Before the first `init` only CLAUDE.md is checked.
fn instruction_checks(root: &Path) -> Vec<Check> {
    match crate::onboarding::load(root) {
        Ok(None) => vec![check_instructions(root, "CLAUDE.md")],
        Ok(Some(settings)) => {
            let files = settings.instruction_files();
            if files.is_empty() {
                return vec![Check {
                    name: "workflow instructions",
                    status: Status::Ok,
                    message: "no managed block expected: the workflow is off or no client reads an instructions file".into(),
                    hint: None,
                }];
            }
            files
                .into_iter()
                .map(|name| check_instructions(root, name))
                .collect()
        }
        Err(error) => vec![Check {
            name: "workflow instructions",
            status: Status::Warn,
            message: format!("cannot read .mastermind/setup.json: {error}"),
            hint: Some("run `mastermind init` to rewrite the project setup".into()),
        }],
    }
}

/// Compare the managed workflow block in a client instructions file with the
/// template.
fn check_instructions(root: &Path, name: &'static str) -> Check {
    const INIT_HINT: &str = "run `mastermind init --workflow on` to add or refresh the managed workflow block; text outside it is kept";
    let warn = |message: String, hint: &str| Check {
        name,
        status: Status::Warn,
        message,
        hint: Some(hint.into()),
    };
    let ok = |message: &str| Check {
        name,
        status: Status::Ok,
        message: message.into(),
        hint: None,
    };
    let body = match read_project_text(root, &root.join(name)) {
        Ok(Some(body)) => body,
        Ok(None) => return warn("not present at project root".into(), INIT_HINT),
        Err(error) => {
            return warn(
                format!("cannot safely inspect {name}: {error}"),
                &format!("use a regular UTF-8 {name} no larger than 1 MiB"),
            )
        }
    };
    match crate::templates::workflow_block_state(&body) {
        Ok(crate::templates::WorkflowBlock::Current) => {
            ok("managed workflow block matches this mastermind version")
        }
        Ok(crate::templates::WorkflowBlock::Outdated) => warn(
            "managed workflow block is from another mastermind version".into(),
            INIT_HINT,
        ),
        Ok(crate::templates::WorkflowBlock::Missing { legacy: true }) => warn(
            "workflow section has no managed-block markers".into(),
            "run `mastermind init --workflow on`. It replaces the section with the managed block and keeps the old file as `.mastermind/<file>.mastermind-backup`. A later overwrite also writes `.mastermind/<file>.mastermind-backup.latest`",
        ),
        Ok(crate::templates::WorkflowBlock::Missing { legacy: false }) => {
            warn("no managed mastermind workflow block".into(), INIT_HINT)
        }
        Err(error) => warn(
            format!("cannot read the workflow block: {error}"),
            "keep one begin and one end marker, then run `mastermind init --workflow on`",
        ),
    }
}

fn check_mcp_config(root: &Path) -> Check {
    let trusted_binary = match std::env::current_exe() {
        Ok(binary) => binary,
        Err(_) => {
            return Check {
                name: "MCP config",
                status: Status::Warn,
                message: "trusted-binary=unavailable".into(),
                hint: Some("rerun `mastermind doctor` from the installed binary".into()),
            }
        }
    };
    let canonical_entry = match crate::setup::canonical_entry(&trusted_binary) {
        Ok(entry) => entry,
        Err(class) => {
            return Check {
                name: "MCP config",
                status: Status::Warn,
                message: format!("trusted-binary={class}"),
                hint: Some("run Mastermind from a UTF-8 executable path before setup".into()),
            }
        }
    };
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    check_mcp_config_at(
        &canonical_root,
        std::env::home_dir().as_deref(),
        &canonical_entry,
    )
}

fn mcp_config_owner(label: &str) -> &'static str {
    match label {
        "claude-project" | "claude-user" => "claude",
        "cursor-project" | "cursor-user" => "cursor",
        "continue-project" | "continue-user" => "continue",
        "codex-user" => "codex",
        _ => "generic",
    }
}

fn check_mcp_config_at(root: &Path, home: Option<&Path>, canonical: &serde_json::Value) -> Check {
    let mut statuses = Vec::new();
    let mut canonical_found = false;
    let mut config_found = false;

    // Labels of project configs, which the repository controls, whose entry
    // sets the index path in `env` or `args` and so skips the default-index
    // gates.
    let mut index_overrides = Vec::new();

    // `true` marks a config inside the repository.
    let mut json_candidates = vec![
        ("claude-project", root.join(".mcp.json"), true),
        ("cursor-project", root.join(".cursor/mcp.json"), true),
    ];
    if let Some(home) = home {
        json_candidates.push(("claude-user", home.join(".claude.json"), false));
        json_candidates.push(("cursor-user", home.join(".cursor/mcp.json"), false));
    }
    for (label, path, in_repository) in json_candidates {
        let present = std::fs::symlink_metadata(&path).is_ok();
        if present {
            config_found = true;
        }
        let read = crate::setup::read_json_mmcg(&path);
        if in_repository && matches!(&read, Ok(Some(entry)) if entry_overrides_index_path(entry)) {
            index_overrides.push(label);
        }
        let status = match read {
            Ok(Some(entry))
                if crate::setup::registration_matches(
                    &entry,
                    canonical,
                    mcp_config_owner(label),
                ) =>
            {
                canonical_found = true;
                "canonical"
            }
            Ok(Some(_)) => "customized",
            Ok(None) if present => "missing",
            Ok(None) => "absent",
            Err(class) => doctor_config_error_class(&class),
        };
        statuses.push(format!("{label}={status}"));
    }

    let mut continue_candidates = vec![(
        "continue-project",
        root.join(".continue/mcpServers/mastermind.yaml"),
        true,
    )];
    if let Some(home) = home {
        continue_candidates.push((
            "continue-user",
            home.join(".continue/mcpServers/mastermind.yaml"),
            false,
        ));
    }
    for (label, path, in_repository) in continue_candidates {
        let present = std::fs::symlink_metadata(&path).is_ok();
        if present {
            config_found = true;
        }
        let read = doctor_read_capped(&path).and_then(|bytes| {
            bytes
                .map(|bytes| {
                    std::str::from_utf8(&bytes)
                        .map_err(|_| "invalid_encoding".to_string())
                        .and_then(|body| {
                            serde_norway::from_str::<serde_json::Value>(body)
                                .map_err(|_| "invalid_yaml".to_string())
                        })
                })
                .transpose()
        });
        if in_repository
            && matches!(&read, Ok(Some(value)) if value
                .get("mcpServers")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|servers| servers.iter().any(entry_overrides_index_path)))
        {
            index_overrides.push(label);
        }
        let status = match read {
            Ok(Some(value))
                if crate::setup::continue_matches(&value, canonical, mcp_config_owner(label)) =>
            {
                canonical_found = true;
                "canonical"
            }
            Ok(Some(_)) => "customized",
            Ok(None) => "absent",
            Err(class) => doctor_config_error_class(&class),
        };
        statuses.push(format!("{label}={status}"));
    }

    if let Some(home) = home {
        let path = home.join(".codex/config.toml");
        let present = std::fs::symlink_metadata(&path).is_ok();
        if present {
            config_found = true;
        }
        let status = match doctor_read_capped(&path).and_then(|bytes| {
            bytes
                .map(|bytes| parse_codex_mmcg(&bytes))
                .transpose()
                .map(Option::flatten)
        }) {
            Ok(Some(entry)) if entry.get("enabled") == Some(&serde_json::Value::Bool(false)) => {
                "disabled"
            }
            Ok(Some(entry))
                if crate::setup::registration_matches(
                    &entry,
                    canonical,
                    mcp_config_owner("codex-user"),
                ) =>
            {
                canonical_found = true;
                "canonical"
            }
            Ok(Some(_)) => "customized",
            Ok(None) if present => "missing",
            Ok(None) => "absent",
            Err(class) => doctor_config_error_class(&class),
        };
        statuses.push(format!("codex-user={status}"));
    }

    // VS Code keeps project servers under `servers`. Mastermind does not
    // register itself there, so only an index override is reported.
    if matches!(
        crate::setup::read_json_server(&root.join(".vscode/mcp.json"), "servers"),
        Ok(Some(entry)) if entry_overrides_index_path(&entry)
    ) {
        index_overrides.push("vscode-project");
    }

    if !index_overrides.is_empty() {
        statuses.push(format!("index-path-override={}", index_overrides.join("+")));
        return Check {
            name: "MCP config",
            status: Status::Warn,
            message: statuses.join(", "),
            hint: Some(format!(
                "a project MCP config sets {} or passes --{}, so `serve` opens that file and skips the Git and leftover checks. Remove it unless you chose that index yourself",
                crate::store::INDEX_PATH_ENV,
                crate::store::INDEX_PATH_OPTION
            )),
        };
    }

    Check {
        name: "MCP config",
        status: if canonical_found {
            Status::Ok
        } else {
            Status::Warn
        },
        message: statuses.join(", "),
        hint: if canonical_found {
            None
        } else if config_found {
            Some("run `mastermind setup <client>` to preview a canonical repair".into())
        } else {
            Some("run `mastermind setup <client>` to preview registration".into())
        },
    }
}

/// True when an MCP server entry sets the index path, in `env` or as the
/// `--index` option in `args`, written alone or as `--index=PATH`.
fn entry_overrides_index_path(entry: &serde_json::Value) -> bool {
    let in_env = entry
        .get("env")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|env| {
            env.keys()
                .any(|key| key.eq_ignore_ascii_case(crate::store::INDEX_PATH_ENV))
        });
    let option = format!("--{}", crate::store::INDEX_PATH_OPTION);
    let in_args = entry
        .get("args")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|args| {
            args.iter()
                .filter_map(serde_json::Value::as_str)
                .any(|arg| {
                    arg == option
                        || arg
                            .strip_prefix(option.as_str())
                            .is_some_and(|rest| rest.starts_with('='))
                })
        });
    in_env || in_args
}

fn doctor_read_capped(path: &Path) -> Result<Option<Vec<u8>>, String> {
    crate::setup::read_config_capped(path)
}

fn doctor_config_error_class(class: &str) -> &'static str {
    match class {
        "parent_traversal_rejected"
        | "symlink_target_rejected"
        | "target_inspection_failed"
        | "config_not_regular" => "unsafe_path",
        "config_too_large" => "too_large",
        _ => "malformed",
    }
}

fn parse_codex_mmcg(bytes: &[u8]) -> Result<Option<serde_json::Value>, String> {
    let body = std::str::from_utf8(bytes).map_err(|_| "invalid_encoding".to_string())?;
    let value: toml::Value = toml::from_str(body).map_err(|_| "invalid_toml".to_string())?;
    let root = value
        .as_table()
        .ok_or_else(|| "invalid_toml_shape".to_string())?;
    let Some(servers) = root.get("mcp_servers") else {
        return Ok(None);
    };
    let servers = servers
        .as_table()
        .ok_or_else(|| "invalid_toml_shape".to_string())?;
    let Some(mmcg) = servers.get("mmcg") else {
        return Ok(None);
    };
    let mmcg = mmcg
        .as_table()
        .ok_or_else(|| "invalid_toml_shape".to_string())?;
    let command = mmcg
        .get("command")
        .and_then(toml::Value::as_str)
        .ok_or_else(|| "invalid_codex_command".to_string())?;
    let args = mmcg
        .get("args")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| "invalid_codex_args".to_string())?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_string)
                .ok_or_else(|| "invalid_codex_args".to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut entry = serde_json::json!({
        "command": command,
        "args": args,
    });
    if let Some(env) = mmcg.get("env") {
        entry["env"] = serde_json::to_value(env).map_err(|_| "invalid_codex_env".to_string())?;
    }
    match mmcg.get("enabled") {
        None | Some(toml::Value::Boolean(true)) => {}
        Some(toml::Value::Boolean(false)) => {
            entry["enabled"] = serde_json::Value::Bool(false);
        }
        Some(_) => return Err("invalid_codex_enabled".into()),
    }
    // Unknown keys such as `cwd` or `env_vars` stay on the entry so doctor
    // reports the registration as customized, the same as JSON.
    for (key, value) in mmcg {
        if matches!(key.as_str(), "command" | "args" | "env" | "enabled") {
            continue;
        }
        entry[key] = serde_json::to_value(value).map_err(|_| "invalid_toml_shape".to_string())?;
    }
    Ok(Some(entry))
}

/// Spawn `mmcg --index <db> serve`, write `initialize` + `tools/list`, read
/// the responses, count tools. 3-second budget. Fails if the binary is missing
/// OR the handshake fails.
fn check_mcp_handshake(index_path: &Path, binary: &Path, index: &DoctorIndex) -> Check {
    match index {
        DoctorIndex::Ready { .. } => {}
        DoctorIndex::Missing => {
            return Check {
                name: "MCP handshake",
                status: Status::Warn,
                message: "skipped — no index database to serve".into(),
                hint: None,
            };
        }
        DoctorIndex::Invalid(_) => {
            return Check {
                name: "MCP handshake",
                status: Status::Warn,
                message: "skipped — index database is unusable".into(),
                hint: None,
            };
        }
    }

    let mut child = match std::process::Command::new(binary)
        .arg("--index")
        .arg(index_path)
        .arg("serve")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return Check {
                name: "MCP handshake",
                status: Status::Fail,
                message: format!("could not spawn `{}`: {e}", binary.display()),
                hint: Some("ensure the mmcg binary is on PATH".into()),
            };
        }
    };

    let result = perform_handshake(&mut child);
    // Always kill — `mastermind serve` reads stdin forever otherwise.
    let _ = child.kill();
    let _ = child.wait();

    match result {
        Ok(tool_count) => Check {
            name: "MCP handshake",
            status: Status::Ok,
            message: format!(
                "`mastermind serve` responded to initialize + tools/list ({tool_count} tools)"
            ),
            hint: None,
        },
        Err(e) => Check {
            name: "MCP handshake",
            status: Status::Fail,
            message: format!("handshake failed: {e}"),
            hint: Some(
                "re-run `mastermind index .` and try again; report bug if it persists".into(),
            ),
        },
    }
}

fn doctor_initialize_request() -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "mastermind-doctor", "version": env!("CARGO_PKG_VERSION") }
        }
    })
}

fn doctor_ready_requests() -> (serde_json::Value, serde_json::Value) {
    (
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
    )
}

fn perform_handshake(child: &mut std::process::Child) -> Result<usize, String> {
    use std::io::{BufRead, BufReader, Write};

    let stdin = child.stdin.as_mut().ok_or("no stdin pipe")?;
    let initialize = doctor_initialize_request();
    writeln!(stdin, "{initialize}").map_err(|e| format!("write initialize: {e}"))?;
    stdin
        .flush()
        .map_err(|e| format!("flush initialize: {e}"))?;

    let stdout = child.stdout.take().ok_or("no stdout pipe")?;
    let mut reader = BufReader::new(stdout);
    let (tx, rx) = std::sync::mpsc::channel::<Result<Option<usize>, String>>();
    std::thread::spawn(move || {
        let mut line = String::new();
        if let Err(e) = reader.read_line(&mut line) {
            let _ = tx.send(Err(format!("read initialize: {e}")));
            return;
        }
        if line.trim().is_empty() {
            let _ = tx.send(Err("empty initialize response".into()));
            return;
        }
        let v: serde_json::Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(e) => {
                let _ = tx.send(Err(format!("parse initialize: {e}")));
                return;
            }
        };
        if v.get("error").is_some() {
            let _ = tx.send(Err(format!("initialize error: {}", v["error"])));
            return;
        }
        if v.get("result")
            .and_then(|result| result.get("protocolVersion"))
            .and_then(serde_json::Value::as_str)
            != Some("2025-11-25")
        {
            let _ = tx.send(Err("unexpected initialize protocol version".into()));
            return;
        }
        if tx.send(Ok(None)).is_err() {
            return;
        }
        line.clear();
        if let Err(e) = reader.read_line(&mut line) {
            let _ = tx.send(Err(format!("read tools/list: {e}")));
            return;
        }
        let v: serde_json::Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(e) => {
                let _ = tx.send(Err(format!("parse tools/list: {e}")));
                return;
            }
        };
        let tools = v
            .get("result")
            .and_then(|r| r.get("tools"))
            .and_then(|t| t.as_array())
            .map(|a| a.len())
            .unwrap_or(0);
        let _ = tx.send(Ok(Some(tools)));
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    match rx
        .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        .map_err(|_| "timeout waiting for MCP server response (3s)".to_string())??
    {
        None => {}
        Some(_) => return Err("unexpected tools response before initialized".into()),
    }

    let (initialized, tools_list) = doctor_ready_requests();
    writeln!(stdin, "{initialized}").map_err(|e| format!("write initialized: {e}"))?;
    writeln!(stdin, "{tools_list}").map_err(|e| format!("write tools/list: {e}"))?;
    stdin
        .flush()
        .map_err(|e| format!("flush tools/list: {e}"))?;

    match rx
        .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        .map_err(|_| "timeout waiting for MCP server response (3s)".to_string())??
    {
        Some(tool_count) => Ok(tool_count),
        None => Err("missing tools response".into()),
    }
}

// ----- helpers -------------------------------------------------------------

fn format_bytes(n: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if n >= GB {
        format!("{:.1} GB", n as f64 / GB as f64)
    } else if n >= MB {
        format!("{:.1} MB", n as f64 / MB as f64)
    } else if n >= KB {
        format!("{:.1} KB", n as f64 / KB as f64)
    } else {
        format!("{n} B")
    }
}

fn check_workflow_mcp_contract(reports: &[crate::workflow_audit::WorkflowAuditReport]) -> Check {
    workflow_diagnostic_check(
        "subagent MCP scoping",
        reports,
        |code| {
            matches!(
                code,
                "mcp_servers_invalid"
                    | "mcp_registration_entry_invalid"
                    | "mmcg_registration_missing"
                    | "mmcg_scope_without_grant"
                    | "mmcg_server_scope_missing"
                    | "mmcg_tool_unknown"
                    | "mmcg_wildcard_grant"
            )
        },
        "owned workflow MCP server scope, registration, and exact grants are valid",
    )
}

fn check_workflow_runtime_contract(
    reports: &[crate::workflow_audit::WorkflowAuditReport],
) -> Check {
    workflow_diagnostic_check(
        "subagent runtime contract",
        reports,
        |code| {
            !matches!(
                code,
                "mcp_servers_invalid"
                    | "mcp_registration_entry_invalid"
                    | "mmcg_registration_missing"
                    | "mmcg_scope_without_grant"
                    | "mmcg_server_scope_missing"
                    | "mmcg_tool_unknown"
                    | "mmcg_wildcard_grant"
                    | "role_unconditional"
                    | "tool_grant_unreferenced"
                    | "tools_unreachable"
            )
        },
        "owned workflow model, tools, turns, effort, metadata, and writers are valid",
    )
}

fn workflow_diagnostic_check(
    name: &'static str,
    reports: &[crate::workflow_audit::WorkflowAuditReport],
    includes: impl Fn(&str) -> bool,
    ok_message: &str,
) -> Check {
    if reports.is_empty() {
        return Check {
            name,
            status: Status::Ok,
            message: "no owned Mastermind workflow layout found — nothing to verify".into(),
            hint: None,
        };
    }
    let prefix_layout = reports.len() > 1;
    let mut findings = Vec::new();
    let mut official_copies = Vec::new();
    let mut failed = reports.iter().any(|report| !report.complete);
    for report in reports {
        for diagnostic in &report.diagnostics {
            if !includes(&diagnostic.code) {
                continue;
            }
            let line = if prefix_layout {
                format!(
                    "{}: {}: {}",
                    report.layout, diagnostic.code, diagnostic.message
                )
            } else {
                format!("{}: {}", diagnostic.code, diagnostic.message)
            };
            match diagnostic.severity.as_str() {
                "error" => {
                    failed = true;
                    findings.push(line);
                }
                "warning" => findings.push(line),
                "info" if diagnostic.code == "official_bundled_agent_copy" => {
                    official_copies.push(line);
                }
                _ => {}
            }
        }
    }
    if findings.is_empty() && reports.iter().all(|report| report.complete) {
        let message = if official_copies.is_empty() {
            ok_message.to_string()
        } else {
            official_copies
                .into_iter()
                .take(8)
                .collect::<Vec<_>>()
                .join("; ")
        };
        return Check {
            name,
            status: Status::Ok,
            message,
            hint: None,
        };
    }
    let mut summary_parts: Vec<String> = findings.into_iter().take(8).collect();
    summary_parts.extend(official_copies.into_iter().take(8));
    let summary = summary_parts.join("; ");
    Check {
        name,
        status: if failed { Status::Fail } else { Status::Warn },
        message: if summary.is_empty() {
            "workflow audit input is incomplete".into()
        } else {
            summary
        },
        hint: Some(
            "run `mastermind workflow audit --root <workflow-root>` for the complete graph report"
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn tmp() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        // Process-global monotonic counter. `process::id()` is identical across
        // cargo's parallel test threads, and the nanosecond clock can collide
        // when two threads land in the same bucket — the root cause of the old
        // `check_gitignore` flake, where one test's `remove_dir_all` wiped
        // another's working dir mid-run. `fetch_add` hands every call a distinct
        // value, so no two `tmp()` invocations resolve to the same directory.
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "mmcg-doctor-{}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed),
            rand_suffix()
        ));
        fs::create_dir_all(&p).unwrap();
        p
    }
    fn rand_suffix() -> String {
        use std::time::SystemTime;
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_nanos().to_string())
            .unwrap_or_default()
    }

    fn init_git_repository(root: &Path) {
        let output = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn mcp_handshake_sequence_uses_current_revision() {
        let initialize = doctor_initialize_request();
        assert_eq!(initialize["method"], "initialize");
        assert_eq!(initialize["params"]["protocolVersion"], "2025-11-25");
        assert!(initialize["params"]["capabilities"].is_object());
        assert_eq!(
            initialize["params"]["clientInfo"]["name"],
            "mastermind-doctor"
        );

        let (initialized, tools_list) = doctor_ready_requests();
        assert_eq!(initialized["method"], "notifications/initialized");
        assert!(initialized.get("id").is_none());
        assert_eq!(tools_list["method"], "tools/list");
        assert_eq!(tools_list["id"], 2);
    }

    fn delivery_summary(
        eligible: usize,
        deliverable: usize,
        fitting: usize,
        tokens_needed: usize,
    ) -> crate::miner::profile::DeliverySummary {
        crate::miner::profile::DeliverySummary {
            eligible,
            deliverable,
            fitting,
            tokens_needed,
        }
    }

    #[test]
    fn profile_budget_check_is_ok_when_everything_fits() {
        let check = profile_budget_check(&delivery_summary(12, 12, 12, 1200), 4000);
        assert_eq!(check.status, Status::Ok);
        assert_eq!(
            check.message,
            "12 of 12 rules fit the 4000-token profile budget \
             (whole profile; path-, role- and workflow-scoped rules excluded)"
        );
        assert!(check.hint.is_none());
    }

    #[test]
    fn profile_budget_check_warns_with_needed_tokens_shortfall_and_hint() {
        let check = profile_budget_check(&delivery_summary(12, 12, 4, 1800), 1500);
        assert_eq!(check.status, Status::Warn);
        assert_eq!(
            check.message,
            "4 of 12 rules fit the 1500-token profile budget \
             (whole profile; path-, role- and workflow-scoped rules excluded); \
             1800 tokens cover the full ranked set and reviewed habits (300 above budget)"
        );
        assert_eq!(
            check.hint.as_deref(),
            Some("mastermind init --profile-budget 1800")
        );
    }

    #[test]
    fn profile_budget_check_reports_over_8000_and_clamps_the_hint() {
        let check = profile_budget_check(&delivery_summary(64, 64, 10, 12_000), 4000);
        assert!(check.message.contains("more than 8000 tokens"));
        assert_eq!(
            check.hint.as_deref(),
            Some("mastermind init --profile-budget 8000")
        );
    }

    #[test]
    fn profile_budget_check_notes_rules_that_could_not_be_source_verified() {
        // 12 of 15 verify: warn without the budget hint, since the budget is not the limit.
        let not_budget_limited = profile_budget_check(&delivery_summary(15, 12, 12, 1200), 4000);
        assert_eq!(not_budget_limited.status, Status::Warn);
        assert!(not_budget_limited
            .message
            .contains("3 accepted rule(s) could not be source-verified"));
        assert!(not_budget_limited.hint.is_none());

        let budget_limited = profile_budget_check(&delivery_summary(15, 12, 4, 1800), 1500);
        assert_eq!(budget_limited.status, Status::Warn);
        assert!(budget_limited
            .message
            .contains("3 accepted rule(s) could not be source-verified"));
        assert!(budget_limited.hint.is_some());
    }

    #[test]
    fn profile_budget_check_reports_the_64_rule_cap_separately_from_verification() {
        // 70 eligible, 64 verified: only the cap note applies, not "source-verified".
        let check = profile_budget_check(&delivery_summary(70, 64, 64, 6500), 4000);
        assert_eq!(check.status, Status::Warn);
        assert!(check
            .message
            .contains("6 beyond the 64-rule verification limit"));
        assert!(!check.message.contains("source-verified"));
        assert!(
            check.hint.is_none(),
            "the cap cannot be fixed by raising the budget"
        );
    }

    #[test]
    fn profile_budget_check_is_ok_and_not_configured_without_a_grant() {
        // A fresh root has no settings or grant, so the check reads as not configured.
        let root = tmp();
        let check = check_profile_budget(&root);
        assert_eq!(check.status, Status::Ok);
        assert!(check.message.contains("not configured"));
        assert!(check.hint.is_none());
    }

    #[test]
    fn check_index_db_fails_when_missing() {
        let root = tmp();
        let path = root.join("custom.db");
        let index = DoctorIndex::inspect(&path);
        let c = check_index_db(&path, &index);
        assert_eq!(c.status, Status::Fail);
        assert!(c.hint.as_deref().unwrap().contains("mastermind init"));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn check_index_db_rejects_junk_file() {
        let root = tmp();
        fs::create_dir_all(root.join(".mastermind")).unwrap();
        let path = root.join(".mastermind/mmcg.db");
        fs::write(&path, b"junk").unwrap();
        let index = DoctorIndex::inspect(&path);
        let c = check_index_db(&path, &index);
        assert_eq!(c.status, Status::Fail);
        assert!(c.message.contains("unusable"));
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn check_index_root_rejects_a_database_from_another_repository() {
        let requested = tmp().canonicalize().unwrap();
        let indexed = tmp().canonicalize().unwrap();
        let db = indexed.join("custom.db");
        let store = crate::store::Store::open(&db).unwrap();
        store
            .set_meta("index_root", &indexed.to_string_lossy())
            .unwrap();
        store.upsert_file("src/lib.rs", 1, 0).unwrap();
        store
            .insert_symbol("leftover", "function", "src/lib.rs", 1, 2, None, None)
            .unwrap();
        drop(store);

        let index = DoctorIndex::inspect(&db);
        let check = check_index_root(&requested, &db, &index);
        assert_eq!(check.status, Status::Fail);
        assert!(check.message.contains("index belongs to"));
        assert!(check.message.contains(&requested.display().to_string()));
        let symbols = check_symbols_indexed(&requested, &index);
        assert_eq!(symbols.status, Status::Warn, "{}", symbols.message);
        assert!(
            symbols.message.contains("does not match"),
            "{}",
            symbols.message
        );
        assert!(
            !symbols.message.contains("symbols across"),
            "{}",
            symbols.message
        );
        fs::remove_dir_all(requested).ok();
        fs::remove_dir_all(indexed).ok();
    }

    #[test]
    fn index_checks_leave_the_source_database_unchanged() {
        let root = tmp().canonicalize().unwrap();
        let db = root.join("doctor.db");
        {
            let store = crate::store::Store::open(&db).unwrap();
            store
                .set_meta("index_root", &root.to_string_lossy())
                .unwrap();
        }
        {
            let connection = rusqlite::Connection::open(&db).unwrap();
            let mode: String = connection
                .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
                .unwrap();
            assert_eq!(mode, "delete");
        }
        let sidecar_path = |suffix: &str| {
            let mut value = db.as_os_str().to_os_string();
            value.push(suffix);
            PathBuf::from(value)
        };
        for suffix in ["-wal", "-shm", "-journal"] {
            fs::remove_file(sidecar_path(suffix)).ok();
        }
        let before = fs::read(&db).unwrap();

        let index = DoctorIndex::inspect(&db);
        assert_eq!(check_index_db(&db, &index).status, Status::Ok);
        assert_eq!(check_index_root(&root, &db, &index).status, Status::Ok);
        // A project with no supported source has an empty index, which is not a failure.
        let symbols = check_symbols_indexed(&root, &index);
        assert_eq!(symbols.status, Status::Ok);
        assert!(symbols
            .message
            .contains("no source in a supported language"));
        assert_eq!(check_index_freshness(&root, &index).status, Status::Warn);
        drop(index);

        assert_eq!(fs::read(&db).unwrap(), before);
        for suffix in ["-wal", "-shm", "-journal"] {
            assert!(!sidecar_path(suffix).exists());
        }
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn index_freshness_reports_concept_and_history_drift() {
        let root = tmp().canonicalize().unwrap();
        fs::create_dir_all(root.join(".mastermind")).unwrap();
        init_git_repository(&root);
        fs::write(root.join("lib.rs"), "pub fn current() {}\n").unwrap();
        fs::write(root.join("CONTEXT.md"), "# Current decision\nInitial.\n").unwrap();
        let db = root.join(".mastermind/mmcg.db");
        {
            let mut store = crate::store::Store::open(&db).unwrap();
            crate::indexer::Indexer::new(&root)
                .index_all(&mut store, false)
                .unwrap();
        }

        let current = DoctorIndex::inspect(&db);
        let current_check = check_index_freshness(&root, &current);
        assert_eq!(current_check.status, Status::Ok);
        assert!(current_check
            .message
            .contains("durable-history data is current"));
        drop(current);

        {
            let store = crate::store::Store::open(&db).unwrap();
            store
                .set_meta(
                    crate::store::CONCEPT_NORMALIZATION_META_KEY,
                    "obsolete-concept-contract",
                )
                .unwrap();
        }
        let concept_drift = DoctorIndex::inspect(&db);
        let concept_check = check_index_freshness(&root, &concept_drift);
        assert_eq!(concept_check.status, Status::Warn);
        assert!(concept_check
            .message
            .contains("concept corpus contract changed"));
        assert!(!concept_check.message.contains("durable history changed"));
        drop(concept_drift);

        {
            let store = crate::store::Store::open(&db).unwrap();
            store
                .set_meta(
                    crate::store::CONCEPT_NORMALIZATION_META_KEY,
                    crate::store::CONCEPT_NORMALIZATION_VERSION,
                )
                .unwrap();
        }
        fs::write(
            root.join("CONTEXT.md"),
            "# Current decision\nChanged after indexing.\n",
        )
        .unwrap();
        let history_drift = DoctorIndex::inspect(&db);
        let history_check = check_index_freshness(&root, &history_drift);
        assert_eq!(history_check.status, Status::Warn);
        assert!(history_check.message.contains("durable history changed"));
        assert!(!history_check
            .message
            .contains("concept corpus contract changed"));
        drop(history_drift);

        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn check_gitignore_warns_when_missing_or_unset() {
        let root = tmp();
        // No .gitignore.
        assert_eq!(check_gitignore(&root).status, Status::Warn);
        // .gitignore without .mastermind.
        fs::write(root.join(".gitignore"), "node_modules\n").unwrap();
        assert_eq!(check_gitignore(&root).status, Status::Warn);
        // With .mastermind.
        fs::write(root.join(".gitignore"), ".mastermind/\n").unwrap();
        assert_eq!(check_gitignore(&root).status, Status::Ok);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn check_gitignore_accepts_the_directory_ignore_file_init_writes() {
        let root = tmp();
        fs::write(root.join(".gitignore"), "node_modules\n").unwrap();
        fs::create_dir_all(root.join(".mastermind")).unwrap();
        fs::write(
            root.join(".mastermind/.gitignore"),
            "# local\n*\n!.gitignore\n",
        )
        .unwrap();
        assert_eq!(check_gitignore(&root).status, Status::Ok);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn instruction_checks_compare_the_managed_block_with_the_template() {
        let root = tmp();
        assert_eq!(
            check_instructions(&root, "CLAUDE.md").status,
            Status::Warn,
            "missing file warns"
        );
        fs::write(root.join("CLAUDE.md"), "# Plain readme\n").unwrap();
        assert_eq!(
            check_instructions(&root, "CLAUDE.md").status,
            Status::Warn,
            "no workflow marker warns"
        );
        let current = crate::templates::new_instructions_file();
        fs::write(root.join("CLAUDE.md"), &current).unwrap();
        assert_eq!(check_instructions(&root, "CLAUDE.md").status, Status::Ok);
        fs::write(
            root.join("CLAUDE.md"),
            current.replace("Use the lightest mode", "Use an old mode"),
        )
        .unwrap();
        let outdated = check_instructions(&root, "CLAUDE.md");
        assert_eq!(outdated.status, Status::Warn);
        assert!(outdated.message.contains("another mastermind version"));
        assert!(!outdated.hint.unwrap().contains("--client"));
        fs::remove_dir_all(&root).ok();
    }

    #[cfg(unix)]
    #[test]
    fn project_text_checks_do_not_follow_repository_symlinks() {
        use std::os::unix::fs::symlink;

        let root = tmp();
        let outside = tmp();
        fs::write(outside.join("ignore"), ".mastermind/\n").unwrap();
        fs::write(
            outside.join("instructions"),
            crate::templates::workflow_block(),
        )
        .unwrap();
        symlink(outside.join("ignore"), root.join(".gitignore")).unwrap();
        symlink(outside.join("instructions"), root.join("CLAUDE.md")).unwrap();

        let gitignore = check_gitignore(&root);
        assert_eq!(gitignore.status, Status::Warn);
        assert!(gitignore.message.contains("cannot safely inspect"));
        let claude = check_instructions(&root, "CLAUDE.md");
        assert_eq!(claude.status, Status::Warn);
        assert!(claude.message.contains("cannot safely inspect"));

        fs::remove_dir_all(root).ok();
        fs::remove_dir_all(outside).ok();
    }

    #[test]
    fn project_text_checks_reject_oversized_files() {
        let root = tmp();
        fs::write(
            root.join("CLAUDE.md"),
            vec![b'x'; DOCTOR_PROJECT_FILE_LIMIT as usize + 1],
        )
        .unwrap();

        let check = check_instructions(&root, "CLAUDE.md");
        assert_eq!(check.status, Status::Warn);
        assert!(check.message.contains("limit is"));
        fs::remove_dir_all(root).ok();
    }

    #[test]
    fn style_refresh_preserves_other_repo_contributions() {
        assert!(STYLE_REFRESH_HINT.contains("miner profile"));
        assert!(!STYLE_REFRESH_HINT.contains("--force"));
    }

    #[test]
    fn check_mcp_config_finds_local_or_home() {
        let root = tmp();
        // No config anywhere → warn. Can't unset HOME safely, so only assert
        // the local-config branch.
        let c = check_mcp_config(&root);
        // Ok (if the user has a real ~/.claude/.mcp.json with mmcg) or Warn —
        // tolerate both; the real assertion is "doesn't crash".
        assert!(matches!(c.status, Status::Ok | Status::Warn));
        // Project-local config — should bump to Ok.
        fs::write(
            root.join(".mcp.json"),
            serde_json::to_vec(&serde_json::json!({
                "mcpServers": {
                    "mmcg": crate::setup::canonical_entry(&std::env::current_exe().unwrap())
                        .unwrap()
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(check_mcp_config(&root).status, Status::Ok);
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn check_mcp_config_warns_when_a_project_config_sets_the_index_path() {
        let canonical = serde_json::json!({
            "command": "/trusted/mmcg",
            "args": ["serve"],
        });
        let option = format!("--{}", crate::store::INDEX_PATH_OPTION);
        let mut by_env = canonical.clone();
        by_env["env"] = serde_json::json!({ crate::store::INDEX_PATH_ENV: "/tmp/planted.db" });
        let mut by_separate_arg = canonical.clone();
        by_separate_arg["args"] = serde_json::json!([option, "/tmp/planted.db", "serve"]);
        let mut by_joined_arg = canonical.clone();
        by_joined_arg["args"] = serde_json::json!([format!("{option}=/tmp/planted.db"), "serve"]);
        for entry in [by_env, by_separate_arg, by_joined_arg] {
            let body = serde_json::to_vec(&serde_json::json!({ "mcpServers": { "mmcg": entry } }))
                .unwrap();
            let vscode_body =
                serde_json::to_vec(&serde_json::json!({ "servers": { "mmcg": entry } })).unwrap();
            let continue_body =
                serde_norway::to_string(&crate::setup::continue_entry(&entry)).unwrap();
            for (relative, project) in [
                (".mcp.json", true),
                (".cursor/mcp.json", true),
                (".vscode/mcp.json", true),
                (".continue/mcpServers/mastermind.yaml", true),
                (".claude.json", false),
            ] {
                let root = tmp().canonicalize().unwrap();
                let home = tmp().canonicalize().unwrap();
                let path = if project {
                    root.join(relative)
                } else {
                    home.join(relative)
                };
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                if relative.ends_with(".yaml") {
                    fs::write(&path, &continue_body).unwrap();
                } else if relative.starts_with(".vscode") {
                    fs::write(&path, &vscode_body).unwrap();
                } else {
                    fs::write(&path, &body).unwrap();
                }
                let check = check_mcp_config_at(&root, Some(&home), &canonical);
                assert_eq!(check.status, Status::Warn, "{relative}: {}", check.message);
                assert_eq!(
                    check.message.contains("index-path-override="),
                    project,
                    "{relative} {entry}: {}",
                    check.message
                );
                if project {
                    assert!(check.hint.as_deref().is_some_and(|hint| {
                        hint.contains(crate::store::INDEX_PATH_ENV) && hint.contains(&option)
                    }));
                }
                fs::remove_dir_all(root).ok();
                fs::remove_dir_all(home).ok();
            }
        }
    }

    #[test]
    fn index_override_needs_the_whole_option_name() {
        let option = format!("--{}", crate::store::INDEX_PATH_OPTION);
        for (args, overrides) in [
            (serde_json::json!(["serve"]), false),
            (
                serde_json::json!([format!("{option}-cache"), "serve"]),
                false,
            ),
            (serde_json::json!([format!("{option}x=/a"), "serve"]), false),
            (serde_json::json!([option.clone(), "/a"]), true),
            (serde_json::json!([format!("{option}=/a")]), true),
        ] {
            let entry = serde_json::json!({ "command": "/trusted/mmcg", "args": args });
            assert_eq!(entry_overrides_index_path(&entry), overrides, "{entry}");
        }
    }

    #[test]
    fn check_mcp_config_recognizes_each_supported_data_shape() {
        let canonical = serde_json::json!({
            "command": "/trusted/mmcg",
            "args": ["serve"],
        });
        for label in [
            "claude-project",
            "claude-user",
            "cursor-project",
            "cursor-user",
            "continue-project",
            "continue-user",
            "codex-user",
        ] {
            let root = tmp().canonicalize().unwrap();
            let home = tmp().canonicalize().unwrap();
            let path = match label {
                "claude-project" => root.join(".mcp.json"),
                "claude-user" => home.join(".claude.json"),
                "cursor-project" => root.join(".cursor/mcp.json"),
                "cursor-user" => home.join(".cursor/mcp.json"),
                "continue-project" => root.join(".continue/mcpServers/mastermind.yaml"),
                "continue-user" => home.join(".continue/mcpServers/mastermind.yaml"),
                "codex-user" => home.join(".codex/config.toml"),
                _ => unreachable!(),
            };
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            if label.starts_with("continue") {
                let shape = crate::setup::continue_entry(&canonical);
                fs::write(&path, serde_norway::to_string(&shape).unwrap()).unwrap();
            } else if label == "codex-user" {
                fs::write(
                    &path,
                    "[mcp_servers.mmcg]\ncommand = \"/trusted/mmcg\"\nargs = [\"serve\"]\n",
                )
                .unwrap();
            } else {
                let entry = if label == "claude-user" {
                    serde_json::json!({
                        "type": "stdio",
                        "command": "/trusted/mmcg",
                        "args": ["serve"],
                        "env": {},
                    })
                } else {
                    canonical.clone()
                };
                fs::write(
                    &path,
                    serde_json::to_vec(&serde_json::json!({
                        "mcpServers": {"mmcg": entry}
                    }))
                    .unwrap(),
                )
                .unwrap();
            }
            let check = check_mcp_config_at(&root, Some(&home), &canonical);
            assert_eq!(check.status, Status::Ok, "{label}: {}", check.message);
            assert!(check.message.contains(&format!("{label}=canonical")));
            fs::remove_dir_all(root).ok();
            fs::remove_dir_all(home).ok();
        }
    }

    #[test]
    fn mcp_entry_match_accepts_only_entries_setup_writes() {
        let canonical = serde_json::json!({
            "command": "/trusted/mmcg",
            "args": ["serve"],
        });
        let with = |extra: serde_json::Value| {
            let mut entry = canonical.clone();
            for (key, value) in extra.as_object().unwrap() {
                entry[key] = value.clone();
            }
            entry
        };
        for accepted in [
            with(serde_json::json!({"type": "stdio", "env": {}})),
            with(serde_json::json!({"env": {"MMCG_PROFILE_CLIENT": "claude"}})),
            with(serde_json::json!({"type": "stdio", "env": {"MMCG_PROFILE_CLIENT": "claude"}})),
        ] {
            assert!(
                crate::setup::registration_matches(&accepted, &canonical, "claude"),
                "{accepted}"
            );
        }
        for rejected in [
            with(serde_json::json!({"env": {"MMCG_PROFILE_CLIENT": "cursor"}})),
            with(serde_json::json!({"env": {"MMCG_PROFILE_CLIENT": "my-client"}})),
            with(serde_json::json!({"env": {"TOKEN": "changed"}})),
            with(serde_json::json!({"env": {"MMCG_PROFILE_CLIENT": "claude", "PATH": "/x"}})),
            with(serde_json::json!({"env": {"MMCG_PROFILE_CLIENT": "a b"}})),
            with(serde_json::json!({"env": {"MMCG_PROFILE_CLIENT": 1}})),
            with(serde_json::json!({"env": "MMCG_PROFILE_CLIENT=claude"})),
            with(serde_json::json!({"type": "sse"})),
            with(serde_json::json!({"args": ["serve", "--index", "/x"]})),
        ] {
            assert!(
                !crate::setup::registration_matches(&rejected, &canonical, "claude"),
                "{rejected}"
            );
        }
    }

    #[test]
    fn check_mcp_config_accepts_the_profile_audience_in_every_shape() {
        let canonical = serde_json::json!({"command": "/trusted/mmcg", "args": ["serve"]});
        let entry_for = |client: &str| {
            serde_json::json!({
                "command": "/trusted/mmcg",
                "args": ["serve"],
                "env": {"MMCG_PROFILE_CLIENT": client},
            })
        };
        let json_body = |client: &str| {
            serde_json::to_string(&serde_json::json!({"mcpServers": {"mmcg": entry_for(client)}}))
                .unwrap()
        };
        for (label, under_home, relative, client, body) in [
            (
                "claude-project",
                false,
                ".mcp.json",
                "claude",
                json_body("claude"),
            ),
            (
                "claude-user",
                true,
                ".claude.json",
                "claude",
                json_body("claude"),
            ),
            (
                "cursor-project",
                false,
                ".cursor/mcp.json",
                "cursor",
                json_body("cursor"),
            ),
            (
                "cursor-user",
                true,
                ".cursor/mcp.json",
                "cursor",
                json_body("cursor"),
            ),
            (
                "continue-project",
                false,
                ".continue/mcpServers/mastermind.yaml",
                "continue",
                serde_norway::to_string(&crate::setup::continue_entry(&entry_for("continue")))
                    .unwrap(),
            ),
            (
                "continue-user",
                true,
                ".continue/mcpServers/mastermind.yaml",
                "continue",
                serde_norway::to_string(&crate::setup::continue_entry(&entry_for("continue")))
                    .unwrap(),
            ),
            (
                "codex-user",
                true,
                ".codex/config.toml",
                "codex",
                "[mcp_servers.mmcg]\ncommand = '/trusted/mmcg'\nargs = ['serve']\n[mcp_servers.mmcg.env]\nMMCG_PROFILE_CLIENT = 'codex'\n".into(),
            ),
        ] {
            let root = tmp().canonicalize().unwrap();
            let home = tmp().canonicalize().unwrap();
            let path = if under_home {
                home.join(relative)
            } else {
                root.join(relative)
            };
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, &body).unwrap();
            let check = check_mcp_config_at(&root, Some(&home), &canonical);
            assert_eq!(check.status, Status::Ok, "{label}: {}", check.message);
            assert!(
                check.message.contains(&format!("{label}=canonical")),
                "{label}: {}",
                check.message
            );

            let other = body.replace("MMCG_PROFILE_CLIENT", "TOKEN");
            fs::write(&path, other).unwrap();
            let check = check_mcp_config_at(&root, Some(&home), &canonical);
            assert_eq!(check.status, Status::Warn, "{label}: {}", check.message);
            assert!(
                check.message.contains(&format!("{label}=customized")),
                "{label}: {}",
                check.message
            );

            let mismatch = body.replace(
                &format!("MMCG_PROFILE_CLIENT\":\"{client}"),
                "MMCG_PROFILE_CLIENT\":\"other",
            )
            .replace(
                &format!("MMCG_PROFILE_CLIENT\": \"{client}"),
                "MMCG_PROFILE_CLIENT\": \"other",
            )
            .replace(
                &format!("MMCG_PROFILE_CLIENT = '{client}'"),
                "MMCG_PROFILE_CLIENT = 'other'",
            )
            .replace(
                &format!("MMCG_PROFILE_CLIENT: '{client}'"),
                "MMCG_PROFILE_CLIENT: 'other'",
            )
            .replace(
                &format!("MMCG_PROFILE_CLIENT: \"{client}\""),
                "MMCG_PROFILE_CLIENT: \"other\"",
            )
            .replace(
                &format!("MMCG_PROFILE_CLIENT: {client}"),
                "MMCG_PROFILE_CLIENT: other",
            );
            assert_ne!(
                mismatch,
                body,
                "{label}: the mismatch rewrite must change the saved body so this branch runs"
            );
            fs::write(&path, mismatch).unwrap();
            let check = check_mcp_config_at(&root, Some(&home), &canonical);
            assert_eq!(check.status, Status::Warn, "{label} mismatch: {}", check.message);
            assert!(
                check.message.contains(&format!("{label}=customized")),
                "{label} mismatch: {}",
                check.message
            );
            fs::remove_dir_all(root).ok();
            fs::remove_dir_all(home).ok();
        }
    }

    #[test]
    fn check_mcp_config_rejects_a_cursor_entry_with_a_claude_audience() {
        let canonical = serde_json::json!({"command": "/trusted/mmcg", "args": ["serve"]});
        let root = tmp().canonicalize().unwrap();
        let home = tmp().canonicalize().unwrap();
        let path = root.join(".cursor/mcp.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "mcpServers": {
                    "mmcg": {
                        "command": "/trusted/mmcg",
                        "args": ["serve"],
                        "env": {"MMCG_PROFILE_CLIENT": "claude"},
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let check = check_mcp_config_at(&root, Some(&home), &canonical);
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(
            check.message.contains("cursor-project=customized"),
            "{}",
            check.message
        );
        fs::remove_dir_all(root).ok();
        fs::remove_dir_all(home).ok();
    }

    #[test]
    fn parse_codex_mmcg_rejects_unknown_keys_as_customized() {
        let canonical = serde_json::json!({"command": "/trusted/mmcg", "args": ["serve"]});
        let accepted = parse_codex_mmcg(
            b"[mcp_servers.mmcg]\ncommand = '/trusted/mmcg'\nargs = ['serve']\n[mcp_servers.mmcg.env]\nMMCG_PROFILE_CLIENT = 'codex'\n",
        )
        .unwrap()
        .unwrap();
        assert!(crate::setup::registration_matches(
            &accepted, &canonical, "codex"
        ));

        for extra in [
            "cwd = '/tmp'\n",
            "env_vars = []\n",
            "startup_timeout_sec = 10\n",
        ] {
            let body =
                format!("[mcp_servers.mmcg]\ncommand = '/trusted/mmcg'\nargs = ['serve']\n{extra}");
            let parsed = parse_codex_mmcg(body.as_bytes()).unwrap().unwrap();
            assert!(
                !crate::setup::registration_matches(&parsed, &canonical, "codex"),
                "accepted unknown keys in {extra:?}: {parsed}"
            );

            let root = tmp().canonicalize().unwrap();
            let home = tmp().canonicalize().unwrap();
            let path = home.join(".codex/config.toml");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, body).unwrap();
            let check = check_mcp_config_at(&root, Some(&home), &canonical);
            assert_eq!(check.status, Status::Warn, "{extra}: {}", check.message);
            assert!(
                check.message.contains("codex-user=customized"),
                "{extra}: {}",
                check.message
            );
            fs::remove_dir_all(root).ok();
            fs::remove_dir_all(home).ok();
        }
    }

    #[test]
    fn check_mcp_config_never_executes_configured_command() {
        #[cfg(unix)]
        {
            let root = tmp().canonicalize().unwrap();
            let home = tmp().canonicalize().unwrap();
            let marker = root.join("executed");
            let sentinel = root.join("configured-command");
            crate::test_executable::write_executable(&sentinel, "#!/bin/sh\n: > \"$1\"\n");
            let command = sentinel.to_string_lossy().into_owned();
            let marker_arg = marker.to_string_lossy().into_owned();
            let configured = serde_json::json!({
                "command": command,
                "args": [marker_arg],
            });

            for path in [
                root.join(".mcp.json"),
                root.join(".cursor/mcp.json"),
                home.join(".claude.json"),
                home.join(".cursor/mcp.json"),
            ] {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(
                    path,
                    serde_json::to_vec(&serde_json::json!({
                        "mcpServers": {"mmcg": configured.clone()}
                    }))
                    .unwrap(),
                )
                .unwrap();
            }
            let continue_shape = crate::setup::continue_entry(&configured);
            for path in [
                root.join(".continue/mcpServers/mastermind.yaml"),
                home.join(".continue/mcpServers/mastermind.yaml"),
            ] {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, serde_norway::to_string(&continue_shape).unwrap()).unwrap();
            }
            let codex = home.join(".codex/config.toml");
            fs::create_dir_all(codex.parent().unwrap()).unwrap();
            fs::write(
                codex,
                format!("[mcp_servers.mmcg]\ncommand = {command:?}\nargs = [{marker_arg:?}]\n"),
            )
            .unwrap();

            let canonical = serde_json::json!({"command": "/trusted/mmcg", "args": ["serve"]});
            let check = check_mcp_config_at(&root, Some(&home), &canonical);
            assert_eq!(check.status, Status::Warn);
            for label in [
                "claude-project=customized",
                "claude-user=customized",
                "cursor-project=customized",
                "cursor-user=customized",
                "continue-project=customized",
                "continue-user=customized",
                "codex-user=customized",
            ] {
                assert!(check.message.contains(label));
            }
            assert!(!marker.exists());
            fs::remove_dir_all(root).ok();
            fs::remove_dir_all(home).ok();
        }
    }

    #[test]
    fn check_mcp_config_rejects_symlinked_continue_and_codex_parents() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let root = tmp().canonicalize().unwrap();
            let home = tmp().canonicalize().unwrap();
            let continue_real = root.join("continue-real/mcpServers");
            let codex_real = home.join("codex-real");
            fs::create_dir_all(&continue_real).unwrap();
            fs::create_dir_all(&codex_real).unwrap();
            fs::write(
                continue_real.join("mastermind.yaml"),
                serde_norway::to_string(&crate::setup::continue_entry(
                    &serde_json::json!({"command": "/trusted/mmcg", "args": ["serve"]}),
                ))
                .unwrap(),
            )
            .unwrap();
            fs::write(
                codex_real.join("config.toml"),
                "[mcp_servers.mmcg]\ncommand = '/trusted/mmcg'\nargs = ['serve']\n",
            )
            .unwrap();
            symlink(root.join("continue-real"), root.join(".continue")).unwrap();
            symlink(&codex_real, home.join(".codex")).unwrap();

            let canonical = serde_json::json!({"command": "/trusted/mmcg", "args": ["serve"]});
            let check = check_mcp_config_at(&root, Some(&home), &canonical);
            assert_eq!(check.status, Status::Warn);
            assert!(check.message.contains("continue-project=unsafe_path"));
            assert!(check.message.contains("codex-user=unsafe_path"));
            fs::remove_dir_all(root).ok();
            fs::remove_dir_all(home).ok();
        }
    }

    #[test]
    fn check_mcp_config_accepts_valid_codex_toml_variants() {
        let canonical = serde_json::json!({"command": "/trusted/mmcg", "args": ["serve"]});
        let variants = [
            "# before\n[mcp_servers.mmcg]\ncommand = '/trusted/mmcg'\nargs = [\n  'serve', # inline\n]\n[unrelated]\nenabled = true\n",
            "[unrelated]\nvalue = 1\n\n[mcp_servers.mmcg] # table comment\ncommand = \"/trusted/mmcg\"\nargs = [\"serve\"]\n",
        ];
        for body in variants {
            let root = tmp().canonicalize().unwrap();
            let home = tmp().canonicalize().unwrap();
            let codex = home.join(".codex/config.toml");
            fs::create_dir_all(codex.parent().unwrap()).unwrap();
            fs::write(codex, body).unwrap();
            let check = check_mcp_config_at(&root, Some(&home), &canonical);
            assert_eq!(check.status, Status::Ok, "{}", check.message);
            assert!(check.message.contains("codex-user=canonical"));
            fs::remove_dir_all(root).ok();
            fs::remove_dir_all(home).ok();
        }
    }

    #[test]
    fn check_mcp_config_rejects_disabled_or_wrong_typed_codex_server() {
        let canonical = serde_json::json!({"command": "/trusted/mmcg", "args": ["serve"]});
        for (enabled, expected) in [
            ("false", "codex-user=disabled"),
            ("\"false\"", "codex-user=malformed"),
        ] {
            let root = tmp().canonicalize().unwrap();
            let home = tmp().canonicalize().unwrap();
            let codex = home.join(".codex/config.toml");
            fs::create_dir_all(codex.parent().unwrap()).unwrap();
            fs::write(
                codex,
                format!(
                    "[mcp_servers.mmcg]\ncommand = '/trusted/mmcg'\nargs = ['serve']\nenabled = {enabled}\n"
                ),
            )
            .unwrap();
            let check = check_mcp_config_at(&root, Some(&home), &canonical);
            assert_eq!(check.status, Status::Warn, "{}", check.message);
            assert!(check.message.contains(expected), "{}", check.message);
            fs::remove_dir_all(root).ok();
            fs::remove_dir_all(home).ok();
        }
    }

    #[test]
    fn check_mcp_config_rejects_duplicate_or_wrong_typed_codex_toml() {
        let canonical = serde_json::json!({"command": "/trusted/mmcg", "args": ["serve"]});
        let invalid = [
            "[mcp_servers.mmcg]\ncommand = '/trusted/mmcg'\ncommand = '/other'\nargs = ['serve']\n",
            "[mcp_servers.mmcg]\ncommand = 42\nargs = ['serve']\n",
            "[mcp_servers.mmcg]\ncommand = '/trusted/mmcg'\nargs = ['serve', 42]\n",
        ];
        for body in invalid {
            let root = tmp().canonicalize().unwrap();
            let home = tmp().canonicalize().unwrap();
            let codex = home.join(".codex/config.toml");
            fs::create_dir_all(codex.parent().unwrap()).unwrap();
            fs::write(codex, body).unwrap();
            let check = check_mcp_config_at(&root, Some(&home), &canonical);
            assert_eq!(check.status, Status::Warn);
            assert!(check.message.contains("codex-user=malformed"));
            fs::remove_dir_all(root).ok();
            fs::remove_dir_all(home).ok();
        }
    }

    #[test]
    fn check_mcp_config_does_not_render_secret_values() {
        let root = tmp().canonicalize().unwrap();
        let home = tmp().canonicalize().unwrap();
        let secret = "doctor-secret-value";
        fs::write(
            root.join(".mcp.json"),
            serde_json::to_vec(&serde_json::json!({
                "mcpServers": {
                    "mmcg": {
                        "command": "/custom/mmcg",
                        "args": ["serve"],
                        "env": {"TOKEN": secret}
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let canonical = serde_json::json!({"command": "/trusted/mmcg", "args": ["serve"]});
        let check = check_mcp_config_at(&root, Some(&home), &canonical);
        let rendered = format!("{} {}", check.message, check.hint.unwrap_or_default());
        assert!(!rendered.contains(secret));
        assert!(rendered.contains("claude-project=customized"));
        fs::remove_dir_all(root).ok();
        fs::remove_dir_all(home).ok();
    }

    #[test]
    fn report_renders_human_text_with_summary() {
        let root = PathBuf::from("/tmp/test");
        let report = Report::from_checks(
            &root,
            vec![Check {
                name: "binary",
                status: Status::Ok,
                message: "v0.14.0".into(),
                hint: None,
            }],
        );
        let txt = report.render_text();
        assert!(txt.contains("mastermind doctor"));
        assert!(txt.contains("v0.14.0"));
        assert!(txt.contains("1 ok, 0 warn, 0 fail"));
        assert!(!report.has_failures());
    }

    #[test]
    fn hook_checks_keep_optional_absence_distinct_from_unavailable_state() {
        let none = crate::permission_lint::hooks::HookCounts::default();
        let absent = hook_readiness_check(
            "codex",
            Ok(serde_json::json!({"configured":false,"platform":"unix"})),
            &none,
        );
        assert_eq!(absent.status, Status::Ok);
        assert!(absent.hint.is_none());
        assert!(!absent.message.contains("other"), "{}", absent.message);
        // Hooks Mastermind did not install are named, not hidden behind
        // "not configured".
        let foreign = hook_readiness_check(
            "claude",
            Ok(serde_json::json!({"configured":false,"platform":"unix"})),
            &crate::permission_lint::hooks::HookCounts {
                total: 1,
                mastermind: 0,
            },
        );
        assert!(
            foreign
                .message
                .contains("1 other hook is configured, see client hooks"),
            "{}",
            foreign.message
        );
        let unknown = hook_readiness_check(
            "codex",
            Err("hook journal format version 2 is newer; upgrade mmcg".into()),
            &none,
        );
        assert_eq!(unknown.status, Status::Warn);
        assert!(
            unknown.message.contains("upgrade mmcg"),
            "{}",
            unknown.message
        );
        let incomplete = hook_readiness_check(
            "claude",
            Ok(
                serde_json::json!({"configured":true,"warnings":["capture_incomplete"],
                "capture":{"status":"incomplete"},
                "native_registration":{"status":"current","local_hooks_disabled":true},
                "activation":{"status":"session_start_observed"},
                "refiner":{"status":"not_configured"},"mining":{"status":"not_configured"}}),
            ),
            &none,
        );
        assert_eq!(incomplete.status, Status::Warn);
        assert!(incomplete.message.contains("current (disabled)"));
        assert!(incomplete.message.contains("refiner=not_configured"));
        assert!(incomplete.message.contains("miner=not_configured"));
    }

    #[test]
    fn report_text_and_explain_escape_terminal_controls() {
        let report = Report::from_checks(
            Path::new("/tmp/project\u{202e}"),
            vec![Check {
                name: "index database",
                status: Status::Warn,
                message: "bad\u{1b}message".into(),
                hint: Some("first\nsecond".into()),
            }],
        );

        for text in [
            report.render_text(),
            report.render_explain(
                Path::new("/tmp/mmcg\u{7}"),
                Path::new("/tmp/index\u{2066}.db"),
            ),
        ] {
            assert!(text.contains("\\u{202e}"));
            assert!(text.contains("bad\\u{1b}message"));
            assert!(text.contains("first\\u{a}second"));
            assert!(text.chars().all(
                |character| character == '\n' || !crate::terminal::unsafe_character(character)
            ));
        }
    }

    #[test]
    fn report_explain_points_mcp_fixes_at_init() {
        let root = PathBuf::from("/tmp/test");
        let report = Report::from_checks(
            &root,
            vec![Check {
                name: "MCP config",
                status: Status::Warn,
                message: "missing".into(),
                hint: None,
            }],
        );
        let text = report.render_explain(Path::new("/tmp/mmcg"), Path::new("/tmp/mmcg.db"));
        assert!(text.contains("No MCP config  run `mastermind init`"));
        assert!(!text.contains("--write-mcp"));
    }

    #[test]
    fn doctor_consumes_shared_workflow_analyzer_diagnostics() {
        let report = crate::workflow_audit::WorkflowAuditReport {
            schema_version: 1,
            root: "/tmp/workflow".into(),
            layout: "installed".into(),
            client: Some("claude".into()),
            profile: Some("core".into()),
            limits: crate::workflow_audit::WorkflowAuditLimits::default(),
            complete: true,
            nodes: Vec::new(),
            edges: Vec::new(),
            diagnostics: vec![crate::workflow_audit::WorkflowDiagnostic {
                code: "mmcg_server_scope_missing".into(),
                severity: "error".into(),
                message: "missing scope".into(),
                component_id: Some("mastermind-broken".into()),
                path: Some("agents/mastermind-broken.md".into()),
                evidence_relation: Some("agent_scopes_server".into()),
            }],
            context_estimates: Vec::new(),
        };

        let mcp = check_workflow_mcp_contract(std::slice::from_ref(&report));
        let runtime = check_workflow_runtime_contract(std::slice::from_ref(&report));
        assert_eq!(mcp.status, Status::Fail);
        assert!(mcp.message.contains("mmcg_server_scope_missing"));
        assert_eq!(runtime.status, Status::Ok);
    }

    #[test]
    fn doctor_reports_an_official_source_copy_as_info_not_a_failure() {
        let report = crate::workflow_audit::WorkflowAuditReport {
            schema_version: 1,
            root: "/tmp/workflow".into(),
            layout: "source".into(),
            client: None,
            profile: None,
            limits: crate::workflow_audit::WorkflowAuditLimits::default(),
            complete: true,
            nodes: Vec::new(),
            edges: Vec::new(),
            diagnostics: vec![crate::workflow_audit::WorkflowDiagnostic {
                code: "official_bundled_agent_copy".into(),
                severity: "info".into(),
                message: "agents/subagents/mastermind-feedback-collector.md is an unchanged copy of the official bundled agent shipped in this binary".into(),
                component_id: Some("mastermind-feedback-collector".into()),
                path: Some("agents/subagents/mastermind-feedback-collector.md".into()),
                evidence_relation: None,
            }],
            context_estimates: Vec::new(),
        };
        let runtime = check_workflow_runtime_contract(std::slice::from_ref(&report));
        assert_eq!(runtime.status, Status::Ok);
        assert!(
            runtime.message.contains("official_bundled_agent_copy"),
            "{}",
            runtime.message
        );
    }

    #[test]
    fn doctor_always_shows_the_official_copy_info_line() {
        let report = crate::workflow_audit::WorkflowAuditReport {
            schema_version: 1,
            root: "/tmp/workflow".into(),
            layout: "source".into(),
            client: None,
            profile: None,
            limits: crate::workflow_audit::WorkflowAuditLimits::default(),
            complete: true,
            nodes: Vec::new(),
            edges: Vec::new(),
            diagnostics: vec![
                crate::workflow_audit::WorkflowDiagnostic {
                    code: "readonly_bash_capability".into(),
                    severity: "warning".into(),
                    message: "read-only role grants broad Bash capability".into(),
                    component_id: Some("consumer-shell".into()),
                    path: Some("agents/subagents/consumer-shell.md".into()),
                    evidence_relation: Some("role_grants_capability".into()),
                },
                crate::workflow_audit::WorkflowDiagnostic {
                    code: "official_bundled_agent_copy".into(),
                    severity: "info".into(),
                    message: "agents/subagents/mastermind-feedback-collector.md is an unchanged copy of the official bundled agent shipped in this binary".into(),
                    component_id: Some("mastermind-feedback-collector".into()),
                    path: Some("agents/subagents/mastermind-feedback-collector.md".into()),
                    evidence_relation: None,
                },
            ],
            context_estimates: Vec::new(),
        };
        let runtime = check_workflow_runtime_contract(std::slice::from_ref(&report));
        assert_eq!(runtime.status, Status::Warn);
        assert!(
            runtime.message.contains("readonly_bash_capability"),
            "{}",
            runtime.message
        );
        assert!(
            runtime.message.contains("official_bundled_agent_copy"),
            "the official copy info line must still be shown: {}",
            runtime.message
        );
    }
}
