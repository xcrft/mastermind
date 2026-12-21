//! CLI entry point for mastermind (the `mmcg` codegraph binary).
//!
//! Common subcommands:
//!   mastermind init           — scaffold a project, build the index, draft CONTEXT.md
//!   mastermind setup claude   — register the codegraph with Claude Code (MCP)
//!   mastermind index [PATH]   — build or refresh the index
//!   mastermind enrich         — add validated semantic or declarative evidence
//!   mastermind temporal       — compare architecture at a Git baseline
//!   mastermind ui --since REF — open the local diff-first Lens UI
//!   mastermind review export  — write an autonomous PR evidence package
//!   mastermind serve          — run as MCP stdio server
//!   mastermind doctor         — health-check the setup
//!   mastermind query <kind>   — one-shot query from the CLI (handy for debugging)

mod commands;

use clap::{Parser, Subcommand, ValueEnum};
use mmcg::store::Store;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::ExitCode;

static BUILD_VERSION_MARKER: &str = concat!("MMCG_BUILD_VERSION=[", env!("CARGO_PKG_VERSION"), "]");

fn read_concept_review_json<T: serde::de::DeserializeOwned>(
    path: &std::path::Path,
) -> Result<T, Box<dyn std::error::Error>> {
    use std::io::Read;
    if !std::fs::symlink_metadata(path)?.file_type().is_file() {
        return Err("concept_review_input_not_regular".into());
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A path replaced with a FIFO must not block before descriptor checks.
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err("concept_review_input_not_regular".into());
    }
    let mut bytes = Vec::new();
    file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > 1024 * 1024 {
        return Err("concept_review_input_limit".into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(Copy, Clone, Debug, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum MapFormat {
    Text,
    Json,
    Mermaid,
    Sarif,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum ImpactFormat {
    Text,
    Json,
    Sarif,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum BriefFormat {
    Text,
    Json,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum ConceptFormat {
    Text,
    Json,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum RepoMapPayload {
    Bundle,
    MapOnly,
    InstructionsOnly,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum RepoMapRanking {
    Lexical,
    Graph,
}

#[derive(Copy, Clone, Debug, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum BriefRoleArg {
    Planner,
    Executor,
    Auditor,
}

impl From<BriefRoleArg> for mmcg::queries::BriefRole {
    fn from(value: BriefRoleArg) -> Self {
        match value {
            BriefRoleArg::Planner => Self::Planner,
            BriefRoleArg::Executor => Self::Executor,
            BriefRoleArg::Auditor => Self::Auditor,
        }
    }
}

#[derive(Copy, Clone, Debug, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum TemporalFormat {
    Text,
    Json,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum PolicyFormat {
    Text,
    Json,
    Sarif,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum FactAdapterFormat {
    Sarif,
    Coverage,
    Junit,
    Otel,
}

impl From<FactAdapterFormat> for mmcg::fact_adapter::AdapterFormat {
    fn from(value: FactAdapterFormat) -> Self {
        match value {
            FactAdapterFormat::Sarif => Self::Sarif,
            FactAdapterFormat::Coverage => Self::Coverage,
            FactAdapterFormat::Junit => Self::Junit,
            FactAdapterFormat::Otel => Self::Otel,
        }
    }
}

/// Which parts of a Mastermind setup `uninstall` should remove.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
#[clap(rename_all = "kebab-case")]
pub enum UninstallScope {
    /// This project only: stop each client's capture, mining and profile delivery, then remove `.mastermind/` and the project `.mcp.json` mmcg entry.
    Project,
    /// Global only: de-register mmcg from Claude Code user scope via `claude mcp remove` (leaves `.mastermind/` alone).
    Global,
    /// Both project and global.
    All,
}

#[derive(Parser)]
#[command(
    name = "mastermind",
    version,
    about = "Mastermind — codegraph-backed workflow CLI for AI coding agents (Python, TS/JS, Rust, C#, Go, Java, PHP, C/C++).",
    long_about = "Mastermind indexes code and documentation, connects AI clients over MCP, and runs evidence-backed workflow gates.\n\n\
Start inside your repository:\n  \
mastermind init                     configure this project and selected clients\n  \
mastermind status                   inspect indexes, client setup and mining\n  \
mastermind miner status             inspect the saved project's bounded miners\n  \
mastermind doctor                   diagnose setup and index problems\n\n\
Install via npm for bundled workflows: npm install -g @xcraftmind/mastermind\n\
The npm wrapper also provides update, install, list and short help.\n\n\
Use --help on any command for its options. Local indexing does not call a model.\n\
Task mining uses the current agent. Separate mining, refinement and scaffold drafting use a selected provider."
)]
struct Cli {
    /// Path to the SQLite index file. Root-scoped commands default to
    /// <root>/.mastermind/mmcg.db; commands without a root default relative to cwd.
    #[arg(
        long = mmcg::store::INDEX_PATH_OPTION,
        env = mmcg::store::INDEX_PATH_ENV,
        global = true
    )]
    index: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
#[command(defer = true)]
enum Cmd {
    /// Build or refresh the index. Incremental by default — skips files whose
    /// mtime matches the stored index. Use --force to re-parse everything.
    Index(IndexArgs),
    /// Add a validated evidence overlay without replacing the Tree-sitter graph.
    Enrich(EnrichArgs),
    /// Adapt, sign, and verify revision-bound declarative fact manifests.
    #[command(subcommand)]
    Facts(FactCmd),
    /// Lock and inspect a bounded local graph across multiple repositories.
    #[command(subcommand)]
    Team(TeamCmd),
    /// Audit Mastermind agent, skill, model, tool, and writer wiring.
    #[command(subcommand)]
    Workflow(WorkflowCmd),
    /// Build a compact deterministic architecture briefing from the codegraph.
    Map(MapArgs),
    /// Build a bounded question-specific navigation shortlist from indexed definitions.
    RepoMap(RepoMapArgs),

    /// Select task/agent effort; optionally launch a native client with the override.
    EffortRoute(Box<commands::effort::Options>),
    /// Analyze changes through calls and syntactic references, component crossings, and candidate tests.
    Impact(ImpactArgs),
    /// Build one bounded revision-bound context packet for an agent role.
    Brief(BriefArgs),
    /// Retrieve bounded local symbol candidates by plain concept terms.
    Concept(ConceptArgs),
    /// Prepare source evidence and apply a caller's operation relevance review.
    #[command(subcommand)]
    ConceptReview(ConceptReviewCmd),
    /// Compare bounded architecture snapshots between a Git baseline and the indexed worktree.
    Temporal(TemporalArgs),
    /// Evaluate repository-owned architecture rules over bounded change evidence.
    #[command(subcommand)]
    Policy(PolicyCmd),
    /// Build portable review evidence from the same bounded Lens snapshot.
    #[command(subcommand)]
    Review(ReviewCmd),
    /// Serve Mastermind Lens: a local, read-only, diff-first change review UI.
    Ui(UiArgs),
    /// Run as an MCP stdio server. Reads JSON-RPC from stdin, writes to stdout.
    Serve {
        /// Root for the default index and source reads from an external index.
        #[arg(long, value_parser = absolute_path)]
        root: Option<PathBuf>,
    },
    /// Watch a directory and re-index files as they change. Long-running.
    Watch(WatchArgs),
    /// Show workflow status: index freshness, installed subagents/skills,
    /// active tasks and their phase, and the recommended next step.
    Status(StatusArgs),
    /// Search durable project decisions/ADRs, reports, audits, lessons, and context.
    /// Results are observed retrieval evidence; Markdown remains authoritative.
    History(HistoryArgs),
    /// Build a grounded evidence packet for "why" questions without inventing
    /// rationale that is absent from durable project history.
    Why(WhyArgs),
    /// Print only the next recommended action and the ready-to-paste Claude
    /// prompt for the highest-priority pending task.
    Next(NextArgs),
    /// Print a full resume packet for the highest-priority pending task (or a
    /// named task): current phase, state, goal excerpt, file list, and a
    /// ready-to-paste Claude prompt. Use this when re-opening a session.
    Resume(ResumeArgs),
    /// Configure a project, its client integrations, indexes and bounded mining.
    Init(commands::onboard::Options),
    /// Remove a Mastermind setup. By default (`--scope project`) stops each
    /// client's hooks, capture, mining and profile access, then deletes
    /// `.mastermind/` (index, tasks, run-state) and de-registers the `mmcg`
    /// entry from the project `.mcp.json`. `--scope global` de-registers mmcg
    /// from Claude Code user scope via `claude mcp remove`; `--scope all` does
    /// both. Never touches CONTEXT.md / CLAUDE.md. Safe by default: prints the
    /// plan and exits unless `--force` is passed.
    Uninstall(UninstallArgs),
    /// Dry-run-first MCP configuration for supported clients.
    #[command(subcommand)]
    Setup(SetupCmd),
    /// Run explicitly declared verification commands and record bound results.
    #[command(subcommand)]
    Verification(VerificationCmd),
    /// Review project engrams in `.mastermind/tasks/_lessons.md`. A person
    /// accepts a lesson, or `accept --auto` does behind the gate. No MCP tool
    /// can accept or confirm one.
    #[command(subcommand)]
    Engram(EngramCmd),
    /// Internal native invocation mediation.
    #[command(subcommand, hide = true)]
    Invocation(InvocationCmd),
    /// Inspect current evidence for structured acceptance criteria.
    #[command(subcommand)]
    Acceptance(AcceptanceCmd),
    /// Prepare and record explicit semantic review of a held task revision.
    #[command(subcommand)]
    ReviewTask(TaskReviewCmd),
    /// Pre-execution gate: mechanical checks on a spec file before handing
    /// off to the executor. Verifies mandatory sections non-empty, claimed
    /// symbols exist in the index, claimed files exist on disk, pre-edit
    /// snapshot caller counts match live index, blast radius isn't surprising.
    /// Exit code 0 if no errors (warnings OK).
    VerifySpec(VerifySpecArgs),
    /// Post-execution gate: mechanical audit comparing spec contract against
    /// the actual repo state. Diffs `<git-ref>` (typically `main` or
    /// merge-base) against the working tree — uncommitted and untracked work
    /// counts, since the audit runs before the commit step: claimed files vs
    /// what actually differs, pre-edit snapshot vs live `mmcg_callers` counts,
    /// snapshot symbols still exist. Exit code 0 unless verdict is `broken`.
    AuditSpec(AuditSpecArgs),
    /// Verify or sign sealed schema-v3 audit envelopes.
    #[command(subcommand)]
    Audit(AuditCmd),
    /// Health-check the environment for adoption — index existence,
    /// freshness, gitignore, CLAUDE.md workflow markers, MCP config,
    /// `mastermind serve` handshake. Exit code 0 if no checks fail.
    Doctor(DoctorArgs),
    /// Two-phase orchestrator that wraps the mastermind workflow in mechanical
    /// gates. Canonical tasks resume from their task-local `state.json`.
    ///
    ///   Pre-flight  — `verify-spec` + risk report + state write + hand-off.
    ///   Post-flight — `audit-spec` vs the recorded baseline ref; on Held,
    ///                 emits release notes to stdout + `.mastermind/releases/`.
    ///
    /// Defaults to hand-off semantics — print "now invoke the executor and
    /// re-run". Pass `--exec` for a recorded native Claude invocation between phases.
    RunTask(RunTaskArgs),
    /// One-shot query — handy for CLI debugging without going through MCP.
    Query(QueryArgs),
    /// Self-contained demo: builds a temp repo, indexes it, runs mmcg queries,
    /// and prints the mechanical auditor verdict. Zero setup — no Claude API key needed.
    Demo(DemoArgs),
    /// Print a guided walkthrough of the Mastermind workflow: index → demo → setup → spec → run → track.
    Tour,
    /// Generate a PR comment in GitHub Flavored Markdown from a bundle JSON
    /// produced by `audit-spec --bundle`. Writes to stdout — pipe or redirect
    /// to a file and post via `gh pr comment --body-file <file>`.
    PrComment(PrCommentArgs),
    /// Render an integrity-valid envelope without repository or signer trust.
    /// The output is explicitly marked untrusted and is forbidden in publication.
    PrCommentUntrusted { bundle: PathBuf },
    /// CI gate: index, verify selected specs, audit executor evidence, and
    /// optionally write bundles. Exit 0 if all pass.
    Ci(CiArgs),
    /// Scaffold a new task spec under `.mastermind/tasks/`. Picks the next
    /// available NNN sequence number automatically.
    NewSpec(NewSpecArgs),
    /// Subcommands for inspecting project context quality.
    #[command(subcommand)]
    Context(ContextCmd),
    /// Mine user-global signal from a repository's history (e.g. an author's
    /// code-shape style). Output lives under `~/.mastermind/`, not the project.
    #[command(subcommand)]
    Miner(MinerCmd),
}

// Build each argument group in a separate frame so the full command tree
// also fits the default Windows stack in unoptimized builds.
#[derive(clap::Args)]
struct IndexArgs {
    /// Project root to index. Defaults to cwd.
    #[arg(default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
    /// Re-parse every file regardless of mtime. Use after schema changes or to recover from a stale index.
    #[arg(long)]
    force: bool,
}

#[derive(clap::Args)]
struct EnrichArgs {
    /// SCIP protobuf index produced by a language-specific SCIP indexer.
    #[arg(
        long,
        value_name = "PATH",
        required_unless_present = "facts",
        conflicts_with = "facts"
    )]
    scip: Option<PathBuf>,
    /// Strict mastermind-facts/v1 manifest produced by a declarative extension.
    #[arg(
        long,
        value_name = "PATH",
        required_unless_present = "scip",
        conflicts_with = "scip"
    )]
    facts: Option<PathBuf>,
    /// Detached mastermind fact-manifest signature.
    #[arg(long, value_name = "PATH", requires = "facts", conflicts_with = "scip")]
    signature: Option<PathBuf>,
    /// Ed25519 public key used to authenticate the fact manifest.
    #[arg(long, value_name = "PATH", requires = "facts", conflicts_with = "scip")]
    public_key: Option<PathBuf>,
    /// Reject unsigned fact manifests.
    #[arg(long, requires = "facts", conflicts_with = "scip")]
    require_signature: bool,
    /// Trusted Ed25519 key ID. Repeatable for rotation windows.
    #[arg(long = "trusted-key-id", requires = "facts", conflicts_with = "scip")]
    trusted_key_ids: Vec<String>,
    /// Revoked Ed25519 key ID. Revocation wins over trust.
    #[arg(long = "revoked-key-id", requires = "facts", conflicts_with = "scip")]
    revoked_key_ids: Vec<String>,
}

#[derive(clap::Args)]
struct MapArgs {
    /// Repository-relative file or directory scope. Defaults to the index root.
    #[arg(default_value = ".")]
    path: String,
    #[arg(long, value_enum, default_value = "text")]
    format: MapFormat,
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u8).range(1..=6))]
    depth: u8,
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=100))]
    top: u32,
    /// Exclude non-production path segments and conventional test filenames.
    #[arg(long)]
    production_only: bool,
    /// Skip the scan of the source tree for files that changed since the last
    /// index, and print `freshness check skipped` on stderr. Only the time of
    /// that scan is saved, so the gain is largest for query and repo-map.
    /// Only for a caller that indexes after every change, such as a mirror
    /// that indexes after each fetch. On an index that is behind the files the
    /// answer is old and comes with no warning.
    #[arg(long)]
    skip_freshness_check: bool,
}

#[derive(clap::Args)]
struct RepoMapArgs {
    question: String,
    /// Source projection digest already validated by the caller; metadata is not source evidence.
    #[arg(long)]
    source_sha256: String,
    #[arg(long, default_value_t = 1600, value_parser = clap::value_parser!(u32).range(512..=16384))]
    budget_bytes: u32,
    /// Select the map, navigation advice, or their combined header.
    #[arg(long, value_enum, default_value_t = RepoMapPayload::Bundle)]
    payload: RepoMapPayload,
    /// Graph ranking is experimental; lexical ranking remains the default.
    #[arg(long, value_enum, default_value_t = RepoMapRanking::Lexical)]
    ranking: RepoMapRanking,
    /// Skip the scan of the source tree for files that changed since the last
    /// index, and print `freshness check skipped` on stderr. Only the time of
    /// that scan is saved, so the gain is largest for query and repo-map.
    /// Only for a caller that indexes after every change, such as a mirror
    /// that indexes after each fetch. On an index that is behind the files the
    /// answer is old and comes with no warning.
    #[arg(long)]
    skip_freshness_check: bool,
}

#[derive(clap::Args)]
struct ImpactArgs {
    #[arg(long)]
    since: String,
    #[arg(long, value_enum, default_value_t = ImpactFormat::Text)]
    format: ImpactFormat,
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..=5))]
    depth: u32,
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=500))]
    top: u32,
    #[arg(long, default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
    /// Skip the scan of the source tree for files that changed since the last
    /// index, and print `freshness check skipped` on stderr. Only the time of
    /// that scan is saved, so the gain is largest for query and repo-map.
    /// Only for a caller that indexes after every change, such as a mirror
    /// that indexes after each fetch.
    /// impact still exits 1 with `index_stale` when any indexable file was
    /// changed, added or deleted after indexing. It finds them with Git from
    /// the commit the index recorded, so that check is not skipped.
    #[arg(long)]
    skip_freshness_check: bool,
}

#[derive(clap::Args)]
struct BriefArgs {
    #[arg(long, value_enum)]
    role: BriefRoleArg,
    #[arg(long)]
    since: String,
    #[arg(long, default_value_t = 2_000, value_parser = clap::value_parser!(u32).range(256..=8_000))]
    budget_tokens: u32,
    #[arg(long, value_enum, default_value_t = BriefFormat::Text)]
    format: BriefFormat,
    #[arg(long, default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
}

#[derive(clap::Args)]
struct ConceptArgs {
    query: String,
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=50))]
    top: u32,
    /// Include Rust functions carrying an exact test attribute.
    #[arg(long)]
    include_tests: bool,
    #[arg(long, value_enum, default_value_t = ConceptFormat::Text)]
    format: ConceptFormat,
}

#[derive(clap::Subcommand)]
enum ConceptReviewCmd {
    /// Collect lexical candidates and operation bodies for source review.
    Prepare(ConceptReviewPrepareArgs),
    /// Validate a complete assessment against the current source packet.
    Finish(ConceptReviewFinishArgs),
}

#[derive(clap::Args)]
struct ConceptReviewPrepareArgs {
    query: String,
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=50))]
    top: u32,
    #[arg(long)]
    include_tests: bool,
    /// Extra recall vocabulary; the original query still defines relevance.
    #[arg(long = "hint")]
    hints: Vec<String>,
    /// JSON operation and exact-query constraint ledger authored before retrieval.
    #[arg(long)]
    request_contract: Option<PathBuf>,
}

#[derive(clap::Args)]
struct ConceptReviewFinishArgs {
    #[arg(long)]
    packet: PathBuf,
    #[arg(long)]
    assessment: PathBuf,
}

#[derive(clap::Args)]
struct TemporalArgs {
    #[arg(long)]
    since: String,
    #[arg(long, value_enum, default_value_t = TemporalFormat::Text)]
    format: TemporalFormat,
    #[arg(long, default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
    #[arg(long, default_value = ".")]
    path: String,
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u8).range(1..=5))]
    depth: u8,
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=100))]
    top: u32,
    #[arg(long)]
    production_only: bool,
    /// Override the repository CODEOWNERS file used for ownership drift.
    #[arg(long, value_name = "PATH")]
    codeowners: Option<PathBuf>,
}

#[derive(clap::Args)]
struct WatchArgs {
    /// Project root to watch. Defaults to cwd.
    #[arg(default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
}

#[derive(clap::Args)]
struct StatusArgs {
    /// Project root. Defaults to cwd.
    #[arg(default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
    /// Print observed component state as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(clap::Args)]
struct HistoryArgs {
    /// FTS5 MATCH query.
    query: String,
    /// Limit results to one artifact kind.
    #[arg(long, value_parser = ["context", "lesson", "task_spec", "executor_report", "audit", "release_notes", "architecture_decision"])]
    kind: Option<String>,
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=50))]
    top: u32,
    /// Live-check one root-bound portable document graph and return it beside FTS history.
    #[arg(long, value_name = "PATH")]
    document_graph: Option<PathBuf>,
}

#[derive(clap::Args)]
struct WhyArgs {
    query: String,
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u32).range(1..=50))]
    top: u32,
}

#[derive(clap::Args)]
struct NextArgs {
    /// Project root. Defaults to cwd.
    #[arg(default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
}

#[derive(clap::Args)]
struct ResumeArgs {
    /// Project root. Defaults to cwd.
    #[arg(default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
    /// Task folder name to resume (e.g. `042-payment-routing`). If omitted,
    /// picks the highest-priority pending task automatically.
    #[arg(long)]
    task: Option<String>,
}

#[derive(clap::Args)]
struct UninstallArgs {
    /// Project root. Defaults to cwd. (Ignored for `--scope global`.)
    #[arg(default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
    /// What to remove: `project` (.mastermind/ + project .mcp.json),
    /// `global` (de-register from Claude Code user scope via `claude mcp remove`), or `all`.
    #[arg(long, value_enum, default_value = "project")]
    scope: UninstallScope,
    /// Actually delete. Without this, prints what would be removed and exits.
    #[arg(long)]
    force: bool,
}

#[derive(clap::Args)]
struct VerifySpecArgs {
    /// Path to a `.mastermind/tasks/<NNN>-<name>/spec.md` file.
    spec: PathBuf,
    /// Project root the spec's file paths are relative to. Defaults to cwd.
    #[arg(long, default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
    #[arg(long)]
    json: bool,
    /// Fail if no index is present, instead of skipping the live symbol checks.
    #[arg(long)]
    require_index: bool,
    /// Contract-driven mode: also require YAML frontmatter scoping the change
    /// (`touches`, `creates`, or `expected_docs`) and a `verify[].cmd`. Implies --require-index.
    #[arg(long)]
    strict: bool,
}

#[derive(clap::Args)]
struct AuditSpecArgs {
    /// Path to the spec.
    spec: PathBuf,
    /// Git ref to compare against (e.g. `main`, `HEAD~3`).
    #[arg(long)]
    since: String,
    /// Project root. Defaults to cwd.
    #[arg(long, default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
    #[arg(long)]
    json: bool,
    /// Path to a structured executor report (bare YAML or markdown with
    /// `<!-- mastermind:report-begin -->` sentinel; legacy executor
    /// sentinels remain accepted). When provided,
    /// integration-claim verification and vacuous-test detection run on
    /// top of the standard Phase A checks.
    #[arg(long)]
    executor_report: Option<PathBuf>,
    /// Write a portable audit bundle JSON to this path. Contains verdict,
    /// changed_files, discrepancies, snapshot_drift, executor_report_path.
    #[arg(long)]
    bundle: Option<PathBuf>,
}

#[derive(clap::Args)]
struct DoctorArgs {
    /// Project root. Defaults to cwd.
    #[arg(default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
    /// Output JSON instead of human-readable text.
    #[arg(long)]
    json: bool,
    /// Show full context: binary path, index path, MCP config candidates,
    /// Claude config path, and hints for every check (not just failing ones).
    #[arg(long)]
    explain: bool,
    /// List all reviewable permission and hook findings with a project-specific ID.
    #[arg(long, group = "settings", conflicts_with = "explain")]
    review_settings: bool,
    /// Mark these warnings as reviewed if the current settings still match the ID.
    #[arg(
        long,
        group = "settings",
        conflicts_with = "explain",
        value_name = "ID"
    )]
    accept_settings: Option<String>,
    /// Restore the original warnings for this project.
    #[arg(long, group = "settings", conflicts_with = "explain")]
    forget_settings_review: bool,
}

#[derive(clap::Args)]
struct DemoArgs {
    /// Which demo scenario to run.
    /// Available: hallucinated-symbol, scope-creep, stale-find-block, vacuous-test, signature-drift
    #[arg(default_value = "hallucinated-symbol")]
    scenario: String,
}

#[derive(clap::Args)]
struct PrCommentArgs {
    /// Path to the sealed schema-v3 bundle JSON.
    bundle: PathBuf,
    #[arg(long, default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
    #[arg(long)]
    expected_repository: String,
    #[arg(long)]
    expected_baseline: String,
    #[arg(long)]
    expected_head: String,
}

#[derive(clap::Args)]
struct CiArgs {
    /// Git ref to diff against (required for audit phase).
    #[arg(long, default_value = "origin/main")]
    since: String,
    /// Project root. Defaults to cwd.
    #[arg(long, default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
    /// Write audit bundle JSONs to this directory (one per spec).
    #[arg(long)]
    bundle_dir: Option<PathBuf>,
    /// Audit only task folders with changed task artifacts between `since`
    /// and HEAD. Intended for pull-request CI.
    #[arg(long)]
    changed_only: bool,
    /// Fail when a selected task has no canonical executor-report.md.
    /// Bundle publication implies this requirement even when omitted.
    #[arg(long)]
    require_executor_report: bool,
}

#[derive(clap::Args)]
struct NewSpecArgs {
    /// Short description of the task. Used as the spec title and folder slug.
    description: String,
    /// Workflow contract: `verified` (compact goal/scope/acceptance/tests)
    /// or `strict` (adds risk, evidence, rollback, and critic review).
    /// Legacy `lite` and `standard` templates remain accepted.
    #[arg(long, default_value = "verified")]
    mode: String,
    /// Project root. Defaults to cwd.
    #[arg(long, default_value = ".")]
    root: std::path::PathBuf,
}

#[derive(clap::Args)]
struct UiArgs {
    /// Git ref used as the change-impact baseline.
    #[arg(long)]
    since: String,
    /// Project root. Defaults to cwd.
    #[arg(long, default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
    /// Repository-relative map scope. Defaults to the repository root.
    #[arg(long, default_value = ".")]
    path: String,
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..=5))]
    depth: u8,
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=100))]
    top: u32,
    /// Exclude conventional tests, fixtures, examples, generated, and vendor paths from the architecture map.
    #[arg(long)]
    production_only: bool,
    /// Import a SARIF 2.1 report as read-only Lens evidence. Repeatable.
    #[arg(long = "sarif", value_name = "PATH")]
    sarif: Vec<PathBuf>,
    /// Import an LCOV tracefile or Cobertura XML report. Repeatable.
    #[arg(long = "coverage", value_name = "PATH")]
    coverage: Vec<PathBuf>,
    /// Import a JUnit XML test report. Only explicit testcase file paths are correlated. Repeatable.
    #[arg(long = "junit", value_name = "PATH")]
    junit: Vec<PathBuf>,
    /// Import an OpenTelemetry OTLP JSON trace export. Repeatable.
    #[arg(long = "otel", value_name = "PATH")]
    otel: Vec<PathBuf>,
    /// Override the repository CODEOWNERS file used by Lens.
    #[arg(long, value_name = "PATH")]
    codeowners: Option<PathBuf>,
    /// Do not correlate exact changed-file mentions from indexed specs, ADRs, audits, and lessons.
    #[arg(long)]
    no_project_knowledge: bool,
    /// Live-check one root-bound portable document graph and show its unverified relation queue.
    #[arg(long, value_name = "PATH")]
    document_graph: Option<PathBuf>,
    /// Bound read-only Git churn and contributor evidence. Zero disables it.
    #[arg(long, default_value_t = 200, value_parser = clap::value_parser!(u16).range(0..=1000))]
    git_commits: u16,
    /// Enable personal context for an existing root/client read grant.
    #[arg(long)]
    profile_client: Option<String>,
    /// Agent duty for the private context preview.
    #[arg(long, value_enum, default_value_t = BriefRoleArg::Auditor)]
    role: BriefRoleArg,
    #[arg(long)]
    workflow: Option<String>,
    /// Repository-relative paths used to select personal context. Repeatable.
    #[arg(long = "context-path")]
    context_paths: Vec<String>,
    /// Search terms for project/documentation context.
    #[arg(long)]
    query: Option<String>,
    #[arg(long, default_value_t = 8_000, value_parser = clap::value_parser!(u32).range(1_024..=16_000))]
    budget_tokens: u32,
    /// Loopback port. Zero asks the OS for an available ephemeral port.
    #[arg(long, default_value_t = 0)]
    port: u16,
}

#[derive(clap::Args)]
struct RunTaskArgs {
    /// Path to the spec file (typically under `.mastermind/tasks/`).
    spec: PathBuf,
    /// Project root the spec's file paths resolve against. Defaults to cwd.
    #[arg(long, default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
    /// Restart pre-flight, preserving the task's original baseline and iteration count.
    #[arg(long)]
    reset: bool,
    /// Run only pre-flight; retries preserve the original baseline and iteration count.
    #[arg(long)]
    pre_only: bool,
    /// Run only post-flight (errors if no state file).
    #[arg(long)]
    post_only: bool,
    /// Run Claude with bound context and permission policy in a new preflight iteration.
    #[arg(long, conflicts_with = "post_only")]
    exec: bool,
    /// Mediate supported native tool requests against the approved file and check scope.
    #[arg(long, requires = "exec", conflicts_with_all = ["pre_only", "post_only"])]
    guarded_exec: bool,
    /// Retry fresh failed checks inside the approved scope and finite iteration budget.
    #[arg(long, requires = "exec", conflicts_with_all = ["pre_only", "post_only", "force_iteration"])]
    auto_repair: bool,
    /// Review a held task once and complete if resolved. Without --exec, resume its existing audit.
    #[arg(long, conflicts_with_all = ["pre_only", "post_only"])]
    auto_review: bool,
    /// Allow one concrete negative-criterion repair followed by a fresh review.
    #[arg(long, requires_all = ["exec", "auto_review"], conflicts_with_all = ["pre_only", "post_only", "force_iteration"])]
    auto_follow_up: bool,
    /// Reviewer wall-clock limit, independent of the executor (1–7200 seconds). Defaults to the
    /// project's `init --review-timeout`, else 600.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=7200))]
    review_timeout: Option<u64>,
    /// Reviewer native turn budget, independent of the executor (1–100). Defaults to the
    /// project's `init --review-max-turns`, else 30.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=100))]
    review_max_turns: Option<u32>,
    /// Wall-clock limit for the native invocation, in seconds (1–7200). Defaults to the
    /// project's `init --exec-timeout`, else 1800.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=7200))]
    exec_timeout: Option<u64>,
    /// Native agent turn budget (1–100). Defaults to the project's `init --exec-max-turns`,
    /// else 40.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=100))]
    exec_max_turns: Option<u32>,
    /// Override the automatically selected project profile audience for this invocation.
    #[arg(long, requires = "exec")]
    profile_client: Option<String>,
    /// Skip the "index must exist and be non-empty" pre-check. Use for
    /// docs-only / spec-only specs that don't touch indexed source.
    /// Default = hard-fail when no index, because mmcg gates are only as
    /// strong as the codegraph they reason from.
    #[arg(long)]
    allow_no_index: bool,
    /// Contract-driven mode: fold strict spec checks into pre-flight
    /// (scoped touches/creates, a runnable verify command).
    #[arg(long)]
    strict: bool,
    /// Maximum number of pre-flight iterations on the same spec before
    /// the dispatcher refuses to continue. Default 3. Set to 0 to disable
    /// (not recommended). The counter survives `--reset` so the budget
    /// can't be trivially bypassed.
    #[arg(long, default_value_t = 3)]
    max_iterations: u32,
    /// Bypass the iteration-budget check for this one invocation. Still
    /// appends a `kind: iteration_budget_exhausted` lesson so the override
    /// is visible to future planners.
    #[arg(long)]
    force_iteration: bool,
}

#[derive(Subcommand)]
enum WorkflowCmd {
    /// Build a deterministic read-only graph of the owned workflow layout.
    Audit {
        /// Source repository or installed client workflow root.
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        /// Output the versioned schema-v1 report as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum FactCmd {
    /// Convert one bounded third-party report into mastermind-facts/v1.
    Adapt {
        #[arg(long, value_enum)]
        format: FactAdapterFormat,
        #[arg(long, value_name = "PATH")]
        input: PathBuf,
        #[arg(long, value_name = "PATH")]
        output: PathBuf,
        #[arg(long)]
        producer: String,
        #[arg(long)]
        producer_version: String,
        #[arg(long)]
        dataset: String,
        /// Full commit OID the producer analysed; it must equal the indexed HEAD.
        #[arg(long, value_name = "OID")]
        report_revision: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
    },
    /// Generate a local Ed25519 producer keypair without exposing the seed.
    Keygen {
        #[arg(long)]
        private_key: PathBuf,
        #[arg(long)]
        public_key: PathBuf,
    },
    /// Write a domain-separated Ed25519 detached fact-manifest signature.
    Sign {
        manifest: PathBuf,
        #[arg(long)]
        private_key: PathBuf,
        #[arg(long)]
        signature: PathBuf,
    },
    /// Verify a fact manifest against an explicit local trust policy.
    Verify {
        manifest: PathBuf,
        #[arg(long)]
        signature: PathBuf,
        #[arg(long)]
        public_key: PathBuf,
        #[arg(long = "trusted-key-id", required = true)]
        trusted_key_ids: Vec<String>,
        #[arg(long = "revoked-key-id")]
        revoked_key_ids: Vec<String>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum TeamCmd {
    /// Resolve repository roots/indexes and pin identity, revision, and DB+WAL digest.
    Lock {
        manifest: PathBuf,
        #[arg(long, value_name = "PATH")]
        output: PathBuf,
    },
    /// Read a locked team manifest and emit its local, read-only graph.
    Map { manifest: PathBuf },
}

#[derive(Subcommand)]
enum PolicyCmd {
    /// Check architecture policy against a baseline and exit non-zero on violations or incomplete evidence.
    Check {
        /// Git ref used as the diff and cycle-comparison baseline.
        #[arg(long)]
        since: String,
        /// Project root. Defaults to cwd.
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        /// Repository-owned v1 policy file.
        #[arg(long, default_value = mmcg::policy::DEFAULT_CONFIG_PATH)]
        config: PathBuf,
        #[arg(long, value_enum, default_value_t = PolicyFormat::Text)]
        format: PolicyFormat,
        /// Override the repository CODEOWNERS file.
        #[arg(long, value_name = "PATH")]
        codeowners: Option<PathBuf>,
        /// Directory containing canonical strict task evidence.
        #[arg(long, default_value = ".mastermind/tasks", value_name = "PATH")]
        workflow_evidence: PathBuf,
        /// Static caller depth used for blast-radius and boundary evidence.
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u32).range(1..=5))]
        depth: u32,
        /// Maximum returned impacted symbols. Incomplete evidence fails closed.
        #[arg(long, default_value_t = 500, value_parser = clap::value_parser!(u32).range(1..=500))]
        top: u32,
    },
}

#[derive(Subcommand)]
enum ReviewCmd {
    /// Export one autonomous HTML/SARIF/Markdown package plus its revision manifest and CI workflow.
    Export {
        /// Git ref used as the change-impact baseline.
        #[arg(long)]
        since: String,
        /// New output directory. Export refuses to overwrite an existing path.
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
        /// Project root. Defaults to cwd.
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        /// Repository-relative map scope. Defaults to the repository root.
        #[arg(long, default_value = ".")]
        path: String,
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..=5))]
        depth: u8,
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=100))]
        top: u32,
        /// Exclude conventional tests, fixtures, examples, generated, and vendor paths from the architecture map.
        #[arg(long)]
        production_only: bool,
        /// Import a SARIF 2.1 report as read-only evidence. Repeatable.
        #[arg(long = "sarif", value_name = "PATH")]
        sarif: Vec<PathBuf>,
        /// Import an LCOV tracefile or Cobertura XML report. Repeatable.
        #[arg(long = "coverage", value_name = "PATH")]
        coverage: Vec<PathBuf>,
        /// Import a JUnit XML test report. Repeatable.
        #[arg(long = "junit", value_name = "PATH")]
        junit: Vec<PathBuf>,
        /// Import an OpenTelemetry OTLP JSON trace export. Repeatable.
        #[arg(long = "otel", value_name = "PATH")]
        otel: Vec<PathBuf>,
        /// Override the repository CODEOWNERS file used by Lens.
        #[arg(long, value_name = "PATH")]
        codeowners: Option<PathBuf>,
        /// Do not correlate exact changed-file mentions from indexed specs, ADRs, audits, and lessons.
        #[arg(long)]
        no_project_knowledge: bool,
        /// Bound read-only Git churn and contributor evidence. Zero disables it.
        #[arg(long, default_value_t = 200, value_parser = clap::value_parser!(u16).range(0..=1000))]
        git_commits: u16,
        /// Optional strict v1 producer manifest binding repository-relative evidence digests to the same head OID.
        #[arg(long, value_name = "PATH")]
        evidence_attestation: Option<PathBuf>,
        /// Live-check one root-bound portable document graph and bind it into the package.
        #[arg(long, value_name = "PATH")]
        document_graph: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum InvocationCmd {
    Guard {
        #[arg(long)]
        manifest: PathBuf,
    },
}

#[derive(Subcommand)]
enum VerificationCmd {
    /// Execute one observed check from a spec with a completed preflight.
    Run {
        spec: PathBuf,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        #[arg(long)]
        id: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum EngramCmd {
    /// Make a candidate `active` once its lesson is written, and bind it to
    /// its current text, anchors and triggers. Hashed anchors must still match
    /// the code. Asks on a terminal.
    Accept {
        id: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        /// Name written as `Accepted by`. Defaults to `git config user.name`.
        #[arg(long)]
        by: Option<String>,
        /// Accept with no person: only if the deterministic gate passes and
        /// `--verdict` holds an `accept` verdict from the lesson reviewer for
        /// this exact lesson. Writes `Accepted by: auto-review <gate>`.
        #[arg(long, requires = "verdict", conflicts_with = "by")]
        auto: bool,
        /// The reviewer verdict file for `--auto`.
        #[arg(long, requires = "auto")]
        verdict: Option<PathBuf>,
    },
    /// Print the review packet the lesson reviewer judges for `--auto`: the
    /// fenced lesson, its anchors, the review hash its verdict must quote and
    /// gate checks that already fail.
    ReviewPacket {
        id: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
    },
    /// Hash a line range or symbol in the current files and add it to the
    /// entry's `Anchors`: `src/a.rs#L10-L24`, `src/a.rs#L10` or
    /// `src/a.rs#symbol_name`. The hash goes into the file and is not
    /// printed. `.git`, `.env*` and key files are refused.
    Anchor {
        id: String,
        target: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
    },
    /// Write a candidate's `Reusable lesson`, replacing a pending one. Text
    /// written here keeps the candidate's local provenance for `accept
    /// --auto`. One line, at most 600 characters.
    Lesson {
        id: String,
        text: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
    },
    /// Retire a candidate as `resolved` when review finds nothing to keep.
    Reject {
        id: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
    },
    /// Record that an active lesson still holds: `Strength` goes up by one and
    /// `Last verified` becomes today. Hashed anchors must still match.
    Confirm {
        id: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
    },
}

#[derive(Subcommand)]
enum AcceptanceCmd {
    /// Check every criterion's declared observed checks without executing them.
    Status {
        spec: PathBuf,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum TaskReviewCmd {
    /// Read current review feedback and the next role/action; never writes or invokes a model.
    FollowUp {
        spec: PathBuf,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        /// The portable follow-up packet is always JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run one bounded native reviewer against a mechanically held task revision.
    Run {
        spec: PathBuf,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        /// Wall-clock limit in seconds (1–7200). Defaults to the project's
        /// `init --review-timeout`, else 600.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=7200))]
        timeout: Option<u64>,
        /// Native turn budget (1–100). Defaults to the project's `init --review-max-turns`, else 30.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=100))]
        max_turns: Option<u32>,
        #[arg(long)]
        json: bool,
    },
    /// Produce an evidence manifest and an unknown draft; never calls a model.
    Prepare {
        spec: PathBuf,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        /// The portable request is always JSON.
        #[arg(long)]
        json: bool,
    },
    /// Store a completed draft against exactly the prepared evidence revision.
    Submit {
        spec: PathBuf,
        /// Repository-contained JSON with the completed draft (use .mastermind/).
        #[arg(long)]
        report: PathBuf,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Inspect the active review without executing a model or verification.
    Status {
        spec: PathBuf,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum ContextCmd {
    /// Preview code, project, documents, person and work in one read-only packet.
    Preview {
        #[arg(long, value_enum)]
        role: BriefRoleArg,
        #[arg(long)]
        since: String,
        #[arg(long = "path")]
        paths: Vec<String>,
        #[arg(long)]
        workflow: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long, default_value_t = 8_000, value_parser = clap::value_parser!(u32).range(1_024..=16_000))]
        budget_tokens: u32,
        /// Opt in to the personal profile through this existing audience grant.
        #[arg(long)]
        profile_client: Option<String>,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
    },

    /// Audit project memory: CONTEXT placeholders and decision schema,
    /// completed-task history reviews, and lesson lifecycle quality.
    Doctor {
        /// Project root. Defaults to cwd.
        #[arg(default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        /// Output JSON instead of human-readable text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum AuditCmd {
    /// Verify content integrity and one or more independent trust anchors.
    Verify {
        bundle: PathBuf,
        #[arg(long, value_parser = absolute_path)]
        root: Option<PathBuf>,
        #[arg(long)]
        expected_repository: Option<String>,
        #[arg(long)]
        expected_baseline: Option<String>,
        #[arg(long)]
        expected_head: Option<String>,
        #[arg(long, requires = "public_key")]
        signature: Option<PathBuf>,
        #[arg(long, requires = "signature")]
        public_key: Option<PathBuf>,
        #[arg(long)]
        require_signature: bool,
        #[arg(long = "trusted-key-id")]
        trusted_key_ids: Vec<String>,
        #[arg(long = "revoked-key-id")]
        revoked_key_ids: Vec<String>,
        #[arg(long, conflicts_with_all = ["expected_repository", "expected_baseline", "expected_head", "root", "signature", "public_key", "require_signature", "trusted_key_ids", "revoked_key_ids"])]
        integrity_only: bool,
        #[arg(long)]
        json: bool,
    },
    /// Write a domain-separated Ed25519 detached signature.
    Sign {
        bundle: PathBuf,
        #[arg(long)]
        private_key: PathBuf,
        #[arg(long)]
        signature: PathBuf,
    },
    #[command(hide = true)]
    PrepareOutput {
        #[arg(long, value_parser = absolute_path)]
        root: PathBuf,
        #[arg(long)]
        path: PathBuf,
    },
}

#[derive(Subcommand)]
#[command(defer = true)]
enum MinerCmd {
    /// Start a fresh bounded run using the settings saved by init.
    Start {
        #[arg(default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        #[arg(long, value_parser = ["claude", "codex"])]
        client: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Stop the selected project's managed miners without deleting evidence.
    Stop {
        #[arg(default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        #[arg(long, value_parser = ["claude", "codex"])]
        client: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect miners selected by init without starting them.
    Status {
        #[arg(default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        #[arg(long, value_parser = ["claude", "codex"])]
        client: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Capture native client interactions and review semantic habit hypotheses.
    #[command(subcommand)]
    Hooks(HookCmd),
    /// Collect possible persona signals into a private review inbox.
    Collect {
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
        /// Explicit local Claude Code or Codex histories; repeat for up to 16 files.
        #[arg(long, required = true)]
        transcript: Vec<PathBuf>,
        /// Preview observations without writing the store or profile.
        #[arg(long)]
        dry_run: bool,
    },
    /// Reread one page of previously collected sources for this project.
    Sync {
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
        /// Page position from sync; omit to start each new complete pass.
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 16, value_parser = clap::value_parser!(u16).range(1..=16))]
        limit: u16,
        /// Preview changes without writing the store or profile.
        #[arg(long)]
        dry_run: bool,
    },
    /// Inspect metadata from successful collections, without reading transcripts.
    #[command(subcommand)]
    Sources(SourceCmd),
    /// Inspect or dismiss collected observations, separate from the profile.
    #[command(subcommand)]
    Candidates(CandidateCmd),
    /// Mine an author's style ("write like me") from their git history into
    /// `~/.mastermind/style.md`: advisory corpus observations plus commit
    /// conventions. Deterministic by default. Each run enriches a user-global
    /// cross-repo store; manual and interpreted sections survive normal re-mines.
    Profile {
        /// Repository to mine. Defaults to cwd.
        #[arg(default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        /// Author to profile — substring of name or email. Defaults to
        /// `git config user.name` (matches all the person's emails).
        #[arg(long)]
        author: Option<String>,
        /// Replace the profile from scratch: drop every repository contribution
        /// and preserved manual/interpreted sections, then mine this repository.
        /// Without it, mining enriches safely.
        #[arg(long)]
        force: bool,
        /// Compatibility path for a deep LLM analysis via `claude -p`. Sends bounded sampled
        /// added lines + commit messages and saves the reply as a separate candidate file
        /// for human review; it does not change `style.md` or MCP output.
        /// Prefer the `mastermind-style-deep` skill when qualitative accuracy matters.
        #[arg(long)]
        deep: bool,
    },
    /// Record preferences the author stated to coding agents, quoted verbatim
    /// from Claude Code or supported Codex transcripts, into the same profile.
    #[command(subcommand)]
    Feedback(FeedbackCmd),
    /// Build and review evidence-backed descriptions of working habits.
    #[command(subcommand)]
    Habit(HabitCmd),
    /// Grant or revoke a configured MCP client's access to the global profile.
    #[command(subcommand)]
    Access(ProfileAccessCmd),
}

#[derive(Subcommand)]
#[command(defer = true)]
enum HookCmd {
    #[command(hide = true)]
    FinishTask {
        #[arg(long)]
        episode: String,
    },
    /// Evaluate labeled source spans and paired task outcomes offline. No model or publication.
    EvaluateLocal {
        #[arg(long)]
        input: PathBuf,
    },
    /// Archive inactive source payloads, preserving citations and review bindings.
    Archive {
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
        #[arg(long, default_value_t=32, value_parser=clap::value_parser!(u16).range(1..=64))]
        limit: u16,
    },
    /// Extract explicit-statement candidates locally. No model or publication.
    MineLocal {
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
        #[arg(long, default_value_t=4, value_parser=clap::value_parser!(u16).range(1..=16))]
        limit: u16,
        #[arg(long)]
        after: Option<String>,
    },
    /// Manage one explicitly configured, bounded background mining worker.
    Worker {
        #[command(subcommand)]
        cmd: HookWorkerCmd,
    },
    /// Preview or install project-local hooks. Collection is local and opt-in.
    Setup(HookSetupArgs),
    /// Native JSON hook on stdin; stdout is only the native hook response.
    Receive {
        #[arg(long, value_parser=["claude","codex"])]
        client: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
    },
    /// Inspect the immutable prompt and result of a hook refiner attempt.
    Intake {
        id: String,
    },
    /// Evaluate one synthetic refiner input through the production protocol. No admission.
    EvaluateRefiner {
        input: PathBuf,
        #[arg(
            long,
            required_unless_present = "provider",
            conflicts_with = "provider"
        )]
        processor: Option<PathBuf>,
        #[arg(long, value_parser=["native","claude","codex"], conflicts_with="args")]
        provider: Option<String>,
        #[arg(long = "processor-arg", allow_hyphen_values = true)]
        args: Vec<String>,
        #[arg(long, default_value_t=8, value_parser=clap::value_parser!(u64).range(1..=20))]
        timeout: u64,
    },
    /// Bind one admitted intake to an exact task. Does not approve or execute it.
    BindTask {
        intake: String,
        #[arg(long)]
        spec: PathBuf,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
        #[arg(long)]
        expected_binding: Option<String>,
    },
    Status {
        #[arg(long, value_parser=["claude","codex"])]
        client: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
    },
    /// Start a fresh generation after a capture failure; old receipts become stale.
    Recover {
        #[arg(long, value_parser=["claude","codex"])]
        client: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
    },
    Episodes {
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
        #[arg(long, default_value_t=20, value_parser=clap::value_parser!(u16).range(1..=100))]
        limit: u16,
        #[arg(long)]
        after: Option<String>,
    },
    Show {
        episode: String,
    },
    /// Explicitly send this reviewed episode to a selected semantic processor.
    Analyze(HookAnalyzeArgs),
    Draft {
        id: String,
    },
    /// Drain eligible capture episodes once per revision and selected processor.
    Mine(HookMineArgs),
    /// Propose an inspected draft as a candidate habit; review is still required.
    Propose {
        id: String,
        #[arg(long)]
        revision: String,
        /// Stable task/PR identity; reuse across sessions of the same task.
        #[arg(long)]
        episode: String,
        /// Confirm cited words belong to the person and are not quoted/automated.
        #[arg(long)]
        attest_human: bool,
        #[arg(long="habit", value_parser=clap::value_parser!(i64).range(1..))]
        habit: Option<i64>,
    },
    /// Remove raw episode text and linked drafts; prior profile audit records remain.
    Forget {
        episode: String,
        #[arg(long)]
        revision: String,
    },
}

#[derive(clap::Args)]
struct HookSetupArgs {
    #[arg(long, value_parser=["claude","codex"])]
    client: String,
    #[arg(long, default_value = ".", value_parser = absolute_path)]
    project_root: PathBuf,
    #[arg(long)]
    write: bool,
    #[arg(long)]
    remove: bool,
    /// Select an existing profile reader. Otherwise reuse the project's granted client.
    #[arg(long, conflicts_with = "disable_profile")]
    profile_client: Option<String>,
    /// Disable automatic profile delivery while retaining capture and profile read access.
    #[arg(long, conflicts_with = "remove")]
    disable_profile: bool,
    /// Refine each admitted prompt with an explicitly selected provider.
    #[arg(long, value_parser=["native","claude","codex"], conflicts_with_all=["refiner_processor", "disable_refiner", "remove"])]
    refiner_provider: Option<String>,
    /// Custom refiner executable. Receives JSON on stdin and returns strict JSON.
    #[arg(long, conflicts_with_all=["refiner_provider", "disable_refiner", "remove"])]
    refiner_processor: Option<PathBuf>,
    #[arg(
        long = "refiner-arg",
        requires = "refiner_processor",
        allow_hyphen_values = true
    )]
    refiner_args: Vec<String>,
    #[arg(long, default_value_t=8, value_parser=clap::value_parser!(u64).range(1..=20))]
    refiner_timeout: u64,
    /// Disable automatic refinement while retaining local mining capture.
    #[arg(long)]
    disable_refiner: bool,
}

#[derive(clap::Args)]
struct HookAnalyzeArgs {
    episode: String,
    #[arg(long)]
    revision: String,
    /// Absolute executable; stdin JSON request, stdout strict JSON response.
    #[arg(
        long,
        required_unless_present = "provider",
        conflicts_with = "provider"
    )]
    processor: Option<PathBuf>,
    /// Use the captured native client and model with its existing login.
    #[arg(long, value_parser=["native","claude","codex"], conflicts_with="args")]
    provider: Option<String>,
    #[arg(long = "processor-arg", allow_hyphen_values = true)]
    args: Vec<String>,
    #[arg(long, default_value_t=60, value_parser=clap::value_parser!(u64).range(1..=120))]
    timeout: u64,
}

#[derive(clap::Args)]
struct HookMineArgs {
    #[arg(long, default_value = ".", value_parser = absolute_path)]
    project_root: PathBuf,
    #[arg(
        long,
        required_unless_present = "provider",
        conflicts_with = "provider"
    )]
    processor: Option<PathBuf>,
    #[arg(long, value_parser=["native","claude","codex"], conflicts_with="args")]
    provider: Option<String>,
    #[arg(long = "processor-arg", allow_hyphen_values = true)]
    args: Vec<String>,
    #[arg(long, default_value_t=60, value_parser=clap::value_parser!(u64).range(1..=120))]
    timeout: u64,
    #[arg(long, default_value_t=4, value_parser=clap::value_parser!(u16).range(1..=16))]
    limit: u16,
    #[arg(long)]
    after: Option<String>,
    /// Keep processing new revisions in the foreground until Ctrl-C.
    #[arg(long, conflicts_with = "after")]
    follow: bool,
}

#[derive(Subcommand)]
enum HookWorkerCmd {
    Start {
        #[arg(long, value_parser=["claude","codex"])]
        client: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
        #[arg(long, conflicts_with = "provider")]
        processor: Option<PathBuf>,
        #[arg(long, value_parser=["native","claude","codex"], conflicts_with="args")]
        provider: Option<String>,
        #[arg(long = "processor-arg", allow_hyphen_values = true)]
        args: Vec<String>,
        #[arg(long, value_parser=clap::value_parser!(u64).range(1..=120))]
        timeout: Option<u64>,
        #[arg(long, value_parser=clap::value_parser!(u16).range(1..=16))]
        limit: Option<u16>,
        #[arg(long, value_parser=clap::value_parser!(u64).range(1..=10000))]
        max_calls: Option<u64>,
        #[arg(long, value_parser=clap::value_parser!(u64).range(1..=86400))]
        max_runtime: Option<u64>,
    },
    Status {
        #[arg(long, value_parser=["claude","codex"])]
        client: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
    },
    Stop {
        #[arg(long, value_parser=["claude","codex"])]
        client: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
    },
    #[command(hide = true)]
    Run {
        #[arg(long)]
        id: String,
        #[arg(long)]
        run_id: String,
    },
}

#[derive(Subcommand)]
enum SourceCmd {
    /// Exclude a registered source from future sync; keep its evidence and history.
    Exclude {
        source: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
    },
    /// Explicitly include a previously excluded source in future sync.
    Include {
        source: String,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
    },
    /// List stored source snapshots for this exact project root.
    List {
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
        #[arg(long)]
        after: Option<String>,
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u16).range(1..=100))]
        limit: u16,
    },
}

#[derive(Subcommand)]
enum CandidateCmd {
    /// Search retained inbox quotes locally; does not search claim definitions.
    Search {
        query: String,
        #[arg(long, value_parser = absolute_path)]
        project_root: Option<PathBuf>,
        /// Exact full source ID from sources list.
        #[arg(long)]
        source: Option<String>,
        #[arg(long, value_parser = ["pending", "dismissed", "all"], default_value = "pending")]
        status: String,
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u16).range(1..=100))]
        limit: u16,
        #[arg(long)]
        after: Option<String>,
    },
    /// Propose a preference from an exact inbox revision. Default scope is its project.
    ProposePreference {
        id: String,
        #[arg(long)]
        revision: String,
        #[arg(long)]
        statement: String,
        #[arg(long, value_parser = ["code", "process", "communication", "tooling", "review"])]
        category: String,
        #[arg(long)]
        scope: Option<String>,
    },
    /// Propose a habit from the exact inbox revision, without observing it.
    ProposeHabit {
        id: String,
        /// Explicit existing habit generation; its entire definition must match.
        #[arg(long = "habit", value_parser = clap::value_parser!(i64).range(1..))]
        habit_id: Option<i64>,
        #[arg(long)]
        revision: String,
        #[arg(long)]
        episode: String,
        #[arg(long)]
        when: String,
        #[arg(long)]
        behavior: String,
        #[arg(long)]
        outcome: String,
        #[arg(long, default_value = "")]
        exception: String,
        #[arg(long)]
        global: bool,
        #[arg(long, value_parser = ["planner", "executor", "auditor"])]
        role: Option<String>,
        #[arg(long)]
        workflow: Option<String>,
    },
    List {
        #[arg(long, value_parser = ["pending", "dismissed", "all"], default_value = "pending")]
        status: String,
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u16).range(1..=100))]
        limit: u16,
        #[arg(long)]
        after: Option<String>,
    },
    Show {
        id: String,
    },
    /// Dismiss the exact version shown during local review.
    Dismiss {
        id: String,
        #[arg(long)]
        revision: String,
    },
}

#[derive(Subcommand)]
enum ProfileAccessCmd {
    /// Expose the entire current profile to one client in one project root.
    Grant {
        #[arg(default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        #[arg(long)]
        client: String,
    },
    /// Stop exposing the profile to that client and project root.
    Revoke {
        #[arg(default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
        #[arg(long)]
        client: String,
    },
    /// List configured project/client grants.
    List,
}

#[derive(Subcommand)]
enum FeedbackCmd {
    /// Print the human-written turns of a session transcript as JSON.
    Scan {
        /// Claude Code or Codex transcript (`.jsonl`). Without it, use the
        /// newest Claude session of `--project`.
        #[arg(long)]
        transcript: Option<PathBuf>,
        /// Project whose newest Claude Code session to read.
        #[arg(long, default_value = ".")]
        project: PathBuf,
    },
    /// Record one preference; `--quote` must appear verbatim in a human turn.
    Add {
        #[arg(long)]
        transcript: PathBuf,
        #[arg(long)]
        quote: String,
        /// The preference as one imperative sentence.
        #[arg(long)]
        statement: String,
        /// code, process, communication, tooling or review.
        #[arg(long, default_value = "code")]
        category: String,
        /// `global`, or `language:`, `repo:`, `path:` or `project:` with a value.
        #[arg(long, default_value = "global")]
        scope: String,
    },
    /// Import Claude Code memory files of type `feedback` or `user`.
    ImportMemory {
        /// Directory of Claude Code projects. Defaults to `~/.claude/projects`.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// List recorded preferences with their keys and status.
    List,
    /// Inspect retained quotes and their origin before accepting a preference.
    Show { key: String },
    /// Accept the exact definition and evidence revision printed by feedback show.
    Accept {
        key: String,
        #[arg(long)]
        revision: String,
    },
    /// Mark a preference rejected; later repeats stay rejected.
    Reject { key: String },
    /// Withdraw one inbox source while retaining its quotes and receipt history.
    DismissSource {
        key: String,
        candidate: String,
        #[arg(long)]
        revision: String,
    },
    /// Revalidate preference and habit sources and refresh the published profile.
    Refresh,
}

#[derive(Subcommand)]
enum HabitCmd {
    /// Propose a conditional behavior with one exact quote from a human turn.
    Propose {
        /// Project root matching the transcript's verified cwd.
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
        #[arg(long)]
        transcript: PathBuf,
        #[arg(long)]
        quote: String,
        /// Stable task or PR ID; all sessions of that task must use the same ID.
        #[arg(long)]
        episode: String,
        #[arg(long)]
        when: String,
        #[arg(long)]
        behavior: String,
        #[arg(long)]
        outcome: String,
        #[arg(long, default_value = "")]
        exception: String,
        /// Request a cross-project scope; observation then needs two projects.
        #[arg(long)]
        global: bool,
        #[arg(long, value_parser = ["planner", "executor", "auditor"])]
        role: Option<String>,
        #[arg(long)]
        workflow: Option<String>,
    },
    /// Cite support, a limitation, or a counterexample from a human turn.
    Cite {
        id: i64,
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        project_root: PathBuf,
        #[arg(long)]
        transcript: PathBuf,
        #[arg(long)]
        quote: String,
        #[arg(long)]
        episode: String,
        #[arg(long, default_value = "supports", value_parser = ["supports", "contradicts", "limits"])]
        relation: String,
    },
    List,
    /// Recheck cited sources and regenerate the static style.md snapshot.
    Refresh,
    Show {
        id: i64,
    },
    /// Publish a reviewed habit as an advisory observation.
    Observe {
        id: i64,
        /// Exact definition/evidence revision printed by habit show.
        #[arg(long)]
        revision: String,
    },
    /// Dismiss an incorrectly attributed citation while keeping its audit trail.
    Dismiss {
        id: i64,
        evidence_id: i64,
    },
    Reject {
        id: i64,
    },
}

#[derive(clap::Args)]
struct QueryArgs {
    /// Skip the scan of the source tree for files that changed since the last
    /// index, and print `freshness check skipped` on stderr. Only the time of
    /// that scan is saved, so the gain is largest for query and repo-map.
    /// Only for a caller that indexes after every change, such as a mirror
    /// that indexes after each fetch. On an index that is behind the files the
    /// answer is old and comes with no warning.
    #[arg(long)]
    skip_freshness_check: bool,
    #[command(subcommand)]
    cmd: QueryCmd,
}

#[derive(Subcommand)]
#[command(defer = true)]
enum QueryCmd {
    /// Find symbols by exact name.
    Search {
        name: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        language: Option<String>,
        /// Disable collapsing of partial-class declarations into one hit.
        /// By default mmcg joins C# `partial class Foo` rows across files
        /// into a single result with a `locations` list.
        #[arg(long)]
        no_collapse_partials: bool,
    },
    /// List callers of a symbol (matches name OR type prefix).
    Callers {
        name: String,
        #[arg(long)]
        language: Option<String>,
        /// Edge kind filter — 'calls' (default), 'imports', 'inherits', or 'references'.
        #[arg(long, value_parser = ["calls", "imports", "inherits", "references"])]
        edge_kind: Option<String>,
    },
    /// List callees of one definition; ambiguous names return candidates to select.
    Callees {
        name: String,
        /// Exact relative file path from a returned candidate.
        #[arg(long)]
        file: Option<String>,
        /// Exact declaration start line from a candidate; requires --file.
        #[arg(long, requires = "file", value_parser = clap::value_parser!(u32).range(1..))]
        line: Option<u32>,
        #[arg(long)]
        language: Option<String>,
        /// Edge kind filter — 'calls' (default), 'imports', 'inherits', or 'references'.
        #[arg(long, value_parser = ["calls", "imports", "inherits", "references"])]
        edge_kind: Option<String>,
    },
    /// Transitive dependency candidates through calls and syntactic references.
    Impact {
        name: String,
        #[arg(long, default_value_t = 2)]
        depth: u32,
        #[arg(long)]
        language: Option<String>,
    },
    /// List indexed files.
    Files {
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long)]
        language: Option<String>,
    },
    /// List all symbols defined in a file, in source order.
    SymbolsInFile { file: String },
    /// Show the symbol tree of a file (classes own their methods, etc.).
    Outline { file: String },
    /// List indexed static imports declared by a file.
    Imports { file: String },
    /// Indexed snapshots with source mtimes in a recent window. `--since 2h` / `30m` / `1d`.
    Recent {
        #[arg(long)]
        since: String,
    },
    /// Symbols nothing references (dead-code candidates).
    Unreferenced {
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        language: Option<String>,
    },
    /// Symbols under `prefix` referenced from OUTSIDE `prefix`.
    ApiSurface {
        prefix: String,
        #[arg(long)]
        language: Option<String>,
    },
    /// Detect circular imports — strongly-connected components of size ≥ min_size
    /// in the file-level import graph. C/C++ includes resolve to indexed header
    /// paths; other languages use conservative leaf-name matching.
    DependencyCycles {
        #[arg(long)]
        language: Option<String>,
        /// Smallest SCC to report. Default 2 = any cycle. 3 hides trivial A↔B.
        #[arg(long, default_value_t = 2)]
        min_size: u32,
    },
    /// Rank symbols by in-degree (distinct callers). Pre-flight "where is the
    /// gravity" — most-referenced functions, classes, methods in a path prefix
    /// or the whole index.
    Centrality {
        #[arg(long)]
        prefix: Option<String>,
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        kind: Option<String>,
        /// How many results to return.
        #[arg(long, default_value_t = 20)]
        top: u32,
    },
    /// Symbol-level diff between a git ref and the current index.
    /// Returns added / removed / signature-changed symbols across the files
    /// in `git diff --name-only <ref>..HEAD`. Uses `git show <ref>:<path>`
    /// to fetch old blobs and re-parses them with the same extractor.
    SymbolsChangedSince {
        /// Git ref to diff against (tag, branch, commit, HEAD~3, etc.)
        git_ref: String,
        /// Project root — defaults to cwd. Symbol paths are relative to this.
        #[arg(long, default_value = ".", value_parser = absolute_path)]
        root: PathBuf,
    },
    /// Full-text search past task specs in `.mastermind/tasks/`.
    /// FTS5 MATCH syntax — bare words AND-joined, phrases in double quotes,
    /// OR / NOT supported. Returns paths, titles, and snippet excerpts.
    Tasks {
        /// FTS5 MATCH query.
        query: String,
        #[arg(long, default_value_t = 10)]
        top: u32,
    },
    /// Search all durable project-history artifacts, not only task specs.
    History {
        query: String,
        #[arg(long, value_parser = ["context", "lesson", "task_spec", "executor_report", "audit", "release_notes", "architecture_decision"])]
        kind: Option<String>,
        #[arg(long, default_value_t = 10)]
        top: u32,
        /// Live-check one root-bound portable document graph and return it beside FTS history.
        #[arg(long, value_name = "PATH")]
        document_graph: Option<PathBuf>,
    },
    /// Reviewed lessons tied to the given paths, symbols or triggers, with
    /// every hashed anchor checked against the current files.
    Engrams {
        /// Repository-relative path or directory the work touches. Repeatable.
        #[arg(long = "path", value_name = "PATH")]
        paths: Vec<String>,
        /// Indexed symbol name the work touches. Repeatable.
        #[arg(long = "symbol", value_name = "NAME")]
        symbols: Vec<String>,
        /// `check:<id>`, `error:<code>`, `command:<text>` or `tool:<name>`. Repeatable.
        #[arg(long = "trigger", value_name = "KIND:VALUE")]
        triggers: Vec<String>,
        #[arg(long, default_value = "all", value_parser = ["all", "project", "personal"])]
        scope: String,
        #[arg(long, default_value_t = mmcg::engram::DEFAULT_TOP, value_parser = clap::value_parser!(u32).range(1..=mmcg::engram::MAX_TOP as i64))]
        top: u32,
    },
    /// List files whose top-level imports reference the given name or path.
    ImportedBy {
        /// Name or fully-qualified path to look up
        query: String,
        /// How to match — by leaf binding name (default) or by fully-qualified path
        #[arg(long, default_value = "name", value_parser = ["name", "path"])]
        match_kind: String,
        #[arg(long)]
        language: Option<String>,
    },
    /// Debug a symbol query: raw definitions, name-based incoming counts and
    /// outgoing counts/precision only for a unique definition. Schema v2 uses
    /// null outgoing summaries for ambiguous or missing definitions.
    Explain {
        name: String,
        /// Filter definitions and incoming source symbols by indexed language.
        #[arg(long)]
        language: Option<String>,
    },
    /// Inspect compiler-resolved SCIP definitions and references. An empty
    /// result with fallback_active=true means the Tree-sitter-only mode is active.
    Semantic {
        symbol: String,
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=500))]
        top: u32,
    },
    /// Read normalized declarative facts. The response also exposes the exact
    /// repository identity, revision, API version, and supported capabilities
    /// that a producer must place in its manifest.
    Facts {
        #[arg(long, default_value = ".")]
        path: String,
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u32).range(1..=400))]
        top: u32,
    },
}

#[derive(Subcommand)]
enum SetupCmd {
    /// Configure Claude Code.
    Claude {
        #[command(flatten)]
        args: SetupArgs,
    },
    /// Configure Cursor.
    Cursor {
        #[command(flatten)]
        args: SetupArgs,
    },
    /// Configure Codex.
    Codex {
        #[command(flatten)]
        args: SetupArgs,
    },
    /// Configure Continue.
    Continue {
        #[command(flatten)]
        args: SetupArgs,
    },
    /// Configure an explicit generic MCP JSON file.
    Generic {
        #[command(flatten)]
        args: SetupArgs,
    },
}

#[derive(clap::Args, Debug)]
struct SetupArgs {
    /// Bind MCP personal context to this explicit client identity. A separate project read grant is required.
    #[arg(long)]
    profile_client: Option<String>,
    #[arg(long, value_enum, default_value_t = SetupScope::User)]
    scope: SetupScope,
    #[arg(long, default_value = ".", value_parser = absolute_path)]
    root: PathBuf,
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    write: bool,
    #[arg(long)]
    remove: bool,
    #[arg(long)]
    force: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
#[clap(rename_all = "kebab-case")]
enum SetupScope {
    Project,
    User,
}

impl std::fmt::Display for SetupScope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Project => "project",
            Self::User => "user",
        })
    }
}

impl From<SetupScope> for mmcg::setup::Scope {
    fn from(scope: SetupScope) -> Self {
        match scope {
            SetupScope::Project => Self::Project,
            SetupScope::User => Self::User,
        }
    }
}

fn default_index_path() -> PathBuf {
    PathBuf::from(".mastermind/mmcg.db")
}

fn index_path_for_root(explicit: Option<&std::path::Path>, root: &std::path::Path) -> PathBuf {
    explicit
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| root.join(".mastermind/mmcg.db"))
}

fn canonical_root(root: PathBuf) -> Result<PathBuf, Box<dyn std::error::Error>> {
    root.canonicalize()
        .map_err(|error| format!("canonicalize {}: {error}", root.display()).into())
}

fn require_git_work_tree_for_index(
    index_override: Option<&std::path::Path>,
    root: &std::path::Path,
) -> Result<(), Box<dyn std::error::Error>> {
    if index_override.is_some() {
        return Ok(());
    }
    match mmcg::git::probe_work_tree(root) {
        mmcg::git::WorkTreeProbe::Inside => Ok(()),
        mmcg::git::WorkTreeProbe::Outside => Err(mmcg::store::ServeRefusal::OutsideGitWorkTree
            .cli_error()
            .into()),
        mmcg::git::WorkTreeProbe::Unavailable => {
            Err(mmcg::store::ServeRefusal::GitUnavailable.cli_error().into())
        }
    }
}

/// Root used for the default `.mastermind/mmcg.db` of an index-opening
/// command. `None` means the command does not open that index, so a new
/// command has to choose here and cannot skip the git and leftover checks
/// by accident. `index` and `serve` stay out of this gate: `index .` can
/// still walk a folder that is not a work tree, and `serve` starts and
/// answers with a refusal. `doctor` and `engram` also stay out, because
/// they must still run in a folder that is not a work tree.
fn command_default_index_root(cmd: &Cmd) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    let cwd =
        || std::env::current_dir().map_err(|error| -> Box<dyn std::error::Error> { error.into() });
    Ok(match cmd {
        Cmd::Index(_)
        | Cmd::Serve { .. }
        | Cmd::Init(_)
        | Cmd::Uninstall(_)
        | Cmd::Setup(_)
        | Cmd::Workflow(_)
        | Cmd::Team(_)
        | Cmd::EffortRoute(_)
        | Cmd::Tour
        | Cmd::Demo(_)
        | Cmd::PrComment(_)
        | Cmd::PrCommentUntrusted { .. }
        | Cmd::NewSpec(_)
        | Cmd::Acceptance(_)
        | Cmd::ReviewTask(_)
        | Cmd::Audit(_)
        | Cmd::Invocation(_)
        | Cmd::Verification(_)
        | Cmd::Miner(_)
        | Cmd::Context(ContextCmd::Doctor { .. })
        | Cmd::Doctor(_)
        | Cmd::Engram(_)
        | Cmd::Facts(FactCmd::Keygen { .. } | FactCmd::Sign { .. } | FactCmd::Verify { .. }) => {
            None
        }
        Cmd::Map(_)
        | Cmd::RepoMap(_)
        | Cmd::Query(_)
        | Cmd::Concept(_)
        | Cmd::ConceptReview(_)
        | Cmd::History(_)
        | Cmd::Why(_)
        | Cmd::Enrich(_) => Some(cwd()?),
        Cmd::Impact(ImpactArgs { root, .. })
        | Cmd::Brief(BriefArgs { root, .. })
        | Cmd::Temporal(TemporalArgs { root, .. })
        | Cmd::Policy(PolicyCmd::Check { root, .. })
        | Cmd::Review(ReviewCmd::Export { root, .. })
        | Cmd::Context(ContextCmd::Preview { root, .. })
        | Cmd::Ui(UiArgs { root, .. })
        | Cmd::Watch(WatchArgs { root, .. })
        | Cmd::Status(StatusArgs { root, .. })
        | Cmd::Next(NextArgs { root, .. })
        | Cmd::Resume(ResumeArgs { root, .. })
        | Cmd::Facts(FactCmd::Adapt { root, .. })
        | Cmd::VerifySpec(VerifySpecArgs { root, .. })
        | Cmd::AuditSpec(AuditSpecArgs { root, .. })
        | Cmd::Ci(CiArgs { root, .. })
        | Cmd::RunTask(RunTaskArgs { root, .. }) => Some(root.clone()),
    })
}

fn prepare_cli_index(
    cmd: &Cmd,
    index_override: Option<&std::path::Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(root) = command_default_index_root(cmd)? else {
        return Ok(());
    };
    require_git_work_tree_for_index(index_override, &root)?;
    if index_override.is_some() {
        return Ok(());
    }
    let index_path = index_path_for_root(None, &root);
    if let Some(issue) = Store::inspect_managed_index_trust(&index_path, &root)? {
        return Err(issue.cli_error().into());
    }
    Ok(())
}

fn open_enrichment_store(
    index_path: &std::path::Path,
) -> Result<Store, Box<dyn std::error::Error>> {
    Store::open_existing(index_path).map_err(|error| {
        format!(
            "cannot open existing codegraph index {}: {error}; run `mastermind index .` first",
            index_path.display()
        )
        .into()
    })
}

/// Parse argv with the program name pinned to `mastermind` so `--help` and
/// usage strings read consistently — the npm wrapper spawns the native binary
/// directly, so argv[0] would otherwise surface the internal `mmcg` name.
fn parse_cli() -> Cli {
    use clap::{CommandFactory, FromArgMatches};
    let matches = Cli::command().bin_name("mastermind").get_matches();
    Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit())
}

/// Explicit flag, else the project's `setup.json` value read by `read`, else `default`.
fn resolve_limit<T>(
    flag: Option<T>,
    root: &std::path::Path,
    read: fn(&std::path::Path) -> T,
    default: T,
) -> T {
    if let Some(value) = flag {
        return value;
    }
    match root.canonicalize() {
        Ok(root) => read(&root),
        Err(_) => default,
    }
}

fn run_cli_inner(
    cli: Cli,
    impact_engine: &mmcg::queries::ImpactEngine<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    let index_override = cli.index;
    let index_path = index_override.clone().unwrap_or_else(default_index_path);
    prepare_cli_index(&cli.cmd, index_override.as_deref())?;

    match cli.cmd {
        Cmd::Index(IndexArgs { root, force }) => {
            let root = root
                .canonicalize()
                .map_err(|e| format!("canonicalize {}: {e}", root.display()))?;
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            if index_override.is_none() {
                if let Some(issue) = Store::inspect_managed_index_trust(&index_path, &root)? {
                    return Err(issue.cli_error().into());
                }
            }
            let mut store = Store::open(&index_path)?;
            let indexer = mmcg::indexer::Indexer::new(&root);
            let stats = indexer.index_all(&mut store, force)?;
            println!(
                "indexed {} (unchanged {}, purged {}, skipped binary {}, skipped large {}, failed {}) / scanned {} | {} symbols | {} edges | {} concept rows (orphans purged {}, contract rebuilt {}) | {} documentation documents (languages {}, secret omitted {}, size omitted {}, unsupported files {}) | {} task specs | {} history entries (skipped {}, truncated {}) | {} ms",
                stats.files_indexed,
                stats.files_unchanged,
                stats.files_purged,
                stats.files_skipped_binary,
                stats.files_skipped_too_large,
                stats.files_failed,
                stats.files_scanned,
                stats.symbols_total,
                stats.edges_total,
                stats.concept_rows_indexed,
                stats.concept_orphans_purged,
                stats.concept_contract_rebuilt,
                stats.concept_documentation_indexed,
                stats.concept_documentation_supported_languages,
                stats.concept_documentation_secret_omitted,
                stats.concept_documentation_size_omitted,
                stats.concept_documentation_unsupported_language_files,
                stats.task_specs_indexed,
                stats.history_entries_indexed,
                stats.history_entries_skipped,
                stats.history_entries_truncated,
                stats.duration_ms
            );
            for path in &stats.skipped_binary_paths {
                eprintln!("skipped binary source: {path:?}");
            }
            for path in &stats.skipped_too_large_paths {
                eprintln!("skipped oversized source: {path:?}");
            }
            for path in &stats.skipped_paths {
                eprintln!("skipped unsupported path: {path:?}");
            }
            for path in &stats.skipped_submodule_paths {
                eprintln!("skipped submodule: {path:?}");
            }
            let listed_submodules = stats.skipped_submodule_paths.len();
            if stats.files_skipped_submodule as usize > listed_submodules {
                eprintln!(
                    "skipped {} submodules in total, {listed_submodules} listed",
                    stats.files_skipped_submodule
                );
            }
            for source in &stats.failed_sources {
                eprintln!("failed source: {:?}: {:?}", source.path, source.reason);
            }
            for path in &stats.unindexable_paths {
                eprintln!("not a regular file, never indexes: {path:?}");
            }
            if stats.extractor_contract_rebuilt {
                eprintln!("extractor contract changed: rebuilt all structural data");
            }
            if stats.files_failed > 0 {
                let retryable = stats.files_failed.saturating_sub(stats.files_unindexable);
                let mut message =
                    format!("error: {} source files failed to index", stats.files_failed);
                if retryable > 0 {
                    message.push_str(&format!(
                        "; {retryable} keep the index stale until they index or are removed"
                    ));
                }
                if stats.files_unindexable > 0 {
                    message.push_str(&format!(
                        "; {} are not regular files, such as symlinks: they never index and do not make the index stale",
                        stats.files_unindexable
                    ));
                }
                eprintln!("{message}");
                drop(store);
                std::process::exit(1);
            }
        }
        Cmd::Workflow(WorkflowCmd::Audit { root, json }) => {
            let report = mmcg::workflow_audit::audit_workflow(&root);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.render_text());
            }
            if report.has_errors() {
                std::process::exit(1);
            }
        }
        Cmd::Enrich(EnrichArgs {
            scip,
            facts,
            signature,
            public_key,
            require_signature,
            trusted_key_ids,
            revoked_key_ids,
        }) => {
            let store = open_enrichment_store(&index_path)?;
            let summary = match (scip, facts) {
                (Some(scip), None) => {
                    serde_json::to_value(mmcg::scip_overlay::import(&store, &scip)?)?
                }
                (None, Some(facts)) => {
                    let policy = mmcg::fact_signature::FactTrustPolicy {
                        signature,
                        public_key,
                        require_signature,
                        trusted_key_ids: trusted_key_ids.into_iter().collect(),
                        revoked_key_ids: revoked_key_ids.into_iter().collect(),
                    };
                    serde_json::to_value(mmcg::facts::import_with_trust(&store, &facts, &policy)?)?
                }
                _ => unreachable!("clap requires exactly one enrichment input"),
            };
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        Cmd::Facts(command) => match command {
            FactCmd::Adapt {
                format,
                input,
                output,
                producer,
                producer_version,
                dataset,
                report_revision,
                root,
            } => {
                let selected_index = index_path_for_root(index_override.as_deref(), &root);
                if !selected_index.is_file() {
                    return Err(format!(
                        "codegraph index {} does not exist; run `mastermind index .` first",
                        selected_index.display()
                    )
                    .into());
                }
                let store = commands::query::open_query_store(&selected_index)?;
                let summary = mmcg::fact_adapter::adapt(
                    &store,
                    &mmcg::fact_adapter::AdaptOptions {
                        format: format.into(),
                        input: &input,
                        output: &output,
                        producer: &producer,
                        producer_version: &producer_version,
                        dataset: &dataset,
                        report_revision: &report_revision,
                        root: &root,
                    },
                )?;
                println!("{}", serde_json::to_string_pretty(&summary)?);
            }
            FactCmd::Keygen {
                private_key,
                public_key,
            } => {
                let summary = mmcg::fact_signature::generate_keypair(&private_key, &public_key)?;
                println!("{}", serde_json::to_string_pretty(&summary)?);
            }
            FactCmd::Sign {
                manifest,
                private_key,
                signature,
            } => {
                let signed = mmcg::fact_signature::sign(&manifest, &private_key, &signature)?;
                println!("{}", serde_json::to_string_pretty(&signed)?);
            }
            FactCmd::Verify {
                manifest,
                signature,
                public_key,
                trusted_key_ids,
                revoked_key_ids,
                json,
            } => {
                let policy = mmcg::fact_signature::FactTrustPolicy {
                    signature: Some(signature),
                    public_key: Some(public_key),
                    require_signature: true,
                    trusted_key_ids: trusted_key_ids.into_iter().collect::<BTreeSet<_>>(),
                    revoked_key_ids: revoked_key_ids.into_iter().collect::<BTreeSet<_>>(),
                };
                let report = mmcg::fact_signature::verify(&manifest, &policy)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!(
                        "fact manifest verified: {} ({})",
                        report.manifest_digest,
                        report.key_id.as_deref().unwrap_or("unsigned")
                    );
                }
            }
        },
        Cmd::Team(command) => match command {
            TeamCmd::Lock { manifest, output } => {
                let summary = mmcg::team::lock(&manifest, &output)?;
                println!("{}", serde_json::to_string_pretty(&summary)?);
            }
            TeamCmd::Map { manifest } => {
                let graph = mmcg::team::map(&manifest, None)?;
                println!("{}", serde_json::to_string_pretty(&graph)?);
            }
        },
        Cmd::Map(MapArgs {
            path,
            format,
            depth,
            top,
            production_only,
            skip_freshness_check,
        }) => commands::query::dispatch_map(
            &path,
            format,
            depth,
            top,
            production_only,
            &index_path,
            !skip_freshness_check,
        )?,
        Cmd::EffortRoute(options) => commands::effort::route(&options)?,
        Cmd::RepoMap(RepoMapArgs {
            question,
            source_sha256,
            budget_bytes,
            payload,
            ranking,
            skip_freshness_check,
        }) => {
            commands::query::dispatch_repo_map(
                &question,
                &source_sha256,
                budget_bytes as usize,
                payload,
                ranking,
                &index_path,
                !skip_freshness_check,
            )?;
        }
        Cmd::Impact(ImpactArgs {
            since,
            format,
            depth,
            top,
            root,
            skip_freshness_check,
        }) => {
            let root = root
                .canonicalize()
                .map_err(|_| mmcg::queries::ChangeImpactError::RootMismatch)?;
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            match commands::query::rebuild_outdated_extractor(&index_path, &root) {
                Ok(_) => {}
                Err(commands::query::OutdatedIndex::RebuildRequired) => {
                    eprintln!(
                        "the index was built by an older extractor and its rebuild did not fit MMCG_QUERY_BUDGET_MS, run `mastermind index .`"
                    );
                    return Err(mmcg::queries::ChangeImpactError::RebuildRequired.into());
                }
                Err(commands::query::OutdatedIndex::Busy) => {
                    eprintln!(
                        "the index was built by an older extractor and another process is writing or rebuilding it, retry the command"
                    );
                    return Err(mmcg::queries::ChangeImpactError::IndexBusy.into());
                }
                Err(_) => {
                    eprintln!(
                        "the index was built by an older extractor and could not be rebuilt, run `mastermind index .`"
                    );
                    return Err(mmcg::queries::ChangeImpactError::IndexStale.into());
                }
            }
            let store = match commands::query::open_impact_store(&index_path) {
                Ok(store) => store,
                Err(mmcg::queries::ChangeImpactError::SchemaIncompatible) => {
                    if let Some(message) = commands::query::newer_contract_error(&index_path) {
                        return Err(message.into());
                    }
                    return Err(mmcg::queries::ChangeImpactError::SchemaIncompatible.into());
                }
                Err(error) => return Err(error.into()),
            };
            let top =
                usize::try_from(top).map_err(|_| mmcg::queries::ChangeImpactError::InvalidRef)?;
            store.set_default_work_budget_ms(mmcg::store::query_budget_ms_from_env(
                mmcg::store::DEFAULT_CLI_BUDGET_MS,
            ));
            let budget = store.default_work_budget();
            let expired = store.push_work_budget(budget);
            let response = if expired {
                Err(mmcg::queries::ChangeImpactError::GitTimeout)
            } else {
                commands::query::check_freshness(&store, !skip_freshness_check);
                impact_engine(&store, &root, &since, depth, top)
            };
            let interrupted = store.take_interrupt_source();
            store.pop_work_budget();
            if interrupted.is_some() {
                return Err("impact request exceeded its work budget".into());
            }
            let response = response?;
            store
                .ensure_source_snapshot_current()
                .map_err(|_| mmcg::queries::ChangeImpactError::SnapshotChanged)?;
            print!(
                "{}",
                commands::query::render_change_impact(&response, format)?
            );
        }
        Cmd::Brief(BriefArgs {
            role,
            since,
            budget_tokens,
            format,
            root,
        }) => {
            let root = root
                .canonicalize()
                .map_err(|_| mmcg::queries::BriefError::RootMismatch)?;
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            let managed_root = index_override.is_none().then_some(root.as_path());
            let mut store = Store::open_for_serve(&index_path, managed_root)?;
            store.set_default_work_budget_ms(mmcg::store::query_budget_ms_from_env(
                mmcg::store::DEFAULT_CLI_BUDGET_MS,
            ));
            let budget = store.default_work_budget();
            let expired = store.push_work_budget(budget);
            let response = if expired {
                Err(mmcg::queries::BriefError::WorkLimitExceeded)
            } else {
                mmcg::query_service::build_brief_current(
                    &mut store,
                    &root,
                    &since,
                    role.into(),
                    budget_tokens,
                    &mmcg::mcp::brief_current_envelope_bytes,
                )
            };
            let interrupted = store.take_interrupt_source();
            store.pop_work_budget();
            if interrupted.is_some() {
                return Err(mmcg::queries::BriefError::WorkLimitExceeded.into());
            }
            let response = match response {
                Ok(response) => response,
                Err(mmcg::queries::BriefError::BudgetTooSmall { minimum_tokens }) => {
                    return Err(format!(
                        r#"{{"code":"budget_too_small","minimum_tokens":{minimum_tokens}}}"#
                    )
                    .into())
                }
                Err(error) => return Err(error.into()),
            };
            print!("{}", commands::query::render_brief(&response, format)?);
        }
        Cmd::Context(ContextCmd::Preview {
            role,
            since,
            paths,
            workflow,
            query,
            budget_tokens,
            profile_client,
            root,
        }) => {
            let root = root.canonicalize()?;
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            let packet = mmcg::context::from_paths(
                &root,
                &index_path,
                &mmcg::context::ContextOptions {
                    since,
                    paths,
                    role: role.into(),
                    workflow,
                    query,
                    budget_tokens,
                },
                profile_client.as_deref(),
            )?;
            println!("{}", serde_json::to_string(&packet)?);
        }
        Cmd::Concept(ConceptArgs {
            query,
            top,
            include_tests,
            format,
        }) => {
            mmcg::queries::validate_concept_request(&query, top)?;
            let managed_root = if index_override.is_none() {
                Some(std::env::current_dir()?)
            } else {
                None
            };
            let index_path = index_path_for_root(
                index_override.as_deref(),
                managed_root.as_deref().unwrap_or(std::path::Path::new(".")),
            );
            let mut store = Store::open_for_serve(&index_path, managed_root.as_deref())?;
            store.set_default_work_budget_ms(mmcg::store::query_budget_ms_from_env(
                mmcg::store::DEFAULT_CLI_BUDGET_MS,
            ));
            let budget = store.default_work_budget();
            let expired = store.push_work_budget(budget);
            let response = if expired {
                Err(mmcg::queries::ConceptError::WorkLimitExceeded)
            } else {
                mmcg::query_service::build_concept_current_with_tests(
                    &mut store,
                    &query,
                    top,
                    include_tests,
                )
            };
            let interrupted = store.take_interrupt_source();
            store.pop_work_budget();
            if interrupted.is_some() {
                return Err(mmcg::queries::ConceptError::WorkLimitExceeded.into());
            }
            print!("{}", commands::query::render_concept(&response?, format)?);
        }
        Cmd::ConceptReview(command) => {
            let requested_root = std::env::current_dir()?;
            let root = requested_root.canonicalize()?;
            let index_path = index_path_for_root(index_override.as_deref(), &requested_root);
            let request_contract = match &command {
                ConceptReviewCmd::Prepare(ConceptReviewPrepareArgs {
                    query,
                    request_contract: Some(path),
                    ..
                }) => {
                    let contract = read_concept_review_json(path)?;
                    mmcg::concept_review::validate_request_contract(query, &contract)?;
                    Some(contract)
                }
                _ => None,
            };
            let mut store = match &command {
                ConceptReviewCmd::Prepare(ConceptReviewPrepareArgs {
                    query, top, hints, ..
                }) => {
                    mmcg::concept_review::validate_request(query, *top, hints)?;
                    Store::open_for_serve(&index_path, Some(&requested_root))?
                }
                ConceptReviewCmd::Finish(_) => Store::open_read_only_for_root(&index_path, &root)?,
            };
            store.set_default_work_budget_ms(mmcg::store::query_budget_ms_from_env(
                mmcg::store::DEFAULT_CLI_BUDGET_MS,
            ));
            let budget = store.default_work_budget();
            store.push_work_budget(budget);
            let result = match command {
                ConceptReviewCmd::Prepare(ConceptReviewPrepareArgs {
                    query,
                    top,
                    include_tests,
                    hints,
                    ..
                }) => mmcg::query_service::build_concept_review_current_with_contract(
                    &mut store,
                    &query,
                    top,
                    include_tests,
                    &hints,
                    request_contract.as_ref(),
                )
                .and_then(|packet| {
                    serde_json::to_value(packet)
                        .map_err(|_| "concept_review_serialization_failed".into())
                }),
                ConceptReviewCmd::Finish(ConceptReviewFinishArgs { packet, assessment }) => {
                    let packet = read_concept_review_json(&packet)?;
                    let assessment = read_concept_review_json(&assessment)?;
                    mmcg::query_service::finish_concept_review_current(
                        &mut store,
                        &packet,
                        &assessment,
                    )
                    .and_then(|result| {
                        serde_json::to_value(result)
                            .map_err(|_| "concept_review_serialization_failed".into())
                    })
                }
            };
            let interrupted = store.take_interrupt_source();
            store.pop_work_budget();
            if interrupted.is_some() {
                return Err("concept_review_work_limit_exceeded".into());
            }
            println!("{}", serde_json::to_string_pretty(&result?)?);
        }
        Cmd::Temporal(TemporalArgs {
            since,
            format,
            root,
            path,
            depth,
            top,
            production_only,
            codeowners,
        }) => {
            let root = root
                .canonicalize()
                .map_err(|_| mmcg::queries::ChangeImpactError::RootMismatch)?;
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            commands::query::dispatch_temporal(
                &mmcg::temporal::TemporalOptions {
                    since,
                    path,
                    depth,
                    top,
                    production_only,
                    codeowners,
                },
                format,
                &root,
                &index_path,
            )?;
        }
        Cmd::Policy(PolicyCmd::Check {
            since,
            root,
            config,
            format,
            codeowners,
            workflow_evidence,
            depth,
            top,
        }) => {
            let root = root
                .canonicalize()
                .map_err(|_| mmcg::policy::PolicyError::new_for_cli("policy_root_unavailable"))?;
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            let store = commands::query::open_query_store(&index_path)
                .map_err(|_| mmcg::policy::PolicyError::new_for_cli("policy_index_unavailable"))?;
            let report = mmcg::policy::check(
                &store,
                &root,
                &mmcg::policy::CheckOptions {
                    since,
                    config_path: config,
                    codeowners,
                    workflow_evidence_path: workflow_evidence,
                    depth,
                    top: usize::try_from(top).map_err(|_| {
                        mmcg::policy::PolicyError::new_for_cli("invalid_policy_limit")
                    })?,
                },
            )?;
            match format {
                PolicyFormat::Text => print!("{}", mmcg::policy::render_text(&report)),
                PolicyFormat::Json => {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                }
                PolicyFormat::Sarif => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&mmcg::sarif_export::architecture_policy(
                            &report
                        ))?
                    );
                }
            }
            if !report.passed {
                std::process::exit(1);
            }
        }
        Cmd::Review(ReviewCmd::Export {
            since,
            out,
            root,
            path,
            depth,
            top,
            production_only,
            sarif,
            coverage,
            junit,
            otel,
            codeowners,
            no_project_knowledge,
            git_commits,
            evidence_attestation,
            document_graph,
        }) => {
            let root = root
                .canonicalize()
                .map_err(|_| mmcg::lens::LensError::RootUnavailable)?;
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            let result =
                mmcg::review_package::export(&mmcg::review_package::ReviewExportOptions {
                    root,
                    index_path,
                    out,
                    lens: mmcg::lens::LensOptions {
                        since,
                        path,
                        depth,
                        top,
                        production_only,
                    },
                    evidence: mmcg::evidence::EvidenceOptions {
                        sarif,
                        coverage,
                        discover_codeowners: codeowners.is_none(),
                        codeowners,
                        git_commits,
                    },
                    extensions: mmcg::evidence::EvidenceExtensionOptions {
                        junit,
                        otel,
                        project_knowledge: !no_project_knowledge,
                    },
                    evidence_attestation,
                    document_graph,
                })?;
            println!(
                "review package: {} | head {} | {} | {} files | evidence {}",
                result.output_dir.display(),
                result.head_oid,
                if result.partial {
                    "partial"
                } else {
                    "complete"
                },
                result.artifacts,
                result.evidence_binding,
            );
        }
        Cmd::Ui(UiArgs {
            since,
            root,
            path,
            depth,
            top,
            production_only,
            sarif,
            coverage,
            junit,
            otel,
            codeowners,
            no_project_knowledge,
            document_graph,
            git_commits,
            profile_client,
            role,
            workflow,
            context_paths,
            query,
            budget_tokens,
            port,
        }) => {
            let root = root
                .canonicalize()
                .map_err(|_| mmcg::lens::LensError::RootUnavailable)?;
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            let private_context = mmcg::lens::PrivateContextOptions {
                selection: mmcg::context::ContextOptions {
                    since: since.clone(),
                    paths: context_paths,
                    role: role.into(),
                    workflow,
                    query,
                    budget_tokens,
                },
                profile_client,
            };
            mmcg::lens::run_with_private_context(
                root,
                index_path,
                mmcg::lens::LensOptions {
                    since,
                    path,
                    depth,
                    top,
                    production_only,
                },
                mmcg::evidence::EvidenceOptions {
                    sarif,
                    coverage,
                    discover_codeowners: codeowners.is_none(),
                    codeowners,
                    git_commits,
                },
                mmcg::evidence::EvidenceExtensionOptions {
                    junit,
                    otel,
                    project_knowledge: !no_project_knowledge,
                },
                document_graph,
                private_context,
                port,
            )?;
        }
        Cmd::Serve { root } => {
            let managed_root = if let Some(root) = root {
                Some(root)
            } else if index_override.is_none() {
                Some(std::env::current_dir()?)
            } else {
                None
            };
            let index_path = index_path_for_root(
                index_override.as_deref(),
                managed_root.as_deref().unwrap_or(std::path::Path::new(".")),
            );
            let store = Store::open_for_serve(&index_path, managed_root.as_deref())?;
            store.set_default_work_budget_ms(mmcg::store::query_budget_ms_from_env(
                mmcg::store::DEFAULT_SERVE_BUDGET_MS,
            ));
            mmcg::mcp::serve(store)?;
        }
        Cmd::Watch(WatchArgs { root }) => {
            let root = root
                .canonicalize()
                .map_err(|e| format!("canonicalize {}: {e}", root.display()))?;
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            let store = Store::open(&index_path)?;
            mmcg::watcher::run(root, store)?;
        }
        Cmd::Status(StatusArgs { root, json }) => {
            let root = canonical_root(root)?;
            commands::onboard::status(&root, index_override.as_deref(), json)?;
        }
        Cmd::History(HistoryArgs {
            query,
            kind,
            top,
            document_graph,
        }) => {
            commands::query::dispatch_history(
                &query,
                kind.as_deref(),
                top,
                document_graph.as_deref(),
                &index_path,
            )?;
        }
        Cmd::Why(WhyArgs { query, top }) => {
            commands::query::dispatch_why(&query, top, &index_path)?;
        }
        Cmd::Next(NextArgs { root }) => {
            let root = canonical_root(root)?;
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            let ws = mmcg::task_status::WorkflowStatus::scan_with_index(&root, &index_path);
            print!("{}", ws.render_next_text());
        }
        Cmd::Resume(ResumeArgs { root, task }) => {
            let root = canonical_root(root)?;
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            let ws = mmcg::task_status::WorkflowStatus::scan_with_index(&root, &index_path);
            print!("{}", ws.render_resume_text(task.as_deref()));
        }
        Cmd::Init(options) => {
            if !commands::onboard::init(options, index_override.as_deref())? {
                std::process::exit(1);
            }
        }
        Cmd::Uninstall(UninstallArgs { root, scope, force }) => {
            let root = root
                .canonicalize()
                .map_err(|e| format!("canonicalize {}: {e}", root.display()))?;
            commands::do_uninstall(&root, scope, force)?;
        }
        Cmd::Setup(setup_cmd) => {
            let me = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
            let (client, args) = match setup_cmd {
                SetupCmd::Claude { args } => (mmcg::setup::Client::Claude, args),
                SetupCmd::Cursor { args } => (mmcg::setup::Client::Cursor, args),
                SetupCmd::Codex { args } => (mmcg::setup::Client::Codex, args),
                SetupCmd::Continue { args } => (mmcg::setup::Client::Continue, args),
                SetupCmd::Generic { args } => (mmcg::setup::Client::Generic, args),
            };
            let scope = mmcg::setup::Scope::from(args.scope);
            let invalid = (client == mmcg::setup::Client::Codex
                && scope == mmcg::setup::Scope::Project)
                || (client == mmcg::setup::Client::Generic && args.config.is_none())
                || (client != mmcg::setup::Client::Generic && args.config.is_some());
            let root = if invalid {
                args.root
            } else {
                args.root
                    .canonicalize()
                    .map_err(|e| format!("canonicalize {}: {e}", args.root.display()))?
            };
            let request = mmcg::setup::Request {
                client,
                scope,
                root,
                config: args.config,
                write: args.write,
                remove: args.remove,
                force: args.force,
            };
            let outcome =
                mmcg::setup::run_with_profile_client(&request, &me, args.profile_client.as_deref());
            if matches!(
                outcome,
                mmcg::setup::Outcome::Error | mmcg::setup::Outcome::RefusedOverwrite
            ) {
                std::process::exit(1);
            }
        }
        Cmd::Invocation(InvocationCmd::Guard { manifest }) => {
            match mmcg::invocation::guard_hook(&manifest) {
                Ok(true) => {}
                Ok(false) => std::process::exit(2),
                Err(reason) => {
                    eprintln!("{reason}");
                    std::process::exit(2);
                }
            }
        }
        Cmd::Verification(VerificationCmd::Run {
            spec,
            root,
            id,
            json,
        }) => {
            if !commands::verification_run(&spec, root, &id, json)? {
                std::process::exit(1);
            }
        }
        Cmd::Engram(EngramCmd::Anchor { id, target, root }) => {
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            commands::engram::anchor(&root, &id, &target, &index_path)?;
        }
        Cmd::Engram(EngramCmd::Lesson { id, text, root }) => {
            commands::engram::lesson(&root, &id, &text)?;
        }
        Cmd::Engram(EngramCmd::ReviewPacket { id, root }) => {
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            commands::engram::review_packet(&root, &id, &index_path)?;
        }
        Cmd::Engram(EngramCmd::Accept {
            id,
            root,
            auto: true,
            verdict: Some(verdict),
            ..
        }) => {
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            if !commands::engram::auto_accept(&root, &id, &verdict, &index_path)? {
                std::process::exit(1);
            }
        }
        Cmd::Engram(command) => {
            use mmcg::engram::review::Action;
            let request = match command {
                EngramCmd::Anchor { .. }
                | EngramCmd::Lesson { .. }
                | EngramCmd::ReviewPacket { .. } => {
                    unreachable!("handled above")
                }
                EngramCmd::Accept { id, root, by, .. } => commands::engram::Request {
                    id,
                    root,
                    action: Action::Accept,
                    by,
                },
                EngramCmd::Reject { id, root } => commands::engram::Request {
                    id,
                    root,
                    action: Action::Reject,
                    by: None,
                },
                EngramCmd::Confirm { id, root } => commands::engram::Request {
                    id,
                    root,
                    action: Action::Confirm,
                    by: None,
                },
            };
            let index_path = index_path_for_root(index_override.as_deref(), &request.root);
            commands::engram::dispatch(request, &index_path)?;
        }
        Cmd::Acceptance(AcceptanceCmd::Status { spec, root, json }) => {
            if !commands::acceptance::status(&spec, root, json)? {
                std::process::exit(1);
            }
        }
        Cmd::ReviewTask(command) => {
            use commands::task_review::{dispatch, Action};
            let approved = match command {
                TaskReviewCmd::Run {
                    spec,
                    root,
                    timeout,
                    max_turns,
                    json,
                } => {
                    let options = mmcg::review_invocation::Options {
                        timeout_secs: resolve_limit(
                            timeout,
                            &root,
                            mmcg::onboarding::review_timeout_secs,
                            mmcg::review_invocation::DEFAULT_TIMEOUT_SECS,
                        ),
                        max_turns: resolve_limit(
                            max_turns,
                            &root,
                            mmcg::onboarding::review_max_turns,
                            mmcg::review_invocation::DEFAULT_MAX_TURNS,
                        ),
                    };
                    dispatch(&spec, root, Action::Run(&options), json)?
                }
                TaskReviewCmd::Prepare { spec, root, json } => {
                    dispatch(&spec, root, Action::Prepare, json)?
                }
                TaskReviewCmd::FollowUp { spec, root, json } => {
                    dispatch(&spec, root, Action::FollowUp, json)?
                }
                TaskReviewCmd::Submit {
                    spec,
                    root,
                    report,
                    json,
                } => dispatch(&spec, root, Action::Submit(&report), json)?,
                TaskReviewCmd::Status { spec, root, json } => {
                    dispatch(&spec, root, Action::Status, json)?
                }
            };
            if !approved {
                std::process::exit(1);
            }
        }
        Cmd::VerifySpec(VerifySpecArgs {
            spec,
            root,
            json,
            require_index,
            strict,
        }) => {
            let index_root = root.canonicalize().unwrap_or_else(|_| root.clone());
            let index_path = index_path_for_root(index_override.as_deref(), &index_root);
            commands::verify_spec(&spec, root, json, require_index, strict, &index_path)?;
        }
        Cmd::AuditSpec(AuditSpecArgs {
            spec,
            since,
            root,
            json,
            executor_report,
            bundle,
        }) => {
            let index_root = root.canonicalize().unwrap_or_else(|_| root.clone());
            let index_path = index_path_for_root(index_override.as_deref(), &index_root);
            commands::audit_spec(
                &spec,
                &since,
                root,
                json,
                &index_path,
                executor_report.as_deref(),
                bundle.as_deref(),
            )?;
        }
        Cmd::Audit(AuditCmd::Verify {
            bundle,
            root,
            expected_repository,
            expected_baseline,
            expected_head,
            signature,
            public_key,
            require_signature,
            trusted_key_ids,
            revoked_key_ids,
            integrity_only,
            json,
        }) => {
            commands::audit::validate_key_ids(&trusted_key_ids)?;
            commands::audit::validate_key_ids(&revoked_key_ids)?;
            commands::audit::verify(commands::audit::VerifyOptions {
                bundle,
                root,
                expected_repository,
                expected_baseline,
                expected_head,
                signature,
                public_key,
                require_signature,
                trusted_key_ids,
                revoked_key_ids,
                integrity_only,
                json,
            })?;
        }
        Cmd::Audit(AuditCmd::Sign {
            bundle,
            private_key,
            signature,
        }) => commands::audit::sign(&bundle, &private_key, &signature)?,
        Cmd::Audit(AuditCmd::PrepareOutput { root, path }) => {
            commands::audit::prepare_output(&root, &path)?;
        }
        Cmd::Doctor(DoctorArgs {
            root,
            json,
            explain,
            review_settings,
            accept_settings,
            forget_settings_review,
        }) => {
            use mmcg::permission_lint::review;
            let root = root
                .canonicalize()
                .map_err(|e| format!("canonicalize {}: {e}", root.display()))?;
            if review_settings {
                let preview = review::preview(&root)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&preview)?);
                } else {
                    for finding in preview.findings {
                        println!("  {finding}");
                    }
                    println!("Inspect the original settings before accepting these warnings.");
                    println!("Review ID: {}", preview.id);
                }
                return Ok(());
            }
            if accept_settings.is_some() || forget_settings_review {
                let message = if let Some(id) = accept_settings {
                    review::accept(&root, &id)?;
                    "Settings warnings marked as reviewed for this project"
                } else {
                    review::forget(&root)?;
                    "Settings review cleared for this project"
                };
                if json {
                    println!("{}", serde_json::json!({"message":message}));
                } else {
                    println!("{message}");
                }
                return Ok(());
            }
            let index_path = index_path_for_root(index_override.as_deref(), &root);
            let me = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
            let report = mmcg::doctor::run_with_index(&root, &me, &index_path);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else if explain {
                print!("{}", report.render_explain(&me, &index_path));
            } else {
                print!("{}", report.render_text());
            }
            if report.has_failures() {
                std::process::exit(1);
            }
        }
        Cmd::Demo(DemoArgs { scenario }) => {
            commands::demo(&scenario)?;
        }
        Cmd::Tour => {
            commands::tour();
        }
        Cmd::PrComment(PrCommentArgs {
            bundle,
            root,
            expected_repository,
            expected_baseline,
            expected_head,
        }) => {
            commands::pr_comment(
                &bundle,
                &root,
                &expected_repository,
                &expected_baseline,
                &expected_head,
            )?;
        }
        Cmd::PrCommentUntrusted { bundle } => {
            commands::pr_comment::run_untrusted(&bundle)?;
        }
        Cmd::Ci(CiArgs {
            since,
            root,
            bundle_dir,
            changed_only,
            require_executor_report,
        }) => {
            let index_root = root.canonicalize().unwrap_or_else(|_| root.clone());
            let index_path = index_path_for_root(index_override.as_deref(), &index_root);
            let ok = commands::ci(
                commands::ci::CiOpts {
                    since,
                    root,
                    bundle_dir,
                    changed_only,
                    require_executor_report,
                },
                &index_path,
            )?;
            if !ok {
                std::process::exit(1);
            }
        }
        Cmd::NewSpec(NewSpecArgs {
            description,
            mode,
            root,
        }) => {
            let root = root
                .canonicalize()
                .map_err(|e| format!("canonicalize {}: {e}", root.display()))?;
            let mode = commands::new_spec::Mode::from_str(&mode)
                .map_err(Box::<dyn std::error::Error>::from)?;
            commands::new_spec(&description, mode, &root)?;
        }
        Cmd::RunTask(RunTaskArgs {
            spec,
            root,
            reset,
            pre_only,
            post_only,
            exec,
            guarded_exec,
            auto_repair,
            auto_review,
            auto_follow_up,
            review_timeout,
            review_max_turns: review_max_turns_flag,
            exec_timeout,
            exec_max_turns,
            profile_client,
            allow_no_index,
            strict,
            max_iterations,
            force_iteration,
        }) => {
            let index_root = root.canonicalize().unwrap_or_else(|_| root.clone());
            let index_path = index_path_for_root(index_override.as_deref(), &index_root);
            let outcome = commands::run_task(
                &spec,
                root,
                &index_path,
                mmcg::run_task::RunOpts {
                    reset,
                    pre_only,
                    post_only,
                    exec,
                    auto_repair,
                    auto_review,
                    auto_follow_up,
                    review_invocation: mmcg::review_invocation::Options {
                        timeout_secs: resolve_limit(
                            review_timeout,
                            &index_root,
                            mmcg::onboarding::review_timeout_secs,
                            mmcg::review_invocation::DEFAULT_TIMEOUT_SECS,
                        ),
                        max_turns: resolve_limit(
                            review_max_turns_flag,
                            &index_root,
                            mmcg::onboarding::review_max_turns,
                            mmcg::review_invocation::DEFAULT_MAX_TURNS,
                        ),
                    },
                    invocation: mmcg::invocation::InvocationOptions {
                        wall_timeout_secs: resolve_limit(
                            exec_timeout,
                            &index_root,
                            mmcg::onboarding::exec_timeout_secs,
                            mmcg::invocation::DEFAULT_WALL_TIMEOUT_SECS,
                        ),
                        max_turns: resolve_limit(
                            exec_max_turns,
                            &index_root,
                            mmcg::onboarding::exec_max_turns,
                            mmcg::invocation::DEFAULT_MAX_TURNS,
                        ),
                        profile_client,
                        guarded: guarded_exec,
                    },
                    allow_no_index,
                    strict,
                    max_iterations,
                    force_iteration,
                },
            )?;
            if matches!(
                outcome,
                mmcg::run_task::Outcome::PreFailed
                    | mmcg::run_task::Outcome::PostBroken
                    | mmcg::run_task::Outcome::ExecFailed
            ) {
                std::process::exit(1);
            }
        }
        Cmd::Query(QueryArgs {
            cmd,
            skip_freshness_check,
        }) => {
            commands::dispatch_query(cmd, &index_path, !skip_freshness_check)?;
        }
        Cmd::Context(ContextCmd::Doctor { root, json }) => {
            let root = root
                .canonicalize()
                .map_err(|e| format!("canonicalize {}: {e}", root.display()))?;
            let report = mmcg::context_doctor::run(&root);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", report.render_text());
            }
            if report.has_failures() {
                std::process::exit(1);
            }
        }
        Cmd::Miner(MinerCmd::Start { root, client, json }) => {
            let root = canonical_root(root)?;
            if !commands::onboard::miner("start", &root, client.as_deref(), json)? {
                std::process::exit(1);
            }
        }
        Cmd::Miner(MinerCmd::Stop { root, client, json }) => {
            let root = canonical_root(root)?;
            if !commands::onboard::miner("stop", &root, client.as_deref(), json)? {
                std::process::exit(1);
            }
        }
        Cmd::Miner(MinerCmd::Status { root, client, json }) => {
            let root = canonical_root(root)?;
            if !commands::onboard::miner("status", &root, client.as_deref(), json)? {
                std::process::exit(1);
            }
        }
        Cmd::Miner(MinerCmd::Hooks(command)) => {
            use mmcg::miner::hooks;
            match command {
                HookCmd::Archive {
                    project_root,
                    limit,
                } => {
                    hooks::archive(&project_root, limit as usize)?;
                }
                HookCmd::EvaluateLocal { input } => hooks::evaluate_local(&input)?,
                HookCmd::MineLocal {
                    project_root,
                    limit,
                    after,
                } => {
                    hooks::mine_local(
                        &project_root,
                        limit as usize,
                        after.as_deref().unwrap_or(""),
                    )?;
                }
                HookCmd::Worker { cmd } => {
                    let result = match cmd {
                        HookWorkerCmd::Start {
                            client,
                            project_root,
                            processor,
                            provider,
                            args,
                            timeout,
                            limit,
                            max_calls,
                            max_runtime,
                        } => hooks::background::start(
                            &client,
                            &project_root,
                            hooks::background::StartOptions {
                                processor,
                                provider,
                                args,
                                timeout,
                                limit: limit.map(usize::from),
                                max_calls,
                                max_runtime,
                            },
                        )?,
                        HookWorkerCmd::Status {
                            client,
                            project_root,
                        } => hooks::background::status(&client, &project_root)?,
                        HookWorkerCmd::Stop {
                            client,
                            project_root,
                        } => hooks::background::stop(&client, &project_root)?,
                        HookWorkerCmd::Run { id, run_id } => hooks::background::run(&id, &run_id)?,
                    };
                    println!("{}", serde_json::to_string_pretty(&result)?);
                }
                HookCmd::Setup(HookSetupArgs {
                    client,
                    project_root,
                    write,
                    remove,
                    profile_client,
                    disable_profile,
                    refiner_provider,
                    refiner_processor,
                    refiner_args,
                    refiner_timeout,
                    disable_refiner,
                }) => {
                    let refiner = (refiner_provider.is_some() || refiner_processor.is_some())
                        .then_some(hooks::RefinerConfig {
                            provider: refiner_provider,
                            processor: refiner_processor,
                            args: refiner_args,
                            timeout_secs: refiner_timeout,
                        });
                    hooks::setup(
                        &client,
                        &project_root,
                        write,
                        remove,
                        profile_client.as_deref(),
                        disable_profile,
                        refiner.as_ref(),
                        disable_refiner,
                    )?;
                }
                HookCmd::Intake { id } => hooks::intake(&id)?,
                HookCmd::EvaluateRefiner {
                    input,
                    processor,
                    provider,
                    args,
                    timeout,
                } => {
                    hooks::evaluate_refiner(
                        &input,
                        &hooks::RefinerConfig {
                            processor,
                            provider,
                            args,
                            timeout_secs: timeout,
                        },
                    )?;
                }
                HookCmd::BindTask {
                    intake,
                    spec,
                    project_root,
                    expected_binding,
                } => {
                    hooks::bind_task(&intake, &spec, &project_root, expected_binding.as_deref())?;
                }
                HookCmd::Receive {
                    client,
                    project_root,
                } => hooks::receive(&client, &project_root)?,
                HookCmd::FinishTask { episode } => hooks::finish_task_mining(&episode)?,
                HookCmd::Status {
                    client,
                    project_root,
                } => hooks::status(&client, &project_root)?,
                HookCmd::Recover {
                    client,
                    project_root,
                } => hooks::recover(&client, &project_root)?,
                HookCmd::Episodes {
                    project_root,
                    limit,
                    after,
                } => hooks::episodes(&project_root, usize::from(limit), after.as_deref())?,
                HookCmd::Show { episode } => hooks::show(&episode)?,
                HookCmd::Analyze(HookAnalyzeArgs {
                    episode,
                    revision,
                    processor,
                    provider,
                    args,
                    timeout,
                }) => hooks::analyze(
                    &episode,
                    &revision,
                    processor.as_deref(),
                    provider.as_deref(),
                    &args,
                    timeout,
                )?,
                HookCmd::Draft { id } => hooks::draft(&id)?,
                HookCmd::Mine(HookMineArgs {
                    project_root,
                    processor,
                    provider,
                    args,
                    timeout,
                    limit,
                    after,
                    follow,
                }) => {
                    if follow {
                        hooks::follow(
                            &project_root,
                            processor.as_deref(),
                            provider.as_deref(),
                            &args,
                            timeout,
                            usize::from(limit),
                        )?;
                    } else {
                        hooks::mine(
                            &project_root,
                            processor.as_deref(),
                            provider.as_deref(),
                            &args,
                            timeout,
                            usize::from(limit),
                            after.as_deref(),
                        )?;
                    }
                }
                HookCmd::Propose {
                    id,
                    revision,
                    episode,
                    attest_human,
                    habit,
                } => hooks::propose(&id, &revision, &episode, attest_human, habit)?,
                HookCmd::Forget { episode, revision } => hooks::forget(&episode, &revision)?,
            }
        }
        Cmd::Miner(MinerCmd::Collect {
            project_root,
            transcript,
            dry_run,
        }) => {
            mmcg::miner::collection::collect(&project_root, &transcript, dry_run)?;
        }
        Cmd::Miner(MinerCmd::Sync {
            project_root,
            after,
            limit,
            dry_run,
        }) => {
            mmcg::miner::collection::sources::sync(
                &project_root,
                after.as_deref(),
                usize::from(limit),
                dry_run,
            )?;
        }
        Cmd::Miner(MinerCmd::Sources(SourceCmd::List {
            project_root,
            after,
            limit,
        })) => {
            mmcg::miner::collection::sources::list(
                &project_root,
                after.as_deref(),
                usize::from(limit),
            )?;
        }
        Cmd::Miner(MinerCmd::Sources(SourceCmd::Exclude {
            source,
            project_root,
        })) => {
            mmcg::miner::collection::sources::set_sync_enabled(&project_root, &source, false)?;
        }
        Cmd::Miner(MinerCmd::Sources(SourceCmd::Include {
            source,
            project_root,
        })) => {
            mmcg::miner::collection::sources::set_sync_enabled(&project_root, &source, true)?;
        }
        Cmd::Miner(MinerCmd::Candidates(command)) => {
            use mmcg::miner::collection;
            match command {
                CandidateCmd::ProposePreference {
                    id,
                    revision,
                    statement,
                    category,
                    scope,
                } => {
                    mmcg::miner::curation::propose_preference(
                        &id,
                        &revision,
                        mmcg::miner::curation::PreferenceDraft {
                            statement,
                            category,
                            scope,
                        },
                    )?;
                }
                CandidateCmd::ProposeHabit {
                    id,
                    habit_id,
                    revision,
                    episode,
                    when,
                    behavior,
                    outcome,
                    exception,
                    global,
                    role,
                    workflow,
                } => {
                    mmcg::miner::curation::propose_habit(
                        &id,
                        &revision,
                        mmcg::miner::curation::HabitDraft {
                            episode,
                            when,
                            behavior,
                            outcome,
                            exception,
                            global,
                            role: role.unwrap_or_default(),
                            workflow: workflow.unwrap_or_default(),
                        },
                        habit_id,
                    )?;
                }
                CandidateCmd::List {
                    after,
                    status,
                    limit,
                } => collection::list(after.as_deref(), &status, usize::from(limit))?,
                CandidateCmd::Search {
                    query,
                    project_root,
                    source,
                    status,
                    limit,
                    after,
                } => {
                    collection::search::run(collection::search::SearchOptions {
                        query: &query,
                        project_root: project_root.as_deref(),
                        source: source.as_deref(),
                        status: &status,
                        after: after.as_deref(),
                        limit: usize::from(limit),
                    })?;
                }
                CandidateCmd::Show { id } => collection::show(&id)?,
                CandidateCmd::Dismiss { id, revision } => collection::dismiss(&id, &revision)?,
            }
        }
        Cmd::Miner(MinerCmd::Profile {
            root,
            author,
            force,
            deep,
        }) => {
            let root = root
                .canonicalize()
                .map_err(|e| format!("canonicalize {}: {e}", root.display()))?;
            mmcg::miner::profile::run(&root, author, force, deep)?;
        }
        Cmd::Miner(MinerCmd::Feedback(command)) => {
            use mmcg::miner::feedback;
            match command {
                FeedbackCmd::Scan {
                    transcript,
                    project,
                } => feedback::scan(transcript, &project)?,
                FeedbackCmd::Add {
                    transcript,
                    quote,
                    statement,
                    category,
                    scope,
                } => feedback::add(&transcript, &quote, &statement, &category, &scope)?,
                FeedbackCmd::ImportMemory { dir } => feedback::import_memory(dir)?,
                FeedbackCmd::List => feedback::list()?,
                FeedbackCmd::Show { key } => feedback::show(&key)?,
                FeedbackCmd::Accept { key, revision } => {
                    feedback::set_status(&key, "active", Some(&revision))?
                }
                FeedbackCmd::Reject { key } => feedback::set_status(&key, "rejected", None)?,
                FeedbackCmd::DismissSource {
                    key,
                    candidate,
                    revision,
                } => feedback::dismiss_source(&key, &candidate, &revision)?,
                FeedbackCmd::Refresh => mmcg::miner::habit::refresh()?,
            }
        }
        Cmd::Miner(MinerCmd::Habit(command)) => {
            use mmcg::miner::habit;
            match command {
                HabitCmd::Propose {
                    project_root,
                    transcript,
                    quote,
                    episode,
                    when,
                    behavior,
                    outcome,
                    exception,
                    global,
                    role,
                    workflow,
                } => habit::propose(
                    &project_root,
                    &transcript,
                    &quote,
                    &episode,
                    &when,
                    &behavior,
                    &outcome,
                    &exception,
                    global,
                    role.as_deref(),
                    workflow.as_deref(),
                )?,
                HabitCmd::Cite {
                    id,
                    project_root,
                    transcript,
                    quote,
                    episode,
                    relation,
                } => habit::cite(id, &project_root, &transcript, &quote, &episode, &relation)?,
                HabitCmd::List => habit::list()?,
                HabitCmd::Refresh => habit::refresh()?,
                HabitCmd::Show { id } => habit::show(id)?,
                HabitCmd::Observe { id, revision } => {
                    habit::review(id, "observed", Some(&revision))?
                }
                HabitCmd::Dismiss { id, evidence_id } => habit::dismiss(id, evidence_id)?,
                HabitCmd::Reject { id } => habit::review(id, "rejected", None)?,
            }
        }
        Cmd::Miner(MinerCmd::Access(command)) => {
            use mmcg::miner::access;
            match command {
                ProfileAccessCmd::Grant { root, client } => access::set(&root, &client, true)?,
                ProfileAccessCmd::Revoke { root, client } => access::set(&root, &client, false)?,
                ProfileAccessCmd::List => access::list()?,
            }
        }
    }
    Ok(())
}

fn run_cli(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    run_cli_inner(cli, &mmcg::queries::change_impact)
}

#[cfg(test)]
fn run_cli_with_impact_engine(
    cli: Cli,
    impact_engine: &mmcg::queries::ImpactEngine<'_>,
) -> Result<(), Box<dyn std::error::Error>> {
    run_cli_inner(cli, impact_engine)
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    run_cli(parse_cli())
}

fn cli_error_line(error: &(dyn std::error::Error + 'static)) -> String {
    if let Some(error) = error.downcast_ref::<mmcg::queries::ChangeImpactError>() {
        error.code().to_string()
    } else if let Some(error) = error.downcast_ref::<mmcg::policy::PolicyError>() {
        error.to_string()
    } else {
        format!("mmcg error: {error}")
    }
}

fn render_exit(
    result: Result<(), Box<dyn std::error::Error>>,
    stderr: &mut dyn std::io::Write,
) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            if let Some(exit) = e.downcast_ref::<commands::effort::NativeExit>() {
                return ExitCode::from(exit.code);
            }
            let _ = writeln!(stderr, "{}", cli_error_line(e.as_ref()));
            ExitCode::FAILURE
        }
    }
}

/// Root arguments name a directory from the working directory. Making them
/// absolute here lets the runtime read every relative path from the root.
fn absolute_path(value: &str) -> Result<PathBuf, String> {
    std::path::absolute(value).map_err(|error| error.to_string())
}

fn main() -> ExitCode {
    std::hint::black_box(BUILD_VERSION_MARKER);
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "__runtime_prepare")
    {
        return render_exit(mmcg::runtime_cache::prepare_cli(), &mut std::io::stderr());
    }
    let _runtime = match mmcg::runtime_cache::admit() {
        Ok(lease) => lease,
        Err(error) => {
            if mmcg::runtime_cache::retryable(error.as_ref()) {
                let _ = mmcg::runtime_cache::startup(false);
                return ExitCode::from(mmcg::runtime_cache::RETRY_EXIT);
            }
            return render_exit(Err(error), &mut std::io::stderr());
        }
    };
    if let Err(error) = mmcg::runtime_cache::startup(true) {
        return render_exit(Err(error.into()), &mut std::io::stderr());
    }
    render_exit(run(), &mut std::io::stderr())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_command_tree_fits_a_one_megabyte_stack() {
        std::thread::Builder::new()
            .name("cli-command-tree-1mb".into())
            .stack_size(1024 * 1024)
            .spawn(|| {
                use clap::CommandFactory;
                Cli::command().debug_assert();
                Cli::try_parse_from([
                    "mastermind",
                    "miner",
                    "hooks",
                    "worker",
                    "start",
                    "--client",
                    "codex",
                    "--provider",
                    "native",
                ])
                .unwrap();
                let effort = Cli::try_parse_from([
                    "mastermind",
                    "effort-route",
                    "--request",
                    "route.json",
                    "--exec",
                    "codex",
                    "--",
                    "exec",
                    "-",
                ])
                .unwrap();
                assert!(matches!(effort.cmd, Cmd::EffortRoute(_)));
                let digest = "a".repeat(64);
                let repo_map = Cli::try_parse_from([
                    "mastermind",
                    "repo-map",
                    "cache delivery",
                    "--source-sha256",
                    &digest,
                    "--budget-bytes",
                    "512",
                    "--payload",
                    "map-only",
                    "--ranking",
                    "graph",
                ])
                .unwrap();
                assert!(matches!(
                    repo_map.cmd,
                    Cmd::RepoMap(RepoMapArgs {
                        budget_bytes: 512,
                        payload: RepoMapPayload::MapOnly,
                        ranking: RepoMapRanking::Graph,
                        ..
                    })
                ));
                assert!(matches!(
                    Cli::try_parse_from([
                        "mastermind",
                        "concept-review",
                        "prepare",
                        "reject stale observations",
                        "--hint",
                        "invalidate",
                        "--request-contract",
                        "request.json",
                    ])
                    .unwrap()
                    .cmd,
                    Cmd::ConceptReview(ConceptReviewCmd::Prepare(_))
                ));
                assert!(matches!(
                    Cli::try_parse_from([
                        "mastermind",
                        "concept-review",
                        "finish",
                        "--packet",
                        "packet.json",
                        "--assessment",
                        "assessment.json",
                    ])
                    .unwrap()
                    .cmd,
                    Cmd::ConceptReview(ConceptReviewCmd::Finish(_))
                ));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn root_scoped_commands_default_the_index_to_the_selected_repository() {
        let root = std::path::Path::new("/workspace/repository");
        assert_eq!(
            index_path_for_root(None, root),
            root.join(".mastermind/mmcg.db")
        );
        assert_eq!(
            index_path_for_root(Some(std::path::Path::new("custom/index.db")), root),
            PathBuf::from("custom/index.db")
        );
    }

    #[test]
    fn root_scoped_workflow_commands_reject_a_missing_root() {
        let missing = std::env::temp_dir().join(format!(
            "mmcg-missing-root-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        assert!(!missing.exists());
        assert!(canonical_root(missing).is_err());
    }

    #[test]
    fn enrichment_never_creates_a_missing_index() {
        let root = tempfile::tempdir().unwrap();
        let index = root.path().join("missing/index.db");

        assert!(open_enrichment_store(&index).is_err());
        assert!(!index.exists());
        assert!(!root.path().join("missing").exists());
    }

    #[test]
    fn callees_cli_accepts_candidate_location_and_rejects_invalid_lines() {
        let cli = Cli::try_parse_from([
            "mastermind",
            "query",
            "callees",
            "process",
            "--file",
            "second.rs",
            "--line",
            "5",
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            Cmd::Query(QueryArgs { cmd: QueryCmd::Callees { name, file: Some(file), line: Some(5), .. }, .. })
                if name == "process" && file == "second.rs"
        ));
        assert!(
            Cli::try_parse_from(["mastermind", "query", "callees", "process", "--line", "5"])
                .is_err()
        );
        for line in ["0", "-1", "4294967296"] {
            assert!(Cli::try_parse_from([
                "mastermind",
                "query",
                "callees",
                "process",
                "--file",
                "second.rs",
                "--line",
                line
            ])
            .is_err());
        }
    }

    #[test]
    fn workflow_audit_cli_contract_is_explicit() {
        let workflow = std::env::temp_dir().join("workflow");
        let cli = Cli::try_parse_from([
            "mastermind".as_ref(),
            "workflow".as_ref(),
            "audit".as_ref(),
            "--root".as_ref(),
            workflow.as_os_str(),
            "--json".as_ref(),
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            Cmd::Workflow(WorkflowCmd::Audit { root, json }) if root == workflow && json
        ));
        let Err(usage) = Cli::try_parse_from(["mastermind", "workflow", "audit", "--unknown"])
        else {
            panic!("unknown workflow audit flags must fail parsing");
        };
        assert_eq!(usage.exit_code(), 2);
    }

    #[test]
    fn enrich_and_semantic_query_cli_contracts_are_explicit() {
        let enrich = Cli::try_parse_from([
            "mastermind",
            "--index",
            "graph.db",
            "enrich",
            "--scip",
            "index.scip",
        ])
        .unwrap();
        assert!(
            matches!(enrich.cmd, Cmd::Enrich(EnrichArgs { scip: Some(scip), facts: None, .. }) if scip == std::path::Path::new("index.scip"))
        );

        let query = Cli::try_parse_from([
            "mastermind",
            "query",
            "semantic",
            "scip-clang . demo . target().",
            "--top",
            "25",
        ])
        .unwrap();
        assert!(matches!(
            query.cmd,
            Cmd::Query(QueryArgs { cmd: QueryCmd::Semantic { symbol, top }, .. })
                if symbol == "scip-clang . demo . target()." && top == 25
        ));
    }

    #[test]
    fn enrich_accepts_one_declarative_fact_manifest() {
        let enrich = Cli::try_parse_from([
            "mastermind",
            "--index",
            "graph.db",
            "enrich",
            "--facts",
            "mastermind-facts.json",
        ])
        .unwrap();
        assert!(matches!(
            enrich.cmd,
            Cmd::Enrich(EnrichArgs { scip: None, facts: Some(path), .. })
                if path == std::path::Path::new("mastermind-facts.json")
        ));

        assert!(Cli::try_parse_from([
            "mastermind",
            "enrich",
            "--scip",
            "index.scip",
            "--facts",
            "mastermind-facts.json",
        ])
        .is_err());

        let query = Cli::try_parse_from([
            "mastermind",
            "query",
            "facts",
            "--path",
            "src",
            "--top",
            "250",
        ])
        .unwrap();
        assert!(matches!(
            query.cmd,
            Cmd::Query(QueryArgs { cmd: QueryCmd::Facts { path, top }, .. }) if path == "src" && top == 250
        ));
        assert!(Cli::try_parse_from(["mastermind", "query", "facts", "--top", "401",]).is_err());
    }

    #[test]
    fn fact_lifecycle_and_team_graph_cli_contracts_are_explicit() {
        let adapt_args = [
            "mastermind",
            "facts",
            "adapt",
            "--format",
            "otel",
            "--input",
            "traces.json",
            "--output",
            "facts.json",
            "--producer",
            "collector",
            "--producer-version",
            "1.2.3",
            "--dataset",
            "runtime",
        ];
        assert!(
            Cli::try_parse_from(adapt_args).is_err(),
            "adapt must not default the report revision to the local HEAD"
        );
        let adapt = Cli::try_parse_from(adapt_args.into_iter().chain([
            "--report-revision",
            "0123456789abcdef0123456789abcdef01234567",
        ]))
        .unwrap();
        assert!(matches!(
            adapt.cmd,
            Cmd::Facts(FactCmd::Adapt {
                format: FactAdapterFormat::Otel,
                ref report_revision,
                ..
            }) if report_revision == "0123456789abcdef0123456789abcdef01234567"
        ));

        let keygen = Cli::try_parse_from([
            "mastermind",
            "facts",
            "keygen",
            "--private-key",
            "producer.seed",
            "--public-key",
            "producer.pub",
        ])
        .unwrap();
        assert!(matches!(keygen.cmd, Cmd::Facts(FactCmd::Keygen { .. })));

        let signed_import = Cli::try_parse_from([
            "mastermind",
            "enrich",
            "--facts",
            "facts.json",
            "--signature",
            "facts.sig.json",
            "--public-key",
            "facts.pub",
            "--trusted-key-id",
            "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "--require-signature",
        ])
        .unwrap();
        assert!(matches!(
            signed_import.cmd,
            Cmd::Enrich(EnrichArgs {
                facts: Some(_),
                require_signature: true,
                ..
            })
        ));
        assert!(Cli::try_parse_from([
            "mastermind",
            "enrich",
            "--scip",
            "index.scip",
            "--signature",
            "facts.sig.json",
        ])
        .is_err());

        let team = Cli::try_parse_from([
            "mastermind",
            "team",
            "lock",
            "team.json",
            "--output",
            "team.lock.json",
        ])
        .unwrap();
        assert!(matches!(
            team.cmd,
            Cmd::Team(TeamCmd::Lock { manifest, output })
                if manifest == std::path::Path::new("team.json")
                    && output == std::path::Path::new("team.lock.json")
        ));
    }

    #[test]
    fn architecture_policy_cli_contract_is_explicit() {
        let cli = Cli::try_parse_from([
            "mastermind",
            "policy",
            "check",
            "--since",
            "main",
            "--format",
            "sarif",
            "--config",
            "architecture.yml",
            "--workflow-evidence",
            "policy-evidence",
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            Cmd::Policy(PolicyCmd::Check {
                since,
                config,
                format: PolicyFormat::Sarif,
                workflow_evidence,
                depth: 3,
                top: 500,
                ..
            }) if since == "main"
                && config == std::path::Path::new("architecture.yml")
                && workflow_evidence == std::path::Path::new("policy-evidence")
        ));
    }

    #[test]
    fn removed_compatibility_flags_are_rejected() {
        for flag in ["--dry-run", "--write-mcp", "--project=."] {
            assert!(Cli::try_parse_from(["mastermind", "setup", "claude", flag]).is_err());
        }
        assert!(Cli::try_parse_from(["mastermind", "init", "--no-claude"]).is_err());
        assert!(Cli::try_parse_from(["mastermind", "init", "--no-seed-style"]).is_ok());
    }

    #[test]
    fn impact_cli_dispatch_renders_all_engine_failures_as_code_only() {
        let root =
            std::env::temp_dir().join(format!("mmcg-cli-impact-errors-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let index = root.join("impact-errors.db");
        drop(Store::open(&index).unwrap());
        for (error, code) in [
            (mmcg::queries::ChangeImpactError::InvalidRef, "invalid_ref"),
            (
                mmcg::queries::ChangeImpactError::RootMismatch,
                "root_mismatch",
            ),
            (
                mmcg::queries::ChangeImpactError::IndexMissing,
                "index_missing",
            ),
            (
                mmcg::queries::ChangeImpactError::IndexUnavailable,
                "index_unavailable",
            ),
            (
                mmcg::queries::ChangeImpactError::SchemaIncompatible,
                "schema_incompatible",
            ),
            (mmcg::queries::ChangeImpactError::IndexStale, "index_stale"),
            (
                mmcg::queries::ChangeImpactError::RebuildRequired,
                "index_rebuild_required",
            ),
            (mmcg::queries::ChangeImpactError::IndexBusy, "index_busy"),
            (
                mmcg::queries::ChangeImpactError::SnapshotChanged,
                "snapshot_changed",
            ),
            (mmcg::queries::ChangeImpactError::GitTimeout, "git_timeout"),
            (
                mmcg::queries::ChangeImpactError::GitOutputLimit,
                "git_output_limit",
            ),
        ] {
            let injected_detail = "injected-engine-detail-must-not-leak";
            let cli = Cli::try_parse_from([
                "mastermind",
                "--index",
                index.to_str().unwrap(),
                "impact",
                "--since",
                injected_detail,
                "--format",
                "json",
                "--root",
                root.to_str().unwrap(),
            ])
            .unwrap();
            let engine = |_: &Store, _: &std::path::Path, git_ref: &str, _: u32, _: usize| {
                assert_eq!(git_ref, injected_detail);
                Err(error)
            };
            let result = run_cli_with_impact_engine(cli, &engine);
            let mut stderr = Vec::new();
            assert_eq!(render_exit(result, &mut stderr), ExitCode::FAILURE);
            let transcript = String::from_utf8(stderr).unwrap();
            assert_eq!(transcript, format!("{code}\n"));
            assert!(!transcript.contains(injected_detail));
        }
        std::fs::remove_dir_all(root).ok();
    }

    fn outdated_impact_cli(index: &std::path::Path, root: &std::path::Path, custom: bool) -> Cli {
        let mut args = vec!["mastermind".to_string()];
        if custom {
            args.extend(["--index".into(), index.to_str().unwrap().into()]);
        }
        args.extend([
            "impact".into(),
            "--since".into(),
            "main".into(),
            "--root".into(),
            root.to_str().unwrap().into(),
        ]);
        Cli::try_parse_from(args).unwrap()
    }

    fn outdated_impact_repository() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap()
            .success());
        std::fs::write(root.join("app.py"), "def value():\n    return 1\n").unwrap();
        let index = root.join(".mastermind/mmcg.db");
        let mut store = Store::open(&index).unwrap();
        mmcg::indexer::Indexer::new(&root)
            .index_all(&mut store, false)
            .unwrap();
        store
            .set_meta(
                mmcg::indexer::EXTRACTOR_CONTRACT_META_KEY,
                "mmcg-extractors-v1",
            )
            .unwrap();
        (directory, root, index)
    }

    #[test]
    fn impact_cli_rebuilds_an_older_extractor_index_before_it_answers() {
        let (_directory, root, index) = outdated_impact_repository();
        let seen = std::cell::Cell::new(None);
        let engine = |store: &Store, _: &std::path::Path, _: &str, _: u32, _: usize| {
            seen.set(Some(store.extractor_contract_current().unwrap()));
            Err(mmcg::queries::ChangeImpactError::GitTimeout)
        };

        let error = run_cli_with_impact_engine(outdated_impact_cli(&index, &root, false), &engine)
            .unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<mmcg::queries::ChangeImpactError>()
                .map(|error| error.code()),
            Some("git_timeout")
        );
        assert_eq!(seen.get(), Some(true));
    }

    #[test]
    fn impact_cli_fails_with_index_stale_when_the_older_index_cannot_be_rebuilt() {
        let (directory, root, index) = outdated_impact_repository();
        let custom = directory.path().join("custom.db");
        std::fs::copy(&index, &custom).unwrap();
        let engine = |_: &Store, _: &std::path::Path, _: &str, _: u32, _: usize| {
            panic!("impact engine must not answer from an older extractor index")
        };

        let error = run_cli_with_impact_engine(outdated_impact_cli(&custom, &root, true), &engine)
            .unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<mmcg::queries::ChangeImpactError>()
                .map(|error| error.code()),
            Some("index_stale")
        );
        assert!(!Store::open_read_only(&custom)
            .unwrap()
            .extractor_contract_current()
            .unwrap());
    }

    #[test]
    fn impact_cli_does_not_create_a_missing_index() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("repository");
        std::fs::create_dir(&root).unwrap();
        let index = root.join("missing/index.db");
        let cli = Cli::try_parse_from([
            "mastermind",
            "--index",
            index.to_str().unwrap(),
            "impact",
            "--since",
            "main",
            "--root",
            root.to_str().unwrap(),
        ])
        .unwrap();
        let engine = |_: &Store, _: &std::path::Path, _: &str, _: u32, _: usize| {
            panic!("impact engine must not run without an index")
        };

        let error = run_cli_with_impact_engine(cli, &engine).unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<mmcg::queries::ChangeImpactError>()
                .map(|error| error.code()),
            Some("index_missing")
        );
        assert!(!index.exists());
        assert!(!root.join("missing").exists());
    }

    #[test]
    fn audit_verify_requires_both_signature_and_public_key() {
        assert!(Cli::try_parse_from([
            "mastermind",
            "audit",
            "verify",
            "bundle.json",
            "--signature",
            "bundle.sig.json",
        ])
        .is_err());
        assert!(Cli::try_parse_from([
            "mastermind",
            "audit",
            "verify",
            "bundle.json",
            "--public-key",
            "audit.pub",
        ])
        .is_err());
    }

    #[test]
    fn history_and_why_are_first_class_cli_commands() {
        let history = Cli::try_parse_from([
            "mastermind",
            "history",
            "webhook dedupe",
            "--kind",
            "audit",
            "--top",
            "5",
        ])
        .unwrap();
        assert!(matches!(
            history.cmd,
            Cmd::History(HistoryArgs {
                query,
                kind: Some(kind),
                top: 5,
                document_graph: None,
            }) if query == "webhook dedupe" && kind == "audit"
        ));

        let history_with_graph = Cli::try_parse_from([
            "mastermind",
            "history",
            "storage boundary",
            "--document-graph",
            ".mastermind/research/graph.json",
        ])
        .unwrap();
        assert!(matches!(
            history_with_graph.cmd,
            Cmd::History(HistoryArgs {
                document_graph: Some(path),
                ..
            }) if path == std::path::Path::new(".mastermind/research/graph.json")
        ));

        let query_history_with_graph = Cli::try_parse_from([
            "mastermind",
            "query",
            "history",
            "storage boundary",
            "--document-graph",
            ".mastermind/research/graph.json",
        ])
        .unwrap();
        assert!(matches!(
            query_history_with_graph.cmd,
            Cmd::Query(QueryArgs {
                cmd: QueryCmd::History {
                    document_graph: Some(path),
                    ..
                },
                ..
            }) if path == std::path::Path::new(".mastermind/research/graph.json")
        ));

        let why = Cli::try_parse_from(["mastermind", "why", "idempotency"]).unwrap();
        assert!(matches!(why.cmd, Cmd::Why(WhyArgs { query, top: 10 }) if query == "idempotency"));

        let decision = Cli::try_parse_from([
            "mastermind",
            "history",
            "storage boundary",
            "--kind",
            "architecture_decision",
        ])
        .unwrap();
        assert!(matches!(
            decision.cmd,
            Cmd::History(HistoryArgs { kind: Some(kind), .. }) if kind == "architecture_decision"
        ));
    }

    #[test]
    fn brief_is_a_first_class_strict_cli_command() {
        let brief = Cli::try_parse_from([
            "mastermind",
            "brief",
            "--role",
            "executor",
            "--since",
            "main",
            "--format",
            "json",
        ])
        .unwrap();
        assert!(matches!(
            brief.cmd,
            Cmd::Brief(BriefArgs {
                role: BriefRoleArg::Executor,
                since,
                budget_tokens: 2_000,
                format: BriefFormat::Json,
                ..
            }) if since == "main"
        ));
        for budget in ["255", "8001", "2000.0", "true"] {
            assert!(Cli::try_parse_from([
                "mastermind",
                "brief",
                "--role",
                "planner",
                "--since",
                "main",
                "--budget-tokens",
                budget,
            ])
            .is_err());
        }
        assert!(Cli::try_parse_from([
            "mastermind",
            "brief",
            "--role",
            "critic",
            "--since",
            "main",
        ])
        .is_err());
    }

    #[test]
    fn concept_is_a_first_class_strict_cli_command() {
        let concept = Cli::try_parse_from([
            "mastermind",
            "concept",
            "request handler",
            "--top",
            "7",
            "--format",
            "json",
        ])
        .unwrap();
        assert!(matches!(
            concept.cmd,
            Cmd::Concept(ConceptArgs {
                query,
                top: 7,
                include_tests: false,
                format: ConceptFormat::Json,
            }) if query == "request handler"
        ));
        let with_tests = Cli::try_parse_from([
            "mastermind",
            "concept",
            "request handler",
            "--include-tests",
        ])
        .unwrap();
        assert!(matches!(
            with_tests.cmd,
            Cmd::Concept(ConceptArgs {
                include_tests: true,
                ..
            })
        ));
        for top in ["0", "51", "1.0", "true"] {
            assert!(
                Cli::try_parse_from(["mastermind", "concept", "handler", "--top", top,]).is_err()
            );
        }
    }

    #[test]
    fn concept_review_cli_requires_both_bound_inputs_for_finish() {
        let prepare = Cli::try_parse_from([
            "mastermind",
            "concept-review",
            "prepare",
            "reject stale observations",
            "--top",
            "5",
            "--include-tests",
            "--request-contract",
            "request.json",
        ])
        .unwrap();
        assert!(matches!(
            prepare.cmd,
            Cmd::ConceptReview(ConceptReviewCmd::Prepare(ConceptReviewPrepareArgs {
                top: 5,
                include_tests: true,
                request_contract: Some(_),
                ..
            }))
        ));
        assert!(Cli::try_parse_from([
            "mastermind",
            "concept-review",
            "finish",
            "--packet",
            "packet.json",
        ])
        .is_err());
        let finish = Cli::try_parse_from([
            "mastermind",
            "concept-review",
            "finish",
            "--packet",
            "packet.json",
            "--assessment",
            "assessment.json",
        ])
        .unwrap();
        assert!(matches!(
            finish.cmd,
            Cmd::ConceptReview(ConceptReviewCmd::Finish(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn concept_review_cli_rejects_fifo_input() {
        use std::os::unix::ffi::OsStrExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("packet.fifo");
        let native_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // No writer is opened: a blocking open would never reach JSON parsing.
        assert_eq!(unsafe { libc::mkfifo(native_path.as_ptr(), 0o600) }, 0);
        let error = read_concept_review_json::<serde_json::Value>(&path).unwrap_err();
        assert_eq!(error.to_string(), "concept_review_input_not_regular");
    }

    #[test]
    fn repo_map_cli_requires_a_source_binding_and_bounded_payload() {
        let digest = "a".repeat(64);
        let cli = Cli::try_parse_from([
            "mastermind",
            "repo-map",
            "How does cache delivery work?",
            "--source-sha256",
            &digest,
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            Cmd::RepoMap(RepoMapArgs {
                budget_bytes: 1600,
                payload: RepoMapPayload::Bundle,
                ranking: RepoMapRanking::Lexical,
                ..
            })
        ));
        assert!(Cli::try_parse_from(["mastermind", "repo-map", "cache"]).is_err());
        assert!(Cli::try_parse_from([
            "mastermind",
            "repo-map",
            "cache",
            "--source-sha256",
            &digest,
            "--budget-bytes",
            "511",
        ])
        .is_err());
    }

    #[test]
    fn invalid_concept_cli_request_does_not_open_or_create_an_index() {
        let directory = tempfile::tempdir().unwrap();
        let index = directory.path().join("missing.db");
        let cli = Cli::try_parse_from([
            "mastermind",
            "--index",
            index.to_str().unwrap(),
            "concept",
            "",
        ])
        .unwrap();

        let error = run_cli(cli).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<mmcg::queries::ConceptError>()
                .map(mmcg::queries::ConceptError::code),
            Some("invalid_arguments")
        );
        assert!(!index.exists());
    }

    #[test]
    fn architecture_risks_have_sarif_cli_projections() {
        let map = Cli::try_parse_from(["mastermind", "map", ".", "--format", "sarif"]).unwrap();
        assert!(matches!(
            map.cmd,
            Cmd::Map(MapArgs {
                format: MapFormat::Sarif,
                ..
            })
        ));

        let impact = Cli::try_parse_from([
            "mastermind",
            "impact",
            "--since",
            "main",
            "--format",
            "sarif",
        ])
        .unwrap();
        assert!(matches!(
            impact.cmd,
            Cmd::Impact(ImpactArgs {
                format: ImpactFormat::Sarif,
                ..
            })
        ));
    }

    #[test]
    fn temporal_graph_is_a_bounded_root_scoped_command() {
        assert!(Cli::try_parse_from(["mastermind", "temporal"]).is_err());
        let cli = Cli::try_parse_from([
            "mastermind",
            "temporal",
            "--since",
            "origin/main",
            "--format",
            "json",
            "--path",
            "services/payment",
            "--depth",
            "3",
            "--top",
            "50",
            "--production-only",
            "--codeowners",
            ".github/CODEOWNERS",
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            Cmd::Temporal(TemporalArgs {
                since,
                format: TemporalFormat::Json,
                root,
                path,
                depth: 3,
                top: 50,
                production_only: true,
                codeowners: Some(codeowners),
            }) if since == "origin/main"
                && root == std::env::current_dir().unwrap()
                && path == "services/payment"
                && codeowners.as_path() == std::path::Path::new(".github/CODEOWNERS")
        ));
        assert!(Cli::try_parse_from(
            ["mastermind", "temporal", "--since", "main", "--depth", "6",]
        )
        .is_err());
    }

    #[test]
    fn lens_ui_is_a_bounded_root_scoped_cli_command() {
        assert!(Cli::try_parse_from(["mastermind", "ui"]).is_err());

        let cli = Cli::try_parse_from([
            "mastermind",
            "ui",
            "--since",
            "origin/main",
            "--production-only",
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            Cmd::Ui(UiArgs {
                since,
                root,
                path,
                depth: 3,
                top: 100,
                production_only: true,
                sarif,
                coverage,
                junit,
                otel,
                codeowners: None,
                no_project_knowledge: false,
                document_graph: None,
                git_commits: 200,
                port: 0,
                ..
            }) if since == "origin/main"
                && root == std::env::current_dir().unwrap()
                && path == "."
                && sarif.is_empty()
                && coverage.is_empty()
                && junit.is_empty()
                && otel.is_empty()
        ));

        assert!(
            Cli::try_parse_from(["mastermind", "ui", "--since", "main", "--depth", "6",]).is_err()
        );

        let overlays = Cli::try_parse_from([
            "mastermind",
            "ui",
            "--since",
            "main",
            "--sarif",
            "semgrep.sarif",
            "--sarif",
            "codeql.sarif",
            "--coverage",
            "lcov.info",
            "--coverage",
            "cobertura.xml",
            "--junit",
            "junit.xml",
            "--otel",
            "traces.json",
            "--no-project-knowledge",
            "--codeowners",
            ".github/CODEOWNERS",
            "--document-graph",
            ".mastermind/research/graph.json",
            "--git-commits",
            "25",
        ])
        .unwrap();
        assert!(matches!(
            overlays.cmd,
            Cmd::Ui(UiArgs {
                sarif,
                coverage,
                junit,
                otel,
                codeowners: Some(codeowners),
                no_project_knowledge: true,
                document_graph: Some(document_graph),
                git_commits: 25,
                ..
            }) if sarif == [PathBuf::from("semgrep.sarif"), PathBuf::from("codeql.sarif")]
                && coverage == [PathBuf::from("lcov.info"), PathBuf::from("cobertura.xml")]
                && junit == [PathBuf::from("junit.xml")]
                && otel == [PathBuf::from("traces.json")]
                && codeowners.as_path() == std::path::Path::new(".github/CODEOWNERS")
                && document_graph == std::path::Path::new(".mastermind/research/graph.json")
        ));
        assert!(Cli::try_parse_from([
            "mastermind",
            "ui",
            "--since",
            "main",
            "--git-commits",
            "1001",
        ])
        .is_err());
    }

    #[test]
    fn review_export_matches_lens_bounds_and_revision_inputs() {
        assert!(
            Cli::try_parse_from(["mastermind", "review", "export", "--since", "main"]).is_err()
        );
        let cli = Cli::try_parse_from([
            "mastermind",
            "review",
            "export",
            "--since",
            "origin/main",
            "--out",
            "mastermind-review",
            "--path",
            "services/payment",
            "--production-only",
            "--sarif",
            "semgrep.sarif",
            "--coverage",
            "lcov.info",
            "--junit",
            "junit.xml",
            "--otel",
            "traces.json",
            "--evidence-attestation",
            "evidence-attestation.json",
            "--document-graph",
            ".mastermind/research/graph.json",
            "--git-commits",
            "25",
        ])
        .unwrap();
        assert!(matches!(
            cli.cmd,
            Cmd::Review(ReviewCmd::Export {
                since,
                out,
                path,
                depth: 3,
                top: 100,
                production_only: true,
                sarif,
                coverage,
                junit,
                otel,
                git_commits: 25,
                evidence_attestation: Some(attestation),
                document_graph: Some(document_graph),
                ..
            }) if since == "origin/main"
                && out.as_path() == std::path::Path::new("mastermind-review")
                && path == "services/payment"
                && sarif == [PathBuf::from("semgrep.sarif")]
                && coverage == [PathBuf::from("lcov.info")]
                && junit == [PathBuf::from("junit.xml")]
                && otel == [PathBuf::from("traces.json")]
                && attestation.as_path() == std::path::Path::new("evidence-attestation.json")
                && document_graph == std::path::Path::new(".mastermind/research/graph.json")
        ));
        assert!(Cli::try_parse_from([
            "mastermind",
            "review",
            "export",
            "--since",
            "main",
            "--out",
            "review",
            "--depth",
            "6",
        ])
        .is_err());
    }
}
