use crate::QueryCmd;
use mmcg::{
    queries,
    store::{query_budget_ms_from_env, Store, WorkBudget, DEFAULT_CLI_BUDGET_MS},
};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;

/// Pops the work-budget frame `execute` installs, even on an early `?`
/// return — `Store::with_work_budget` can't be used directly here since
/// `execute` returns `Result<Value, Box<dyn Error>>`, not a `SqlResult`.
struct WorkBudgetScope<'a>(&'a Store);

impl Drop for WorkBudgetScope<'_> {
    fn drop(&mut self) {
        self.0.pop_work_budget();
    }
}

pub(crate) fn open_query_store(index_path: &Path) -> Result<Store, Box<dyn std::error::Error>> {
    let store = Store::open_read_only(index_path)?;
    if !store.schema_current()? {
        return Err(format!(
            "index schema at `{}` is missing or outdated; rebuild with `mastermind index .`",
            index_path.display()
        )
        .into());
    }
    Ok(store)
}

/// `impact` prints only an error code, so an index it cannot use keeps the
/// reason in that code: `index_missing` for no index file or an empty one,
/// `schema_incompatible` for an older or newer schema, and
/// `index_unavailable` for a file that does not open as an index.
pub(crate) fn open_impact_store(index_path: &Path) -> Result<Store, queries::ChangeImpactError> {
    use queries::ChangeImpactError;
    if let Err(error) = index_path.symlink_metadata() {
        if error.kind() == std::io::ErrorKind::NotFound {
            return Err(ChangeImpactError::IndexMissing);
        }
    }
    let store = Store::open_read_only(index_path).map_err(|error| {
        if mmcg::store::is_newer_index_error(&error) {
            ChangeImpactError::SchemaIncompatible
        } else {
            ChangeImpactError::IndexUnavailable
        }
    })?;
    match store.schema_current() {
        Ok(true) => Ok(store),
        Ok(false) => match store.meta_value("schema_version") {
            Ok(Some(_)) => Err(ChangeImpactError::SchemaIncompatible),
            _ => Err(ChangeImpactError::IndexMissing),
        },
        Err(_) => Err(ChangeImpactError::IndexUnavailable),
    }
}

/// Why an index from an older extractor contract could not be rebuilt.
#[derive(Debug)]
pub(crate) enum OutdatedIndex {
    /// The index is not `ROOT/.mastermind/mmcg.db` of the repository that the
    /// command works on, so rebuilding it could rewrite another repository's
    /// index.
    Custom,
    /// The rebuild did not fit `MMCG_QUERY_BUDGET_MS`. The old index stays.
    RebuildRequired,
    /// Another process held the index writer lock or ran a rebuild. Retrying
    /// later works.
    Busy,
    Failed(String),
}

impl std::fmt::Display for OutdatedIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let advice = "run `mastermind index .` in the repository";
        match self {
            Self::Custom => write!(
                f,
                "index_stale: the index was built by an older extractor and is not the repository's own .mastermind/mmcg.db, so it is not rebuilt automatically; {advice}"
            ),
            Self::RebuildRequired => write!(
                f,
                "index_rebuild_required: the index was built by an older extractor and rebuilding it did not fit MMCG_QUERY_BUDGET_MS; run `mastermind index .` in the repository or raise MMCG_QUERY_BUDGET_MS"
            ),
            Self::Busy => f.write_str(
                "index_busy: the index was built by an older extractor and another process is writing or rebuilding it; retry the command",
            ),
            Self::Failed(reason) => write!(
                f,
                "index_stale: the index was built by an older extractor and rebuilding it failed ({reason}); {advice}"
            ),
        }
    }
}

impl std::error::Error for OutdatedIndex {}

/// An index from an older extractor contract answers with rows the current
/// extractors would not write. Rebuild it before the command reads it, and
/// say so on stderr so the JSON on stdout stays unchanged.
///
/// The rebuild is atomic: a failed or interrupted one leaves the old index.
/// Only the repository's own `ROOT/.mastermind/mmcg.db` is rebuilt, and only
/// when ROOT is `expected_root`, the repository the command runs on. So
/// `--index` naming another repository's index never rebuilds it. An index with no
/// indexed files, a missing index, or a schema problem is left to the open
/// that follows, which reports it.
pub(crate) fn rebuild_outdated_extractor(
    index_path: &Path,
    expected_root: &Path,
) -> Result<bool, OutdatedIndex> {
    rebuild_outdated_extractor_within(
        index_path,
        expected_root,
        WorkBudget::from_millis(query_budget_ms_from_env(DEFAULT_CLI_BUDGET_MS)),
    )
}

/// The rebuild runs under the command's own `MMCG_QUERY_BUDGET_MS`, as an
/// MCP refresh does, and stops with `index_rebuild_required` when it runs out.
fn rebuild_outdated_extractor_within(
    index_path: &Path,
    expected_root: &Path,
    budget: WorkBudget,
) -> Result<bool, OutdatedIndex> {
    let Ok(store) = Store::open_read_only(index_path) else {
        return Ok(false);
    };
    if !matches!(store.schema_current(), Ok(true))
        || !matches!(store.extractor_contract_current(), Ok(false))
        || !matches!(store.file_count(), Ok(count) if count > 0)
    {
        return Ok(false);
    }
    let root = store
        .meta_value("index_root")
        .ok()
        .flatten()
        .and_then(|root| Path::new(&root).canonicalize().ok());
    drop(store);
    let managed = root.filter(|root| {
        expected_root == root.as_path()
            && index_path.canonicalize().ok().as_deref()
                == root
                    .join(".mastermind/mmcg.db")
                    .canonicalize()
                    .ok()
                    .as_deref()
    });
    let Some(root) = managed else {
        return Err(OutdatedIndex::Custom);
    };
    let rebuilt = match mmcg::rebuild::rebuild_managed_index(&root, budget) {
        Ok(rebuilt) => rebuilt,
        Err(mmcg::rebuild::RebuildError::BudgetExceeded) => {
            return Err(OutdatedIndex::RebuildRequired)
        }
        Err(mmcg::rebuild::RebuildError::Busy) => return Err(OutdatedIndex::Busy),
        // Another writer wrote the index during the rebuild. When it is now
        // current, as after `mastermind index .`, the command can answer.
        Err(mmcg::rebuild::RebuildError::Changed) if contract_now_current(index_path) => None,
        Err(error) => return Err(OutdatedIndex::Failed(error.to_string())),
    };
    if let Some(notice) = rebuild_notice(rebuilt) {
        eprintln!("{notice}");
    }
    Ok(rebuilt.is_some())
}

fn contract_now_current(index_path: &Path) -> bool {
    Store::open_read_only(index_path)
        .and_then(|store| store.extractor_contract_current())
        .unwrap_or(false)
}

/// `None` when the copy was already current, as when another process rebuilt
/// the index first. Nothing was written then, so nothing is reported.
fn rebuild_notice(rebuilt: Option<mmcg::rebuild::Rebuilt>) -> Option<String> {
    rebuilt.map(|rebuilt| {
        format!(
            "re-indexed: the index was built by an older extractor, so {} files were indexed again before the answer",
            rebuilt.files_indexed
        )
    })
}

/// A newer extractor or concept contract means a newer mastermind wrote the
/// index. `impact` then prints the same sentence as `query`, which names the
/// contract, instead of `schema_incompatible`.
pub(crate) fn newer_contract_error(index_path: &Path) -> Option<String> {
    match Store::open_read_only(index_path) {
        Err(error)
            if mmcg::store::is_newer_index_error(&error)
                && error.to_string().contains(" contract ") =>
        {
            Some(error.to_string())
        }
        _ => None,
    }
}

/// `query`, `map` and `repo-map` have no `--root`. The repository they run on
/// is the working directory, as for the default `.mastermind/mmcg.db`.
fn rebuild_from_working_directory(index_path: &Path) -> Result<bool, Box<dyn std::error::Error>> {
    let root = std::env::current_dir()?.canonicalize()?;
    Ok(rebuild_outdated_extractor(index_path, &root)?)
}

/// CLI queries answer from whatever the index holds. They do not block on a
/// stale index, but they say so on stderr using the rule MCP enforces. Call it
/// inside the command's work budget so the scan counts against
/// `MMCG_QUERY_BUDGET_MS`.
///
/// `check` is false only for `--skip-freshness-check`, whose caller indexes
/// after every change. The scan walks the whole source inventory, which costs
/// seconds on a large repository. Skipping it is said on stderr, because an
/// index that is behind the files then answers with no warning. The extractor
/// contract is one meta read, so an index from an older extractor still warns.
pub(crate) fn check_freshness(store: &Store, check: bool) {
    let reason = if check {
        mmcg::query_service::stale_index_reason(store)
    } else {
        eprintln!("freshness check skipped");
        match store.extractor_contract_current() {
            Ok(true) => None,
            Ok(false) => Some("the index was built by an older extractor".to_string()),
            Err(_) => Some("the extractor contract could not be read".to_string()),
        }
    };
    if let Some(reason) = reason {
        eprintln!(
            "warning: index is not current ({reason}); results may be outdated, run `mastermind index .`"
        );
    }
}

pub fn dispatch(
    q: QueryCmd,
    index_path: &Path,
    check: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    rebuild_from_working_directory(index_path)?;
    let store = open_query_store(index_path)?;
    store.push_work_budget(WorkBudget::from_millis(query_budget_ms_from_env(
        DEFAULT_CLI_BUDGET_MS,
    )));
    let budget_scope = WorkBudgetScope(&store);
    check_freshness(&store, check);
    let is_explain = matches!(q, QueryCmd::Explain { .. });
    let result = execute(&store, q)?;
    drop(budget_scope);
    store.ensure_source_snapshot_current()?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    if is_explain {
        if let Some(matched) = result.get("matched").and_then(|v| v.as_array()) {
            if matched.is_empty() {
                let query = result.get("query").and_then(|v| v.as_str()).unwrap_or("?");
                eprintln!("\nMatched 0 symbols for {query:?}.");
                eprintln!("Possible reasons:");
                eprintln!("  - symbol not yet indexed (run: mastermind index .)");
                eprintln!("  - generated dynamically (Python metaclass, TS decorators, macros)");
                eprintln!("  - file not in index (check extension or .gitignore)");
                eprintln!("  - language parser limitation (C++ macros, Rust proc-macros)");
                eprintln!("  - wrong exact name (try: mmcg concept <search terms>)");
                eprintln!("\nTry:");
                eprintln!("  mastermind query files --prefix <dir>");
                eprintln!("  mastermind index --force .");
            }
        }
    }
    Ok(())
}

pub fn dispatch_map(
    path: &str,
    format: crate::MapFormat,
    depth: u8,
    top: u32,
    production_only: bool,
    index_path: &Path,
    check: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    rebuild_from_working_directory(index_path)?;
    let store = open_query_store(index_path)?;
    let budget_ms = query_budget_ms_from_env(DEFAULT_CLI_BUDGET_MS);
    store.push_work_budget(WorkBudget::from_millis(budget_ms));
    let _budget_scope = WorkBudgetScope(&store);
    check_freshness(&store, check);
    let map = queries::project_map_with_options(&store, path, depth, top, production_only)?;
    store.ensure_source_snapshot_current()?;
    match format {
        crate::MapFormat::Json => println!("{}", serde_json::to_string_pretty(&map)?),
        crate::MapFormat::Text => print!("{}", render_map_text(&map)),
        crate::MapFormat::Mermaid => print!("{}", render_map_mermaid(&map)),
        crate::MapFormat::Sarif => println!(
            "{}",
            serde_json::to_string_pretty(&mmcg::sarif_export::project_map(&map))?
        ),
    }
    Ok(())
}

pub fn dispatch_repo_map(
    question: &str,
    source_sha256: &str,
    budget_bytes: usize,
    payload: crate::RepoMapPayload,
    ranking: crate::RepoMapRanking,
    index_path: &Path,
    check: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    rebuild_from_working_directory(index_path)?;
    let store = open_query_store(index_path)?;
    let (symbols, graph) = store.with_work_budget(
        WorkBudget::from_millis(query_budget_ms_from_env(DEFAULT_CLI_BUDGET_MS)),
        || {
            check_freshness(&store, check);
            let symbols = store.repo_map_symbols()?;
            let graph = if matches!(ranking, crate::RepoMapRanking::Graph)
                && symbols.len() <= mmcg::repo_map::MAX_SYMBOLS
            {
                Some(store.repo_map_graph()?)
            } else {
                None
            };
            Ok((symbols, graph))
        },
    )?;
    let input = mmcg::repo_map::Input {
        question: question.into(),
        source_sha256: source_sha256.into(),
        budget_bytes,
        symbols,
    };
    let mapping = match graph {
        Some(graph) => mmcg::repo_map::build_graph(input, graph),
        None => mmcg::repo_map::build(input),
    }
    .map_err(std::io::Error::other)?;
    let mapping = match payload {
        crate::RepoMapPayload::Bundle => mapping,
        crate::RepoMapPayload::MapOnly => mapping.map_only(),
        crate::RepoMapPayload::InstructionsOnly => mapping.instructions_only(),
    };
    store.ensure_source_snapshot_current()?;
    println!("{}", serde_json::to_string(&mapping)?);
    Ok(())
}

pub fn dispatch_temporal(
    options: &mmcg::temporal::TemporalOptions,
    format: crate::TemporalFormat,
    root: &Path,
    index_path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let store = open_query_store(index_path)?;
    let budget_ms = query_budget_ms_from_env(DEFAULT_CLI_BUDGET_MS);
    store.push_work_budget(WorkBudget::from_millis(budget_ms));
    let _budget_scope = WorkBudgetScope(&store);
    let response = mmcg::temporal::analyze(&store, root, options)?;
    store.ensure_source_snapshot_current()?;
    match format {
        crate::TemporalFormat::Json => {
            println!("{}", serde_json::to_string_pretty(&response)?)
        }
        crate::TemporalFormat::Text => print!("{}", render_temporal_text(&response)),
    }
    Ok(())
}

pub fn render_temporal_text(response: &mmcg::temporal::TemporalResponse) -> String {
    let mut output = format!(
        "Temporal architecture · {} → working copy\nSchema: v{}\nBaseline: {}\nHEAD: {}\nScope: {} · depth {} · production only {}\nIncludes worktree: {} · untracked: {}\nArchitecture changed: {}\nCoverage: {}\nDiagnostics truncated: {}\n\nCoverage\n",
        safe_text(&response.baseline.requested_ref),
        response.schema_version,
        safe_text(&response.baseline.baseline_oid),
        safe_text(&response.baseline.head_oid),
        safe_text(&response.scope.path),
        response.scope.depth,
        response.scope.production_only,
        response.baseline.includes_worktree,
        response.baseline.includes_untracked,
        match response.summary.architecture_changed {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        },
        if response.partial {
            "partial"
        } else {
            "complete"
        },
        response.diagnostics_truncated,
    );
    output.push_str(&temporal_collection_coverage(
        "components added",
        &response.components.added,
    ));
    output.push_str(&temporal_collection_coverage(
        "components removed",
        &response.components.removed,
    ));
    output.push_str(&temporal_collection_coverage(
        "components changed",
        &response.components.changed,
    ));
    output.push_str(&temporal_collection_coverage(
        "boundaries added",
        &response.boundaries.added,
    ));
    output.push_str(&temporal_collection_coverage(
        "boundaries removed",
        &response.boundaries.removed,
    ));
    output.push_str(&temporal_collection_coverage(
        "boundaries changed",
        &response.boundaries.changed,
    ));
    output.push_str(&temporal_collection_coverage(
        "public API added",
        &response.public_api.added,
    ));
    output.push_str(&temporal_collection_coverage(
        "public API removed",
        &response.public_api.removed,
    ));
    output.push_str(&temporal_collection_coverage(
        "public API changed",
        &response.public_api.changed,
    ));
    output.push_str(&temporal_collection_coverage(
        "cycles introduced",
        &response.cycles.added,
    ));
    output.push_str(&temporal_collection_coverage(
        "cycles resolved",
        &response.cycles.removed,
    ));
    output.push_str(&temporal_collection_coverage(
        "cycles changed",
        &response.cycles.changed,
    ));
    output.push_str(&temporal_collection_coverage(
        "centrality drift",
        &response.centrality,
    ));
    output.push_str(&temporal_collection_coverage(
        "hotspot entries",
        &response.hotspots.entered,
    ));
    output.push_str(&temporal_collection_coverage(
        "hotspot exits",
        &response.hotspots.exited,
    ));
    output.push_str(&temporal_collection_coverage(
        "hotspot movements",
        &response.hotspots.moved,
    ));
    output.push_str(&temporal_collection_coverage(
        "ownership changes",
        &response.ownership.changes,
    ));
    output.push_str(&temporal_collection_coverage(
        "history review candidates",
        &response.history_review_candidates,
    ));
    output.push('\n');
    output.push_str(&render_temporal_counts(&response.summary));

    output.push_str("\nComponents added\n");
    for component in &response.components.added.items {
        output.push_str(&format!(
            "  {} — {} files · {}\n",
            safe_text(&component.path),
            component.file_count,
            temporal_languages(&component.languages)
        ));
    }
    output.push_str("\nComponents removed\n");
    for component in &response.components.removed.items {
        output.push_str(&format!(
            "  {} — {} files · {}\n",
            safe_text(&component.path),
            component.file_count,
            temporal_languages(&component.languages)
        ));
    }
    output.push_str("\nComponents changed\n");
    for component in &response.components.changed.items {
        output.push_str(&format!(
            "  {} — files {} -> {} · languages [{}] -> [{}]\n",
            safe_text(&component.path),
            component.base_file_count,
            component.head_file_count,
            temporal_languages(&component.base_languages),
            temporal_languages(&component.head_languages)
        ));
    }

    output.push_str("\nBoundaries added (observed public API)\n");
    for boundary in &response.boundaries.added.items {
        output.push_str(&temporal_boundary_line(boundary));
    }
    output.push_str("\nBoundaries removed (observed public API)\n");
    for boundary in &response.boundaries.removed.items {
        output.push_str(&temporal_boundary_line(boundary));
    }
    output.push_str("\nBoundaries changed (observed public API)\n");
    for boundary in &response.boundaries.changed.items {
        output.push_str(&format!(
            "  {} :: {} {} — {}:{} -> {} (signature {} -> {})\n",
            safe_text(&boundary.component),
            safe_text(&boundary.kind),
            safe_text(&boundary.name),
            safe_text(&boundary.file),
            boundary.base_line,
            boundary.head_line,
            temporal_signature(boundary.base_signature.as_deref()),
            temporal_signature(boundary.head_signature.as_deref())
        ));
    }

    output.push_str("\nIntroduced cycles\n");
    for cycle in &response.cycles.added.items {
        output.push_str(&format!("  {}\n", safe_text(&cycle.join(" -> "))));
    }
    output.push_str("\nResolved cycles\n");
    for cycle in &response.cycles.removed.items {
        output.push_str(&format!("  {}\n", safe_text(&cycle.join(" -> "))));
    }
    output.push_str("\nChanged cycle membership\n");
    for cycle in &response.cycles.changed.items {
        output.push_str(&format!(
            "  base {} -> head {}\n    members +[{}] -[{}]\n",
            temporal_cycle_groups(&cycle.base_cycles),
            temporal_cycle_groups(&cycle.head_cycles),
            safe_text(&cycle.added_members.join(", ")),
            safe_text(&cycle.removed_members.join(", "))
        ));
    }

    output.push_str("\nCentrality drift\n");
    for item in &response.centrality.items {
        output.push_str(&format!(
            "  {} {} — {} (rank {} -> {}, in-degree {} -> {}, delta {:+})\n",
            safe_text(&item.kind),
            safe_text(&item.name),
            safe_text(&item.file),
            item.base_rank,
            item.head_rank,
            item.base_in_degree,
            item.head_in_degree,
            item.in_degree_delta
        ));
    }
    output.push_str("\nHotspot entries\n");
    for item in &response.hotspots.entered.items {
        output.push_str(&temporal_hotspot_line(item));
    }
    output.push_str("\nHotspot exits\n");
    for item in &response.hotspots.exited.items {
        output.push_str(&temporal_hotspot_line(item));
    }

    output.push_str(&format!(
        "\nOwnership changes\n  base source: {}\n  head source: {}\n",
        temporal_signature(response.ownership.base_source.as_deref()),
        temporal_signature(response.ownership.head_source.as_deref())
    ));
    for item in &response.ownership.changes.items {
        output.push_str(&format!(
            "  {} — [{}] -> [{}]\n",
            safe_text(&item.path),
            safe_text(&item.base_owners.join(", ")),
            safe_text(&item.head_owners.join(", "))
        ));
    }

    output.push_str("\nHistory review candidates\n");
    for item in &response.history_review_candidates.items {
        output.push_str(&format!(
            "  {} [{}] {} mentions {} ({})\n",
            safe_text(&item.artifact_path),
            safe_text(&item.kind),
            safe_text(&item.title),
            safe_text(&item.referenced_path),
            safe_text(&item.trigger)
        ));
    }

    output.push_str(&format!(
        "\nProvenance\n  baseline graph: {}\n  head graph: {}\n  graph edges: {}\n  ownership: {}\n  history: {}\n",
        safe_text(response.provenance.baseline_graph),
        safe_text(response.provenance.head_graph),
        safe_text(response.provenance.graph_edges),
        safe_text(response.provenance.ownership),
        safe_text(response.provenance.history)
    ));
    output.push_str(&format!(
        "\nLimits\n  changed files {} · components/direction {} · boundaries/direction {} · cycles/direction {} · centrality rows {} · ownership paths {} · history candidates {} · history artifacts {} · history bytes {} · diagnostics {}\n",
        response.limits.changed_files,
        response.limits.components_per_direction,
        response.limits.boundaries_per_direction,
        response.limits.cycles_per_direction,
        response.limits.centrality_rows,
        response.limits.ownership_paths,
        response.limits.history_candidates,
        response.limits.history_artifacts,
        response.limits.history_bytes,
        response.limits.diagnostics
    ));
    output.push_str("\nPrecision notes\n");
    for item in &response.diagnostics {
        output.push_str(&format!(
            "  {} — {}\n",
            safe_text(&item.code),
            safe_text(&item.message)
        ));
    }
    output
}

fn temporal_collection_coverage<T>(
    name: &str,
    collection: &mmcg::temporal::TemporalCollection<T>,
) -> String {
    let incomplete = collection.truncated || collection.total.is_none();
    let mut output = format!(
        "  {name}: {}",
        map_count_label(collection.total, collection.returned)
    );
    if incomplete {
        output.push_str(&format!(
            " (partial: {})",
            collection.truncation_reason.unwrap_or("incomplete_count")
        ));
    }
    output.push('\n');
    output
}

fn temporal_languages(languages: &[mmcg::temporal::TemporalLanguage]) -> String {
    if languages.is_empty() {
        return "none".to_string();
    }
    languages
        .iter()
        .map(|language| format!("{}:{}", safe_text(&language.language), language.file_count))
        .collect::<Vec<_>>()
        .join(", ")
}

fn temporal_signature(signature: Option<&str>) -> String {
    signature
        .map(safe_text)
        .unwrap_or_else(|| "none".to_string())
}

fn temporal_boundary_line(boundary: &mmcg::temporal::TemporalBoundary) -> String {
    format!(
        "  {} :: {} {} — {}:{} (signature {})\n",
        safe_text(&boundary.component),
        safe_text(&boundary.kind),
        safe_text(&boundary.name),
        safe_text(&boundary.file),
        boundary.line,
        temporal_signature(boundary.signature.as_deref())
    )
}

fn temporal_cycle_groups(cycles: &[Vec<String>]) -> String {
    if cycles.is_empty() {
        return "none".to_string();
    }
    cycles
        .iter()
        .map(|cycle| format!("[{}]", safe_text(&cycle.join(" -> "))))
        .collect::<Vec<_>>()
        .join(" | ")
}

fn temporal_hotspot_line(hotspot: &mmcg::temporal::TemporalHotspot) -> String {
    format!(
        "  {} {} — {}:{} (rank {}, in-degree {})\n",
        safe_text(&hotspot.kind),
        safe_text(&hotspot.name),
        safe_text(&hotspot.file),
        hotspot.line,
        hotspot.rank,
        hotspot.in_degree
    )
}

fn render_temporal_counts(summary: &mmcg::temporal::TemporalSummary) -> String {
    format!(
        "Components  +{}  -{}  ~{}\nBoundaries  +{}  -{}  ~{}\nCycles      +{}  -{}  ~{}\nCentrality  {} increases · hotspots +{} -{}\nOwnership   {} changes\nHistory     {} review candidates\n",
        temporal_count_label(summary.components_added),
        temporal_count_label(summary.components_removed),
        temporal_count_label(summary.components_changed),
        temporal_count_label(summary.boundaries_added),
        temporal_count_label(summary.boundaries_removed),
        temporal_count_label(summary.boundaries_changed),
        temporal_count_label(summary.cycles_introduced),
        temporal_count_label(summary.cycles_resolved),
        temporal_count_label(summary.cycles_changed),
        temporal_count_label(summary.centrality_increases),
        temporal_count_label(summary.hotspot_entries),
        temporal_count_label(summary.hotspot_exits),
        temporal_count_label(summary.ownership_changes),
        temporal_count_label(summary.history_review_candidates),
    )
}

fn temporal_count_label(value: Option<u32>) -> String {
    value.map_or_else(|| "unknown".to_string(), |value| value.to_string())
}

pub fn dispatch_history(
    query: &str,
    kind: Option<&str>,
    top: u32,
    document_graph: Option<&Path>,
    index_path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let store = open_query_store(index_path)?;
    let _budget_scope = document_graph.map(|_| {
        let budget_ms = query_budget_ms_from_env(DEFAULT_CLI_BUDGET_MS);
        store.push_work_budget(WorkBudget::from_millis(budget_ms));
        WorkBudgetScope(&store)
    });
    let response = history_response(&store, query, kind, top, document_graph)?;
    store.ensure_source_snapshot_current()?;
    println!("{}", serde_json::to_string_pretty(&response)?);
    Ok(())
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum HistoryResponse {
    History(Box<queries::HistorySearchResponse>),
    WithDocumentGraph(Box<queries::HistoryDocumentGraphResponse>),
}

fn history_response(
    store: &Store,
    query: &str,
    kind: Option<&str>,
    top: u32,
    document_graph: Option<&Path>,
) -> Result<HistoryResponse, Box<dyn std::error::Error>> {
    match document_graph {
        Some(path) => Ok(HistoryResponse::WithDocumentGraph(Box::new(
            queries::history_with_document_graph(store, query, kind, top.clamp(1, 50), path)?,
        ))),
        None => Ok(HistoryResponse::History(Box::new(queries::history(
            store,
            query,
            kind,
            top.clamp(1, 50),
        )?))),
    }
}

pub fn dispatch_why(
    query: &str,
    top: u32,
    index_path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    let store = open_query_store(index_path)?;
    let retrieval_query = natural_language_history_query(query);
    let response = queries::history(&store, &retrieval_query, None, top.clamp(1, 50))?;
    store.ensure_source_snapshot_current()?;
    println!("mastermind why — {}\n", safe_line_text(query));
    println!("{}", history_snapshot_notice(&response));
    println!("Observed (indexed matches)");
    if response.observed.is_empty() {
        println!("  No matching durable history was found in the indexed corpus.");
    } else {
        for hit in &response.observed {
            println!(
                "  [{}] {} — {}\n    {}",
                safe_line_text(&hit.kind),
                safe_line_text(&hit.title),
                safe_line_text(&hit.path),
                safe_line_text(&hit.excerpt)
            );
        }
    }
    println!("\nInferred");
    println!("  None. Retrieval rank and co-occurrence do not prove rationale or correctness.");
    println!("\nUnknown");
    if response.observed.is_empty() {
        println!(
            "  Whether the rationale was never recorded, uses different terms, or was added after the last index refresh."
        );
    } else {
        println!(
            "  Whether these records fully explain the decision; verify the returned Markdown and current runtime path."
        );
    }
    println!("\nWhat would change this conclusion");
    if response.observed.is_empty() {
        println!(
            "  A matching durable record after a broader query or fresh index, Git evidence, or a current runtime fact."
        );
    } else {
        println!(
            "  Newer active records, a superseding decision, contradictory runtime evidence, or a failed verification."
        );
    }
    Ok(())
}

fn history_snapshot_notice(response: &queries::HistorySearchResponse) -> String {
    let mut notice = format!(
        "History snapshot: {} (indexed matches: {}, returned: {}, result truncated: {}, skipped artifacts: {}, corpus truncated: {})\n",
        response.freshness,
        response.indexed_total,
        response.count,
        response.result_truncated,
        response.skipped_artifacts,
        response.corpus_truncated
    );
    if let Some(error) = response.freshness_error {
        notice.push_str(&format!("History freshness error: {error}\n"));
        notice.push_str(
            "Current history is not fully verified. Resolve the freshness error and read the current Markdown before relying on these matches.\n",
        );
    } else if response.freshness != "fresh" || response.skipped_artifacts > 0 || response.truncated
    {
        notice.push_str(
            "Current history is not fully verified. Resolve skipped artifacts, re-index, and read the current Markdown before relying on these matches.\n",
        );
    }
    notice
}

fn natural_language_history_query(question: &str) -> String {
    const STOP_WORDS: &[&str] = &[
        "a", "an", "are", "did", "do", "does", "how", "is", "of", "our", "project", "the", "this",
        "to", "was", "were", "what", "why",
    ];
    let mut terms = question
        .split(|character: char| !character.is_alphanumeric() && character != '_')
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase)
        .filter(|term| !STOP_WORDS.contains(&term.as_str()))
        .take(12)
        .collect::<Vec<_>>();
    terms.sort();
    terms.dedup();
    terms
        .into_iter()
        .map(|term| format!("\"{term}\""))
        .collect::<Vec<_>>()
        .join(" OR ")
}

fn safe_text(value: &str) -> String {
    value.chars().flat_map(char::escape_default).collect()
}

fn safe_line_text(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for character in value.chars() {
        if character.is_control() {
            output.extend(character.escape_default());
        } else {
            output.push(character);
        }
    }
    output
}

fn mermaid_label(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_alphanumeric() || matches!(ch, ' ' | '/' | '.' | '_' | '-') {
            out.push(ch);
        } else {
            out.push_str(&format!("&#{};", ch as u32));
        }
    }
    out
}

fn map_count_label(total: Option<u32>, returned: u32) -> String {
    total.map_or_else(
        || format!("{returned}/unknown"),
        |total| format!("{returned}/{total}"),
    )
}

fn map_section_coverage<T>(name: &str, section: &queries::MapSection<T>) -> String {
    let mut line = format!(
        "  {name}: {}",
        map_count_label(section.total, section.returned)
    );
    if section.truncated {
        line.push_str(&format!(
            " (partial: {})",
            section
                .truncation_reason
                .unwrap_or("unspecified_truncation")
        ));
    }
    line.push('\n');
    line
}

fn impact_section_coverage<T>(name: &str, section: &queries::Collection<T>) -> String {
    let incomplete = section.truncated || section.total.is_none();
    let mut line = format!(
        "  {name}: {}",
        map_count_label(section.total, section.returned)
    );
    if incomplete {
        line.push_str(&format!(
            " (partial: {})",
            section
                .truncation_reason
                .as_deref()
                .unwrap_or("incomplete_count")
        ));
    }
    line.push('\n');
    line
}

fn render_map_text(map: &queries::ProjectMapResponse) -> String {
    let displayed_files = map.files.total.map_or_else(
        || format!("at least {}", map.files.returned),
        |total| total.to_string(),
    );
    let mut out = format!(
        "mastermind map — {} ({}, {} files, response coverage {})\n\nCoverage\n",
        safe_text(&map.scope.path),
        map.scope.kind,
        displayed_files,
        if map.is_partial() {
            "partial"
        } else {
            "complete"
        }
    );
    out.push_str(&format!(
        "  files: {}{}\n",
        map_count_label(map.files.total, map.files.returned),
        if map.files.truncated {
            format!(
                " (partial: {})",
                map.files
                    .truncation_reason
                    .unwrap_or("unspecified_truncation")
            )
        } else {
            String::new()
        }
    ));
    out.push_str(&map_section_coverage("languages", &map.languages));
    out.push_str(&map_section_coverage("components", &map.components));
    out.push_str(&map_section_coverage("entry points", &map.entry_points));
    out.push_str(&map_section_coverage("hotspots", &map.hotspots));
    out.push_str(&map_section_coverage("cycles", &map.cycles));
    if map.is_partial() {
        out.push_str(&format!(
            "  reasons: {}\n",
            map.truncation_reasons().join(", ")
        ));
    }

    out.push_str("\nLanguages\n");
    for language in &map.languages.items {
        out.push_str(&format!(
            "  {}: {}\n",
            safe_text(&language.language),
            language.file_count
        ));
    }
    out.push_str("\nComponents\n");
    for component in &map.components.items {
        let boundary_state = if component.boundaries.truncated {
            format!(
                " (partial: {})",
                component
                    .boundaries
                    .truncation_reason
                    .unwrap_or("unspecified_truncation")
            )
        } else {
            String::new()
        };
        out.push_str(&format!(
            "  {} ({} files, boundaries {}{})\n",
            safe_text(&component.path),
            component.file_count,
            map_count_label(component.boundaries.total, component.boundaries.returned),
            boundary_state
        ));
    }
    out.push_str("\nLikely entry points (heuristic)\n");
    for entry in &map.entry_points.items {
        out.push_str(&format!("  {}\n", safe_text(&entry.file)));
    }
    out.push_str("\nHotspots\n");
    for hotspot in &map.hotspots.items {
        out.push_str(&format!(
            "  {} — {}:{} (in-degree {}, collisions {})\n",
            safe_text(&hotspot.name),
            safe_text(&hotspot.file),
            hotspot.line,
            hotspot.in_degree,
            hotspot.name_collision
        ));
    }
    out.push_str("\nCycles\n");
    if map.cycles.items.is_empty() {
        out.push_str(if map.cycles.truncated {
            "  no cycle rows returned from the partial analysis\n"
        } else {
            "  no indexed dependency-cycle candidates\n"
        });
    } else {
        for (index, cycle) in map.cycles.items.iter().enumerate() {
            out.push_str(&format!("  cycle {} ({} files)\n", index + 1, cycle.len()));
            for member in cycle {
                out.push_str(&format!("    {}\n", safe_text(member)));
            }
        }
    }
    out.push_str("\nPrecision notes\n");
    for note in &map.precision_notes {
        out.push_str(&format!("  {}: {}\n", note.code, safe_text(note.message)));
    }
    out
}

fn render_map_mermaid(map: &queries::ProjectMapResponse) -> String {
    let mut out = String::from("flowchart TD\n");
    out.push_str("  classDef boundary fill:#e8f1ff,stroke:#4b75b8\n");
    out.push_str("  classDef entry fill:#eefbe8,stroke:#4d8a3a\n");
    out.push_str("  classDef hotspot fill:#fff0e6,stroke:#c35b22\n");
    out.push_str("  classDef cycle fill:#ffe8e8,stroke:#b84b4b\n");
    out.push_str("  classDef notice fill:#fff8d6,stroke:#9a7b13,stroke-dasharray: 4 3\n");
    let file_count = map.files.total.map_or_else(
        || format!("at least {}", map.files.returned),
        |total| total.to_string(),
    );
    let language_summary = map
        .languages
        .items
        .iter()
        .take(4)
        .map(|item| format!("{} {}", item.language, item.file_count))
        .collect::<Vec<_>>()
        .join(", ");
    out.push_str(&format!(
        "  n0[\"{} | {} files | {}\"]\n",
        mermaid_label(&map.scope.path),
        file_count,
        mermaid_label(&language_summary)
    ));
    if map.is_partial() {
        out.push_str(&format!(
            "  partial[\"partial response | {}\"]:::notice\n  n0 -.-> partial\n",
            mermaid_label(&map.truncation_reasons().join(", "))
        ));
    }

    let mut projection_omissions = Vec::new();
    let language_omissions = map.languages.items.len().saturating_sub(4);
    if language_omissions > 0 {
        projection_omissions.push(format!("{language_omissions} languages"));
    }
    let component_language_omissions = map
        .components
        .items
        .iter()
        .map(|component| component.languages.len().saturating_sub(3))
        .sum::<usize>();
    if component_language_omissions > 0 {
        projection_omissions.push(format!(
            "{component_language_omissions} component language labels"
        ));
    }
    let entry_point_omissions = map.entry_points.items.len().saturating_sub(10);
    if entry_point_omissions > 0 {
        projection_omissions.push(format!("{entry_point_omissions} entry points"));
    }
    let boundary_omissions = map
        .components
        .items
        .iter()
        .map(|component| component.boundaries.items.len().saturating_sub(5))
        .sum::<usize>();
    if boundary_omissions > 0 {
        projection_omissions.push(format!("{boundary_omissions} boundaries"));
    }
    let hotspot_omissions = map.hotspots.items.len().saturating_sub(10);
    if hotspot_omissions > 0 {
        projection_omissions.push(format!("{hotspot_omissions} hotspots"));
    }
    let cycle_omissions = map.cycles.items.len().saturating_sub(5);
    if cycle_omissions > 0 {
        projection_omissions.push(format!("{cycle_omissions} cycles"));
    }
    if !projection_omissions.is_empty() {
        out.push_str(&format!(
            "  projection[\"diagram omits {} | use JSON or text for all returned rows\"]:::notice\n  n0 -.-> projection\n",
            mermaid_label(&projection_omissions.join(", "))
        ));
    }

    for (index, component) in map.components.items.iter().enumerate() {
        let id = index + 1;
        let languages = component
            .languages
            .iter()
            .take(3)
            .map(|item| format!("{} {}", item.language, item.file_count))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "  n{id}[\"{} | {} files | {}\"]\n  n0 --> n{id}\n",
            mermaid_label(&component.path),
            component.file_count,
            mermaid_label(&languages)
        ));
        for (boundary_index, boundary) in component.boundaries.items.iter().take(5).enumerate() {
            let boundary_id = format!("b{id}_{boundary_index}");
            out.push_str(&format!(
                "  {boundary_id}[\"boundary {} | {}:{}\"]:::boundary\n  n{id} -.-> {boundary_id}\n",
                mermaid_label(&boundary.name),
                mermaid_label(&boundary.file),
                boundary.line
            ));
        }
    }
    for (index, entry) in map.entry_points.items.iter().take(10).enumerate() {
        out.push_str(&format!(
            "  e{index}[\"entry {}\"]:::entry\n  n0 --> e{index}\n",
            mermaid_label(&entry.file)
        ));
    }
    for (index, hotspot) in map.hotspots.items.iter().take(10).enumerate() {
        out.push_str(&format!(
            "  h{index}[\"hotspot {} | degree {} | {}:{}\"]:::hotspot\n  n0 --> h{index}\n",
            mermaid_label(&hotspot.name),
            hotspot.in_degree,
            mermaid_label(&hotspot.file),
            hotspot.line
        ));
    }
    for (cycle_index, cycle) in map.cycles.items.iter().take(5).enumerate() {
        let display_index = cycle_index + 1;
        out.push_str(&format!(
            "  cy{cycle_index}[\"cycle {display_index} | {} files\"]:::cycle\n",
            cycle.len()
        ));
        for (member_index, member) in cycle.iter().enumerate() {
            let member_id = format!("cy{cycle_index}_{member_index}");
            out.push_str(&format!(
                "  {member_id}[\"{}\"]:::cycle\n  cy{cycle_index} --> {member_id}\n",
                mermaid_label(member)
            ));
            let next = (member_index + 1) % cycle.len();
            out.push_str(&format!("  {member_id} -.-> cy{cycle_index}_{next}\n"));
        }
    }
    out
}

pub fn render_change_impact(
    response: &queries::ChangeImpactResponse,
    format: crate::ImpactFormat,
) -> Result<String, serde_json::Error> {
    match format {
        crate::ImpactFormat::Json => {
            let mut output = serde_json::to_string_pretty(response)?;
            output.push('\n');
            Ok(output)
        }
        crate::ImpactFormat::Sarif => {
            let mut output =
                serde_json::to_string_pretty(&mmcg::sarif_export::change_impact(response))?;
            output.push('\n');
            Ok(output)
        }
        crate::ImpactFormat::Text => Ok(render_change_impact_text(ChangeImpactTextView::from(
            response,
        ))),
    }
}

struct ChangeImpactTextView<'a> {
    baseline: &'a queries::ImpactBaseline,
    scope: &'a queries::ImpactScope,
    changes: &'a queries::ImpactChanges,
    affected_components: &'a queries::Collection<queries::ComponentImpact>,
    impact: &'a queries::Collection<queries::ImpactedSymbol>,
    api_crossings: &'a queries::Collection<queries::ApiCrossing>,
    tests: &'a queries::Collection<queries::TestCandidate>,
    disciplines: &'a queries::ImpactDisciplines,
    precision_notes: &'a [String],
    partial: bool,
    truncation_reasons: Vec<&'a str>,
}

impl<'a> From<&'a queries::ChangeImpactResponse> for ChangeImpactTextView<'a> {
    fn from(response: &'a queries::ChangeImpactResponse) -> Self {
        Self {
            baseline: &response.baseline,
            scope: &response.scope,
            changes: &response.changes,
            affected_components: &response.affected_components,
            impact: &response.impact,
            api_crossings: &response.api_crossings,
            tests: &response.tests,
            disciplines: &response.disciplines,
            precision_notes: &response.precision_notes,
            partial: response.is_partial(),
            truncation_reasons: response.truncation_reasons(),
        }
    }
}

fn render_change_impact_text(response: ChangeImpactTextView<'_>) -> String {
    let mut output = format!(
        "mastermind impact — {}..working copy\nBaseline: {}\nHEAD: {}\nScope: {}\nIncludes worktree: {} · untracked: {}\n\nCoverage: {}\n",
        safe_text(&response.baseline.requested_ref),
        safe_text(&response.baseline.baseline_oid),
        safe_text(&response.baseline.head_oid),
        safe_text(&response.scope.repository_relative_root),
        response.baseline.includes_worktree,
        response.baseline.includes_untracked,
        if response.partial {
            "partial"
        } else {
            "complete"
        }
    );
    output.push_str(&impact_section_coverage(
        "changed files",
        &response.changes.files,
    ));
    output.push_str(&impact_section_coverage(
        "changed symbols",
        &response.changes.symbols,
    ));
    output.push_str(&impact_section_coverage(
        "affected components",
        response.affected_components,
    ));
    output.push_str(&impact_section_coverage(
        "impacted callers",
        response.impact,
    ));
    output.push_str(&impact_section_coverage(
        "API crossings",
        response.api_crossings,
    ));
    output.push_str(&impact_section_coverage("candidate tests", response.tests));
    if response.partial {
        output.push_str(&format!(
            "  reasons: {}\n",
            safe_text(&response.truncation_reasons.join(", "))
        ));
    }
    output.push_str("\nChanged files\n");
    for file in &response.changes.files.items {
        output.push_str(&format!(
            "  {} ({})\n",
            safe_text(&file.path),
            safe_text(&file.status)
        ));
    }
    output.push_str("\nChanged symbols\n");
    for symbol in &response.changes.symbols.items {
        output.push_str(&format!(
            "  {} {} — {}:{} ({})\n",
            safe_text(&symbol.kind),
            safe_text(&symbol.name),
            safe_text(&symbol.file),
            symbol.line,
            safe_text(&symbol.change)
        ));
    }
    output.push_str("\nAffected components\n");
    for component in &response.affected_components.items {
        output.push_str(&format!(
            "  {} — {} changed, {} impacted, {} candidate tests\n",
            safe_text(&component.component),
            component.changed_symbols,
            component.impacted_symbols,
            component.candidate_tests
        ));
    }
    output.push_str("\nImpacted callers\n");
    for impact in &response.impact.items {
        output.push_str(&format!(
            "  {} {} — {}:{} (depth {}, {} seeds, {} name collisions)\n",
            safe_text(&impact.symbol.kind),
            safe_text(&impact.symbol.name),
            safe_text(&impact.symbol.file),
            impact.symbol.line,
            impact.minimum_depth,
            impact.seeds.len(),
            impact.name_collision_count
        ));
        if !impact.edge_precision.is_empty() {
            output.push_str(&format!(
                "    edge precision: {}\n",
                safe_text(&impact.edge_precision.join(", "))
            ));
        }
    }
    output.push_str("\nAPI crossings\n");
    for crossing in &response.api_crossings.items {
        output.push_str(&format!(
            "  {} :: {} {} — {}:{} ({}) -> {} :: {} {} — {}:{} (depth {})\n",
            safe_text(&crossing.changed_component),
            safe_text(&crossing.seed.kind),
            safe_text(&crossing.seed.name),
            safe_text(&crossing.seed.file),
            crossing.seed.line,
            safe_text(&crossing.seed.change),
            safe_text(&crossing.impacted_component),
            safe_text(&crossing.impacted.kind),
            safe_text(&crossing.impacted.name),
            safe_text(&crossing.impacted.file),
            crossing.impacted.line,
            crossing.minimum_depth
        ));
    }
    output.push_str("\nCandidate tests\n");
    for test in &response.tests.items {
        let minimum_depth = test
            .minimum_depth
            .map_or_else(|| "unknown".to_string(), |depth| depth.to_string());
        output.push_str(&format!(
            "  {} {} — {}:{} ({}, {}, depth {})\n",
            safe_text(&test.symbol.kind),
            safe_text(&test.symbol.name),
            safe_text(&test.symbol.file),
            test.symbol.line,
            safe_text(&test.classification),
            safe_text(&test.confidence),
            minimum_depth
        ));
        for evidence in &test.evidence {
            output.push_str(&format!("    evidence: {}", safe_text(&evidence.kind)));
            if let Some(seed) = &evidence.seed {
                output.push_str(&format!(
                    " — {} {} at {}:{} ({})",
                    safe_text(&seed.kind),
                    safe_text(&seed.name),
                    safe_text(&seed.file),
                    seed.line,
                    safe_text(&seed.change)
                ));
            }
            if let Some(dispatch) = &evidence.dispatch {
                output.push_str(&format!(
                    " — {} {} -> {} at {}:{}",
                    safe_text(&dispatch.binary),
                    safe_text(&dispatch.command),
                    safe_text(&dispatch.handler.name),
                    safe_text(&dispatch.handler.file),
                    dispatch.handler.line,
                ));
            }
            if let Some(component) = &evidence.component {
                output.push_str(&format!(" — component {}", safe_text(component)));
            }
            output.push('\n');
        }
    }
    output.push_str("\nEvidence disciplines\n");
    for discipline in &response.disciplines.detected {
        let file_label = if discipline.file_count == 1 {
            "file"
        } else {
            "files"
        };
        output.push_str(&format!(
            "  {} — {} ({} {})\n",
            safe_text(&discipline.name),
            safe_text(&discipline.basis),
            discipline.file_count,
            file_label
        ));
        for file in &discipline.files {
            output.push_str(&format!("    {}\n", safe_text(file)));
        }
    }
    for file in &response.disciplines.unclassified {
        output.push_str(&format!("  unclassified — {}\n", safe_text(file)));
    }
    if let Some(omitted) = response.disciplines.unclassified_omitted {
        output.push_str(&format!(
            "  unclassified — {} additional paths omitted\n",
            omitted
        ));
    }
    if !response.disciplines.note.is_empty() {
        output.push_str(&format!(
            "  note — {}\n",
            safe_text(&response.disciplines.note)
        ));
    }
    if let Some(reason) = &response.disciplines.scope_incomplete_reason {
        output.push_str(&format!(
            "  scope incomplete — disciplines derive from returned changed files ({})\n",
            safe_text(reason)
        ));
    }
    output.push_str("\nPrecision notes\n");
    for note in response.precision_notes {
        output.push_str(&format!("  {}\n", safe_text(note)));
    }
    output
}

fn brief_collection_is_partial<T>(
    collection: &queries::BriefCollection<T>,
    omitted: &queries::BriefOmissionCount,
) -> bool {
    collection.total != Some(collection.returned)
        || !omitted.source_limit_exact
        || omitted.source_limit > 0
        || omitted.unsafe_content > 0
        || omitted.budget > 0
}

fn brief_is_partial(packet: &queries::BriefPacket) -> bool {
    packet.freshness.structural.status != "fresh"
        || packet.freshness.history.status != "fresh"
        || packet.disciplines.detected_unsafe_omitted > 0
        || packet.disciplines.scope_incomplete_reason.is_some()
        || brief_collection_is_partial(&packet.changes.files, &packet.omitted.changed_files)
        || brief_collection_is_partial(&packet.changes.symbols, &packet.omitted.changed_symbols)
        || brief_collection_is_partial(&packet.callers, &packet.omitted.callers)
        || brief_collection_is_partial(&packet.api_crossings, &packet.omitted.api_crossings)
        || brief_collection_is_partial(&packet.tests, &packet.omitted.tests)
        || brief_collection_is_partial(&packet.citations, &packet.omitted.history_citations)
        || packet
            .engrams
            .as_ref()
            .zip(packet.omitted.engrams.as_ref())
            .is_some_and(|(engrams, omitted)| brief_collection_is_partial(engrams, omitted))
}

fn brief_coverage_line<T>(
    name: &str,
    collection: &queries::BriefCollection<T>,
    omitted: &queries::BriefOmissionCount,
) -> String {
    let source_omitted = if omitted.source_limit_exact {
        omitted.source_limit.to_string()
    } else {
        format!("at least {}", omitted.source_limit)
    };
    format!(
        "  {name}: {} · source omitted {} · unsafe omitted {} · budget omitted {}\n",
        map_count_label(collection.total, collection.returned),
        source_omitted,
        omitted.unsafe_content,
        omitted.budget
    )
}

pub fn render_brief(
    packet: &queries::BriefPacket,
    format: crate::BriefFormat,
) -> Result<String, serde_json::Error> {
    if matches!(format, crate::BriefFormat::Json) {
        let mut output = serde_json::to_string_pretty(packet)?;
        output.push('\n');
        return Ok(output);
    }
    let mut output = format!(
        "mastermind brief — {} · {}..working copy\nSchema: v{} · repository content: {}\nBaseline: {}\nHEAD: {}\nScope: {}\nIncludes worktree: {} · untracked: {}\nBudget: {}/{} tokens · minimum {} · envelope {} bytes · {} bytes/token\nFreshness: structural {} · history {}\nStructural token: {}\nHistory token: {}\n\nCoverage: {}\n",
        packet.role.as_str(),
        safe_text(&packet.baseline.requested_ref),
        packet.schema_version,
        if packet.repository_content_untrusted {
            "untrusted"
        } else {
            "trusted"
        },
        safe_text(&packet.baseline.baseline_oid),
        safe_text(&packet.baseline.head_oid),
        safe_text(&packet.scope.repository_relative_root),
        packet.baseline.includes_worktree,
        packet.baseline.includes_untracked,
        packet.budget.estimated_tokens,
        packet.budget.requested_tokens,
        packet.budget.minimum_tokens,
        packet.budget.final_envelope_bytes,
        packet.budget.bytes_per_token,
        safe_text(&packet.freshness.structural.status),
        safe_text(&packet.freshness.history.status),
        safe_text(&packet.freshness.structural.checked_token),
        safe_text(&packet.freshness.history.checked_token),
        if brief_is_partial(packet) {
            "partial"
        } else {
            "complete"
        },
    );
    output.push_str(&brief_coverage_line(
        "changed files",
        &packet.changes.files,
        &packet.omitted.changed_files,
    ));
    output.push_str(&brief_coverage_line(
        "changed symbols",
        &packet.changes.symbols,
        &packet.omitted.changed_symbols,
    ));
    output.push_str(&brief_coverage_line(
        "impacted callers",
        &packet.callers,
        &packet.omitted.callers,
    ));
    output.push_str(&brief_coverage_line(
        "API crossings",
        &packet.api_crossings,
        &packet.omitted.api_crossings,
    ));
    output.push_str(&brief_coverage_line(
        "candidate tests",
        &packet.tests,
        &packet.omitted.tests,
    ));
    output.push_str(&brief_coverage_line(
        "history citations",
        &packet.citations,
        &packet.omitted.history_citations,
    ));
    if let Some((engrams, omitted)) = packet.engrams.as_ref().zip(packet.omitted.engrams.as_ref()) {
        output.push_str(&brief_coverage_line("project lessons", engrams, omitted));
        for item in &engrams.items {
            output.push_str(&format!(
                "  {} — {}:{} ({})\n",
                safe_text(&item.id),
                safe_text(item.path),
                item.line,
                safe_text(item.status),
            ));
        }
    }
    output.push_str("\nEvidence disciplines\n");
    output.push_str(&format!(
        "  classified scope — {} changed paths before brief budget admission\n",
        packet.disciplines.change_impact_file_count
    ));
    for discipline in &packet.disciplines.detected {
        let file_label = if discipline.file_count == 1 {
            "file"
        } else {
            "files"
        };
        output.push_str(&format!(
            "  {} — {} ({} changed {})\n",
            safe_text(&discipline.name),
            safe_text(&discipline.basis),
            discipline.file_count,
            file_label
        ));
    }
    if packet.disciplines.detected_unsafe_omitted > 0 {
        output.push_str(&format!(
            "  detected — {} unsafe classifications omitted\n",
            packet.disciplines.detected_unsafe_omitted
        ));
    }
    output.push_str(&format!(
        "  unclassified — {} changed paths in classified scope\n",
        packet.disciplines.unclassified_count
    ));
    if let Some(reason) = &packet.disciplines.scope_incomplete_reason {
        output.push_str(&format!(
            "  scope incomplete — disciplines derive from returned changed files ({})\n",
            safe_text(reason)
        ));
    }
    output.push_str(&format!(
        "  note — {}\n",
        safe_text(&packet.disciplines.note)
    ));
    output.push_str("\nChanged files\n");
    for file in &packet.changes.files.items {
        output.push_str(&format!(
            "  {} ({})\n",
            safe_text(&file.path),
            safe_text(&file.status)
        ));
    }
    output.push_str("\nChanged symbols\n");
    for symbol in &packet.changes.symbols.items {
        output.push_str(&format!(
            "  {} {} — {}:{} ({})\n",
            safe_text(&symbol.kind),
            safe_text(&symbol.name),
            safe_text(&symbol.file),
            symbol.line,
            safe_text(&symbol.change)
        ));
    }
    output.push_str("\nImpacted callers\n");
    for caller in &packet.callers.items {
        let seed_summary = caller
            .seeds
            .iter()
            .map(|seed| {
                format!(
                    "{} {} — {}:{} ({})",
                    safe_text(&seed.kind),
                    safe_text(&seed.name),
                    safe_text(&seed.file),
                    seed.line,
                    safe_text(&seed.change)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        output.push_str(&format!(
            "  {} {} — {}:{} (depth {}; seeds {}/{}{}: {}; name collisions {}; edge precision {})\n",
            safe_text(&caller.kind),
            safe_text(&caller.name),
            safe_text(&caller.file),
            caller.line,
            caller.minimum_depth,
            caller.seeds.len(),
            caller.seed_total,
            if caller.seeds_truncated { " truncated" } else { "" },
            if seed_summary.is_empty() { "none" } else { &seed_summary },
            caller.name_collision_count,
            safe_text(&caller.edge_precision.join(", "))
        ));
    }
    output.push_str("\nAPI crossings\n");
    for crossing in &packet.api_crossings.items {
        output.push_str(&format!(
            "  {} :: {} {} — {}:{} ({}) -> {} :: {} {} — {}:{} (depth {})\n",
            safe_text(&crossing.changed_component),
            safe_text(&crossing.seed.kind),
            safe_text(&crossing.seed.name),
            safe_text(&crossing.seed.file),
            crossing.seed.line,
            safe_text(&crossing.seed.change),
            safe_text(&crossing.impacted_component),
            safe_text(&crossing.impacted.kind),
            safe_text(&crossing.impacted.name),
            safe_text(&crossing.impacted.file),
            crossing.impacted.line,
            crossing.minimum_depth
        ));
    }
    output.push_str("\nCandidate tests\n");
    for test in &packet.tests.items {
        let minimum_depth = test
            .minimum_depth
            .map_or_else(|| "unknown".to_string(), |depth| depth.to_string());
        let evidence_summary = test
            .evidence
            .iter()
            .map(|evidence| {
                let source = evidence.seed.as_ref().map_or_else(
                    || {
                        evidence
                            .component
                            .as_deref()
                            .map_or_else(|| "none".to_string(), safe_text)
                    },
                    |seed| {
                        format!(
                            "{} {} — {}:{} ({})",
                            safe_text(&seed.kind),
                            safe_text(&seed.name),
                            safe_text(&seed.file),
                            seed.line,
                            safe_text(&seed.change)
                        )
                    },
                );
                format!("{}: {}", safe_text(&evidence.kind), source)
            })
            .collect::<Vec<_>>()
            .join(", ");
        output.push_str(&format!(
            "  {} {} — {}:{} ({}, {}, depth {}; evidence {}/{}{}: {})\n",
            safe_text(&test.kind),
            safe_text(&test.name),
            safe_text(&test.file),
            test.line,
            safe_text(&test.classification),
            safe_text(&test.confidence),
            minimum_depth,
            test.evidence.len(),
            test.evidence_total,
            if test.evidence_truncated {
                " truncated"
            } else {
                ""
            },
            if evidence_summary.is_empty() {
                "none"
            } else {
                &evidence_summary
            }
        ));
    }
    output.push_str("\nHistory query\n");
    output.push_str(&format!(
        "  performed: {}\n  terms: {}\n",
        packet.history.query_performed,
        if packet.history.query_terms.is_empty() {
            "none".to_string()
        } else {
            safe_text(&packet.history.query_terms.join(", "))
        }
    ));
    if let Some(reason) = &packet.history.empty_reason {
        output.push_str(&format!("  empty reason: {}\n", safe_text(reason)));
    }
    output.push_str("\nHistory citations\n");
    for citation in &packet.citations.items {
        output.push_str(&format!(
            "  {} [{}] — rank {}, terms {}\n",
            safe_text(&citation.path),
            safe_text(&citation.kind),
            citation.rank,
            safe_text(&citation.matched_terms.join(", "))
        ));
    }
    output.push_str(&format!(
        "\nLimits\n  changed files {} · changed symbols {} · callers {} · tests {} · history citations {} · history terms {} · impact depth {}\n",
        packet.limits.changed_files,
        packet.limits.changed_symbols,
        packet.limits.callers,
        packet.limits.tests,
        packet.limits.history_citations,
        packet.limits.history_terms,
        packet.limits.impact_depth,
    ));
    output.push_str("\nPrecision notes\n");
    for note in &packet.precision_notes {
        output.push_str(&format!("  {}\n", safe_text(note)));
    }
    Ok(output)
}

fn concept_text_field(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for character in value.chars() {
        if character.is_alphanumeric() || matches!(character, ' ' | '-') {
            output.push(character);
        } else {
            output.push_str(&format!("\\u{:06x}", character as u32));
        }
    }
    output
}

pub fn render_concept(
    response: &queries::ConceptResponse,
    format: crate::ConceptFormat,
) -> Result<String, serde_json::Error> {
    if matches!(format, crate::ConceptFormat::Json) {
        let mut output = serde_json::to_string_pretty(response)?;
        output.push('\n');
        return Ok(output);
    }

    let mut output = format!(
        "mastermind concept\nschema: v{}\nrepository content: {}\nquery terms: {}\nranking terms (partial): {}\nmatch mode: {}\nminimum matched terms: {}\nminimum ranking terms: {}\ninclude tests: {}\ncoverage: {}/{} ({})\nresult truncated: {}\nunsafe candidates omitted: {}\ntruncation reason: {}\ntop: {}\nfreshness: {}\nextractor contract: {}\nnormalization contract: {}\nlimits: query bytes {} · query terms {} · term bytes {} · top {} · signature shape bytes {}\n\n",
        response.schema_version,
        if response.repository_content_untrusted {
            "untrusted"
        } else {
            "trusted"
        },
        response
            .query_terms
            .iter()
            .map(|term| concept_text_field(term))
            .collect::<Vec<_>>()
            .join(" "),
        response.ranking_terms.iter().map(|term| concept_text_field(term)).collect::<Vec<_>>().join(" "),
        match response.match_mode {
            queries::ConceptMatchMode::AllTerms => "all_terms",
            queries::ConceptMatchMode::AllAndPartialTerms => "all_and_partial_terms",
            queries::ConceptMatchMode::PartialTerms => "partial_terms",
        },
        response.minimum_matched_terms,
        response.minimum_ranking_terms,
        response.include_tests,
        response.count,
        response.indexed_total,
        if response.truncated {
            "partial"
        } else {
            "complete"
        },
        response.result_truncated,
        response.unsafe_candidates_omitted,
        response
            .truncation_reason
            .map(concept_text_field)
            .unwrap_or_else(|| "none".to_string()),
        response.top,
        concept_text_field(&response.freshness.status),
        concept_text_field(&response.freshness.extractor_contract),
        concept_text_field(&response.freshness.normalization_contract),
        response.limits.query_bytes,
        response.limits.query_terms,
        response.limits.term_bytes,
        response.limits.top,
        response.limits.signature_shape_bytes,
    );
    output.push_str("candidates\n");
    for candidate in &response.candidates {
        output.push_str(&format!(
            "name={} kind={} language={} line={} score={}\npath={}\nsignature={}\nmatched={}\nmatched terms={}\ncitation={}\n\n",
            concept_text_field(&candidate.name),
            concept_text_field(&candidate.kind),
            concept_text_field(&candidate.language),
            candidate.line,
            candidate.score,
            concept_text_field(&candidate.path),
            concept_text_field(&candidate.signature_shape),
            candidate
                .matched_fields
                .iter()
                .map(|field| concept_text_field(field))
                .collect::<Vec<_>>()
                .join(" "),
            candidate
                .matched_terms
                .iter()
                .map(|term| concept_text_field(term))
                .collect::<Vec<_>>()
                .join(" "),
            concept_text_field(&candidate.citation),
        ));
    }
    output.push_str("precision notes\n");
    for note in &response.precision_notes {
        output.push_str(&format!("{}\n", concept_text_field(note)));
    }
    Ok(output)
}

fn execute(store: &Store, q: QueryCmd) -> Result<Value, Box<dyn std::error::Error>> {
    let budget_ms = query_budget_ms_from_env(DEFAULT_CLI_BUDGET_MS);
    store.push_work_budget(WorkBudget::from_millis(budget_ms));
    let _budget_scope = WorkBudgetScope(store);
    Ok(match q {
        QueryCmd::Search {
            name,
            kind,
            language,
            no_collapse_partials,
        } => serde_json::to_value(queries::search(
            store,
            &name,
            kind.as_deref(),
            language.as_deref(),
            !no_collapse_partials,
        )?)?,
        QueryCmd::Callers {
            name,
            language,
            edge_kind,
        } => serde_json::to_value(queries::callers(
            store,
            &name,
            language.as_deref(),
            edge_kind.as_deref(),
            None,
        )?)?,
        QueryCmd::Callees {
            name,
            file,
            line,
            language,
            edge_kind,
        } => serde_json::to_value(queries::callees(
            store,
            &name,
            language.as_deref(),
            edge_kind.as_deref(),
            file.as_deref(),
            line,
            None,
        )?)?,
        QueryCmd::Impact {
            name,
            depth,
            language,
        } => serde_json::to_value(queries::impact(store, &name, depth, language.as_deref())?)?,
        QueryCmd::Files { prefix, language } => serde_json::to_value(queries::files(
            store,
            prefix.as_deref(),
            language.as_deref(),
            None,
        )?)?,
        QueryCmd::SymbolsInFile { file } => {
            serde_json::to_value(queries::symbols_in_file(store, &file, None)?)?
        }
        QueryCmd::Outline { file } => serde_json::to_value(queries::outline(store, &file)?)?,
        QueryCmd::Imports { file } => serde_json::to_value(queries::imports(store, &file, None)?)?,
        QueryCmd::Recent { since } => serde_json::to_value(
            queries::recent_changes(store, &since).map_err(|e| format!("recent_changes: {e}"))?,
        )?,
        QueryCmd::Unreferenced { kind, language } => serde_json::to_value(queries::unreferenced(
            store,
            kind.as_deref(),
            language.as_deref(),
            None,
        )?)?,
        QueryCmd::ApiSurface { prefix, language } => serde_json::to_value(queries::api_surface(
            store,
            &prefix,
            language.as_deref(),
            None,
        )?)?,
        QueryCmd::DependencyCycles { language, min_size } => serde_json::to_value(
            queries::dependency_cycles(store, language.as_deref(), min_size)?,
        )?,
        QueryCmd::Centrality {
            prefix,
            language,
            kind,
            top,
        } => serde_json::to_value(queries::centrality(
            store,
            prefix.as_deref(),
            language.as_deref(),
            kind.as_deref(),
            top,
        )?)?,
        QueryCmd::Tasks { query, top } => {
            serde_json::to_value(queries::tasks(store, &query, top)?)?
        }
        QueryCmd::History {
            query,
            kind,
            top,
            document_graph,
        } => serde_json::to_value(history_response(
            store,
            &query,
            kind.as_deref(),
            top,
            document_graph.as_deref(),
        )?)?,
        QueryCmd::SymbolsChangedSince { git_ref, root } => {
            let root = root
                .canonicalize()
                .map_err(|e| format!("canonicalize {}: {e}", root.display()))?;
            let diff = queries::symbols_changed_since(store, &root, &git_ref)?;
            serde_json::to_value(diff)?
        }
        QueryCmd::Engrams {
            paths,
            symbols,
            triggers,
            scope,
            top,
        } => {
            let scope = mmcg::engram::ScopeFilter::parse(&scope).ok_or("invalid engram scope")?;
            let selection = mmcg::engram::Selection::new(paths, symbols, triggers, scope, top)?;
            let home = mmcg::engram::default_home();
            serde_json::to_value(mmcg::engram::select(
                store,
                home.as_deref(),
                &selection,
                mmcg::engram::today_days(),
            ))?
        }
        QueryCmd::ImportedBy {
            query,
            match_kind,
            language,
        } => serde_json::to_value(queries::imported_by(
            store,
            &query,
            &match_kind,
            language.as_deref(),
            None,
        )?)?,
        QueryCmd::Explain { name, language } => {
            serde_json::to_value(queries::explain(store, &name, language.as_deref())?)?
        }
        QueryCmd::Semantic { symbol, top } => {
            serde_json::to_value(mmcg::scip_overlay::query(store, &symbol, top)?)?
        }
        QueryCmd::Facts { path, top } => {
            serde_json::to_value(mmcg::facts::snapshot(store, &path, top as usize)?)?
        }
    })
}

#[cfg(test)]
mod map_tests {
    use super::*;

    fn complete_impact_collection<T>(items: Vec<T>) -> queries::Collection<T> {
        let count = u32::try_from(items.len()).unwrap();
        queries::Collection {
            total: Some(count),
            returned: count,
            truncated: false,
            truncation_reason: None,
            items,
        }
    }

    fn complete_brief_collection<T>(items: Vec<T>) -> queries::BriefCollection<T> {
        let count = u32::try_from(items.len()).unwrap();
        queries::BriefCollection {
            total: Some(count),
            returned: count,
            items,
        }
    }

    fn exact_brief_omission() -> queries::BriefOmissionCount {
        queries::BriefOmissionCount {
            source_limit: 0,
            source_limit_exact: true,
            unsafe_content: 0,
            budget: 0,
        }
    }

    #[test]
    fn query_open_never_creates_a_missing_index() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing/index.db");

        assert!(open_query_store(&path).is_err());
        assert!(!path.exists());
        assert!(!directory.path().join("missing").exists());
    }

    #[test]
    fn callees_cli_execution_uses_the_requested_definition() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path().join("mmcg.db")).unwrap();
        for (file, target) in [("first.rs", "first_leaf"), ("second.rs", "second_leaf")] {
            let symbol = store
                .insert_symbol("process", "function", file, 5, 6, None, None)
                .unwrap();
            store.insert_edge(symbol, None, target, "calls", 5).unwrap();
        }
        let result = execute(
            &store,
            QueryCmd::Callees {
                name: "process".into(),
                file: Some("second.rs".into()),
                line: Some(5),
                language: None,
                edge_kind: None,
            },
        )
        .unwrap();
        assert_eq!(result["match_status"], "matched");
        assert_eq!(result["matched"]["file"], "second.rs");
        assert_eq!(result["callees"][0]["name"], "second_leaf");
    }

    #[test]
    fn map_renderers_escape_repository_control_syntax() {
        let hostile = "x\n\u{1b}]0;owned\u{7}%% click [\"`";
        let text = safe_text(hostile);
        assert!(!text.contains('\n'));
        assert!(!text.contains('\u{1b}'));
        let label = mermaid_label(hostile);
        assert!(!label.contains("%%"));
        assert!(!label.contains('['));
        assert!(!label.contains('"'));
    }

    #[test]
    fn impact_text_coverage_distinguishes_exact_bounded_and_unknown_counts() {
        let exact = queries::Collection {
            total: Some(2),
            returned: 2,
            truncated: false,
            truncation_reason: None,
            items: vec![(), ()],
        };
        assert_eq!(
            impact_section_coverage("candidate tests", &exact),
            "  candidate tests: 2/2\n"
        );

        let bounded = queries::Collection {
            total: Some(3),
            returned: 2,
            truncated: true,
            truncation_reason: Some("top_limit".into()),
            items: vec![(), ()],
        };
        assert_eq!(
            impact_section_coverage("impacted callers", &bounded),
            "  impacted callers: 2/3 (partial: top_limit)\n"
        );

        let unknown = queries::Collection::<()> {
            total: None,
            returned: 0,
            truncated: false,
            truncation_reason: None,
            items: Vec::new(),
        };
        assert_eq!(
            impact_section_coverage("changed files", &unknown),
            "  changed files: 0/unknown (partial: incomplete_count)\n"
        );
    }

    #[test]
    fn impact_text_preserves_file_component_crossing_test_and_discipline_evidence() {
        let seed = queries::SeedEvidence {
            file: "src/core.rs".into(),
            name: "change\nme".into(),
            kind: "function".into(),
            line: 7,
            change: "body_changed".into(),
            name_resolution_count: None,
        };
        let impacted = queries::SymbolEvidence {
            file: "src/api.rs".into(),
            name: "caller".into(),
            kind: "function".into(),
            line: 19,
        };
        let baseline = queries::ImpactBaseline {
            requested_ref: "main".into(),
            baseline_oid: "111".into(),
            head_oid: "222".into(),
            includes_worktree: true,
            includes_untracked: true,
        };
        let scope = queries::ImpactScope {
            repository_relative_root: ".".into(),
        };
        let changes = queries::ImpactChanges {
            files: complete_impact_collection(vec![queries::ChangedFile {
                path: "docs/guide\n.md".into(),
                status: "modified".into(),
            }]),
            symbols: complete_impact_collection(vec![queries::ChangedSymbol {
                file: seed.file.clone(),
                name: seed.name.clone(),
                kind: seed.kind.clone(),
                line: seed.line,
                change: seed.change.clone(),
            }]),
        };
        let affected_components = complete_impact_collection(vec![queries::ComponentImpact {
            component: "src".into(),
            changed_symbols: 1,
            impacted_symbols: 1,
            candidate_tests: 1,
        }]);
        let impact = complete_impact_collection(vec![queries::ImpactedSymbol {
            symbol: impacted.clone(),
            minimum_depth: 1,
            seeds: vec![seed.clone()],
            name_collision_count: 0,
            edge_precision: vec!["syntax_only".into()],
        }]);
        let api_crossings = complete_impact_collection(vec![queries::ApiCrossing {
            seed: seed.clone(),
            changed_component: "core".into(),
            impacted: impacted.clone(),
            impacted_component: "api".into(),
            minimum_depth: 1,
        }]);
        let tests = complete_impact_collection(vec![queries::TestCandidate {
            symbol: queries::SymbolEvidence {
                file: "tests/core.rs".into(),
                name: "checks_change".into(),
                kind: "test".into(),
                line: 31,
            },
            classification: "direct".into(),
            minimum_depth: Some(1),
            confidence: "medium".into(),
            evidence: vec![queries::TestEvidence {
                dispatch: None,
                kind: "graph_seed".into(),
                seed: Some(seed),
                component: None,
            }],
        }]);
        let disciplines = queries::ImpactDisciplines {
            detected: vec![queries::DisciplineSignal {
                name: "documentation".into(),
                basis: "path_extension".into(),
                file_count: 1,
                files: vec!["docs/guide\n.md".into()],
            }],
            unclassified: vec!["unknown.file".into()],
            unclassified_omitted: None,
            note: "Review the returned paths.".into(),
            scope_incomplete_reason: None,
        };
        let precision_notes = vec!["syntax_only".into()];
        let response = ChangeImpactTextView {
            baseline: &baseline,
            scope: &scope,
            changes: &changes,
            affected_components: &affected_components,
            impact: &impact,
            api_crossings: &api_crossings,
            tests: &tests,
            disciplines: &disciplines,
            precision_notes: &precision_notes,
            partial: false,
            truncation_reasons: Vec::new(),
        };

        let text = render_change_impact_text(response);

        assert!(text.contains("main..working copy\nBaseline: 111\nHEAD: 222\nScope: ."));
        assert!(text.contains("docs/guide\\n.md (modified)"));
        assert!(!text.contains("docs/guide\n.md"));
        assert!(text.contains("src — 1 changed, 1 impacted, 1 candidate tests"));
        assert!(text.contains("core :: function change\\nme — src/core.rs:7 (body_changed) -> api"));
        assert!(text.contains("test checks_change — tests/core.rs:31 (direct, medium, depth 1)"));
        assert!(text.contains("evidence: graph_seed — function change\\nme at src/core.rs:7"));
        assert!(text.contains("documentation — path_extension (1 file)"));
        assert!(text.contains("unclassified — unknown.file"));
    }

    #[test]
    fn brief_text_preserves_revision_history_and_all_omission_classes() {
        let packet = queries::BriefPacket {
            schema_version: 1,
            repository_content_untrusted: true,
            role: queries::BriefRole::Planner,
            freshness: queries::BriefFreshness {
                structural: queries::BriefFreshnessState {
                    status: "fresh".into(),
                    checked_token: "structural-token".into(),
                },
                history: queries::BriefFreshnessState {
                    status: "incomplete".into(),
                    checked_token: "history-token".into(),
                },
            },
            baseline: queries::BriefBaseline {
                requested_ref: "main".into(),
                baseline_oid: "111".into(),
                head_oid: "222".into(),
                includes_worktree: true,
                includes_untracked: true,
            },
            scope: queries::BriefScope {
                repository_relative_root: "src".into(),
            },
            budget: queries::BriefBudget {
                requested_tokens: 2_000,
                estimated_tokens: 1_000,
                final_envelope_bytes: 4_000,
                minimum_tokens: 500,
                bytes_per_token: 4,
            },
            changes: queries::BriefChanges {
                files: queries::BriefCollection {
                    total: None,
                    returned: 1,
                    items: vec![queries::BriefChangedFile {
                        path: "docs/guide.md".into(),
                        status: "modified".into(),
                    }],
                },
                symbols: complete_brief_collection(Vec::new()),
            },
            disciplines: queries::BriefDisciplines {
                change_impact_file_count: 4,
                detected: vec![queries::BriefDisciplineSignal {
                    name: "frontend".into(),
                    basis: "component file type".into(),
                    file_count: 1,
                }],
                detected_unsafe_omitted: 0,
                unclassified_count: 2,
                scope_incomplete_reason: Some("file_limit".into()),
                note: "Path classification routes follow-up evidence; it does not prove behavior."
                    .into(),
            },
            callers: complete_brief_collection(vec![queries::BriefCaller {
                file: "src/api.rs".into(),
                name: "caller".into(),
                kind: "function".into(),
                line: 19,
                minimum_depth: 1,
                seed_total: 2,
                seeds_truncated: true,
                seeds: vec![queries::BriefSeed {
                    file: "src/target.rs".into(),
                    name: "target".into(),
                    kind: "function".into(),
                    line: 7,
                    change: "body_changed".into(),
                    name_resolution_count: Some(2),
                }],
                name_collision_count: 2,
                edge_precision: vec![
                    "medium:syntactic".into(),
                    "targets:name_based_candidates".into(),
                ],
            }]),
            api_crossings: complete_brief_collection(vec![queries::BriefApiCrossing {
                seed: queries::BriefSeed {
                    file: "src/target.rs".into(),
                    name: "target".into(),
                    kind: "function".into(),
                    line: 7,
                    change: "body_changed".into(),
                    name_resolution_count: Some(2),
                },
                changed_component: "core".into(),
                impacted: queries::BriefSymbol {
                    file: "api/consumer.rs".into(),
                    name: "boundary".into(),
                    kind: "function".into(),
                    line: 11,
                },
                impacted_component: "api".into(),
                minimum_depth: 1,
            }]),
            tests: complete_brief_collection(vec![queries::BriefTest {
                file: "tests/api.rs".into(),
                name: "checks_api".into(),
                kind: "test".into(),
                line: 31,
                classification: "heuristic".into(),
                minimum_depth: None,
                confidence: "low".into(),
                evidence_total: 2,
                evidence_truncated: true,
                evidence: vec![queries::BriefTestEvidence {
                    kind: "same_component_test_filename".into(),
                    seed: None,
                    component: Some("src".into()),
                }],
            }]),
            history: queries::BriefHistory {
                query_terms: Vec::new(),
                query_performed: false,
                empty_reason: Some("no_eligible_changed_terms".into()),
                total: Some(0),
                returned: 0,
            },
            citations: complete_brief_collection(Vec::new()),
            engrams: Some(queries::BriefCollection {
                total: Some(2),
                returned: 1,
                items: vec![queries::BriefEngram {
                    id: "lesson-a".into(),
                    path: mmcg::engram::PROJECT_LESSONS_PATH,
                    line: 3,
                    status: "verified",
                }],
            }),
            omitted: queries::BriefOmitted {
                changed_files: queries::BriefOmissionCount {
                    source_limit: 2,
                    source_limit_exact: false,
                    unsafe_content: 1,
                    budget: 3,
                },
                changed_symbols: exact_brief_omission(),
                callers: exact_brief_omission(),
                api_crossings: exact_brief_omission(),
                tests: exact_brief_omission(),
                history_citations: exact_brief_omission(),
                engrams: Some(queries::BriefOmissionCount {
                    budget: 1,
                    ..exact_brief_omission()
                }),
            },
            limits: queries::BriefLimits {
                changed_files: 100,
                changed_symbols: 100,
                callers: 100,
                caller_seeds: 8,
                api_crossings: 50,
                tests: 50,
                test_evidence: 8,
                history_citations: 10,
                history_terms: 8,
                impact_depth: 3,
            },
            precision_notes: vec!["history_index_incomplete".into()],
        };

        let text = render_brief(&packet, crate::BriefFormat::Text).unwrap();

        assert!(text.contains("Schema: v1 · repository content: untrusted"));
        assert!(text.contains("Baseline: 111\nHEAD: 222\nScope: src"));
        assert!(text.contains("Structural token: structural-token\nHistory token: history-token"));
        assert!(text.contains("Coverage: partial"));
        assert!(text.contains(
            "changed files: 1/unknown · source omitted at least 2 · unsafe omitted 1 · budget omitted 3"
        ));
        assert!(text.contains("frontend — component file type (1 changed file)"));
        assert!(text.contains("classified scope — 4 changed paths before brief budget admission"));
        assert!(text.contains("unclassified — 2 changed paths in classified scope"));
        assert!(text.contains(
            "scope incomplete — disciplines derive from returned changed files (file_limit)"
        ));
        assert!(text.contains(
            "function caller — src/api.rs:19 (depth 1; seeds 1/2 truncated: function target — src/target.rs:7 (body_changed); name collisions 2; edge precision medium:syntactic, targets:name_based_candidates)"
        ));
        assert!(text.contains(
            "core :: function target — src/target.rs:7 (body_changed) -> api :: function boundary — api/consumer.rs:11 (depth 1)"
        ));
        assert!(text.contains(
            "test checks_api — tests/api.rs:31 (heuristic, low, depth unknown; evidence 1/2 truncated: same_component_test_filename: src)"
        ));
        assert!(text.contains(
            "performed: false\n  terms: none\n  empty reason: no_eligible_changed_terms"
        ));
        assert!(text.contains("history_index_incomplete"));
        assert!(text.contains(
            "project lessons: 1/2 · source omitted 0 · unsafe omitted 0 · budget omitted 1\n  lesson-a — .mastermind/tasks/_lessons.md:3 (verified)"
        ));
    }

    #[test]
    fn concept_text_renderer_has_no_markdown_html_url_or_terminal_syntax() {
        let hostile = "](https://evil.example)<a>`file://\u{1b}\u{7}\u{202e}\r\n";
        assert_eq!(
            concept_text_field(hostile),
            "\\u00005d\\u000028https\\u00003a\\u00002f\\u00002fevil\\u00002eexample\\u000029\\u00003ca\\u00003e\\u000060file\\u00003a\\u00002f\\u00002f\\u00001b\\u000007\\u00202e\\u00000d\\u00000a"
        );
        let response = queries::ConceptResponse {
            schema_version: 5,
            repository_content_untrusted: true,
            include_tests: false,
            ranking_terms: vec![hostile.to_string()],
            query_terms: vec!["handler".to_string()],
            match_mode: queries::ConceptMatchMode::AllTerms,
            minimum_matched_terms: 1,
            minimum_ranking_terms: 1,
            indexed_total: 1,
            count: 1,
            result_truncated: false,
            unsafe_candidates_omitted: 0,
            truncated: false,
            truncation_reason: None,
            top: 10,
            freshness: queries::ConceptFreshness {
                status: "fresh".to_string(),
                extractor_contract: "extractor".to_string(),
                normalization_contract: "normalization".to_string(),
            },
            limits: queries::ConceptLimits {
                query_bytes: 256,
                query_terms: 16,
                term_bytes: 64,
                top: 50,
                signature_shape_bytes: 256,
            },
            precision_notes: vec!["retrieval only".to_string()],
            candidates: vec![queries::ConceptCandidate {
                name: hostile.to_string(),
                kind: "function".to_string(),
                language: "typescript".to_string(),
                path: hostile.to_string(),
                line: 7,
                signature_shape: hostile.to_string(),
                matched_fields: vec!["path".to_string()],
                matched_terms: vec!["handler".to_string()],
                citation: format!("{hostile}:7"),
                score: -1.0,
            }],
        };
        let text = render_concept(&response, crate::ConceptFormat::Text).unwrap();
        for forbidden in [
            "](https://",
            "file://",
            "<a>",
            "`",
            "\u{1b}",
            "\u{7}",
            "\u{202e}",
            "\r",
            "\n\n\n",
        ] {
            assert!(!text.contains(forbidden), "rendered {forbidden:?}");
        }
        let json = render_concept(&response, crate::ConceptFormat::Json).unwrap();
        assert!(json.contains("https://evil.example"));
        assert!(json.contains("file://"));

        let mut partial = response;
        partial.indexed_total = 7;
        partial.result_truncated = true;
        partial.unsafe_candidates_omitted = 2;
        partial.truncated = true;
        partial.truncation_reason = Some("top_and_unsafe_candidates");
        let text = render_concept(&partial, crate::ConceptFormat::Text).unwrap();
        assert!(text.contains("schema: v5\nrepository content: untrusted"));
        assert!(text.contains("match mode: all_terms\nminimum matched terms: 1"));
        assert!(text.contains("minimum ranking terms: 1\ninclude tests: false"));
        assert!(text.contains("matched terms=handler"));
        assert!(text.contains("coverage: 1/7 (partial)"));
        assert!(text.contains("result truncated: true\nunsafe candidates omitted: 2"));
        assert!(text.contains("truncation reason: top\\u00005fand\\u00005funsafe"));
        assert!(text.contains("extractor contract: extractor"));
        assert!(text.contains("normalization contract: normalization"));
        assert!(text.contains(
            "limits: query bytes 256 · query terms 16 · term bytes 64 · top 50 · signature shape bytes 256"
        ));
    }

    #[test]
    fn temporal_text_helpers_preserve_partial_reasons_and_event_evidence() {
        let unknown = mmcg::temporal::TemporalCollection::<()> {
            total: None,
            returned: 0,
            truncated: true,
            truncation_reason: Some("map_projection"),
            items: Vec::new(),
        };
        assert_eq!(
            temporal_collection_coverage("components added", &unknown),
            "  components added: 0/unknown (partial: map_projection)\n"
        );

        let boundary = mmcg::temporal::TemporalBoundary {
            component: "api".into(),
            file: "src/api\n.rs".into(),
            name: "serve".into(),
            kind: "function".into(),
            line: 12,
            signature: Some("fn serve()".into()),
        };
        assert_eq!(
            temporal_boundary_line(&boundary),
            "  api :: function serve — src/api\\n.rs:12 (signature fn serve())\n"
        );
        assert_eq!(
            temporal_languages(&[
                mmcg::temporal::TemporalLanguage {
                    language: "Rust".into(),
                    file_count: 2,
                },
                mmcg::temporal::TemporalLanguage {
                    language: "TypeScript".into(),
                    file_count: 1,
                },
            ]),
            "Rust:2, TypeScript:1"
        );
        assert_eq!(
            temporal_cycle_groups(&[vec!["api".into(), "core".into()]]),
            "[api -> core]"
        );
        assert_eq!(
            temporal_hotspot_line(&mmcg::temporal::TemporalHotspot {
                file: "src/api.rs".into(),
                name: "serve".into(),
                kind: "function".into(),
                line: 12,
                rank: 2,
                in_degree: 7,
            }),
            "  function serve — src/api.rs:12 (rank 2, in-degree 7)\n"
        );
    }

    #[test]
    fn temporal_text_summary_keeps_every_drift_category() {
        let rendered = render_temporal_counts(&mmcg::temporal::TemporalSummary {
            architecture_changed: Some(true),
            components_added: Some(1),
            components_removed: Some(2),
            components_changed: Some(14),
            boundaries_added: Some(3),
            boundaries_removed: Some(4),
            boundaries_changed: Some(5),
            cycles_introduced: Some(6),
            cycles_resolved: Some(7),
            cycles_changed: Some(8),
            centrality_increases: Some(9),
            hotspot_entries: Some(10),
            hotspot_exits: Some(11),
            ownership_changes: Some(12),
            history_review_candidates: Some(13),
        });

        assert!(rendered.contains("Components  +1  -2  ~14"));
        assert!(rendered.contains("Boundaries  +3  -4  ~5"));
        assert!(rendered.contains("Cycles      +6  -7  ~8"));
        assert!(rendered.contains("hotspots +10 -11"));
        assert!(rendered.contains("History     13 review candidates"));
    }

    #[test]
    fn why_questions_become_safe_bounded_fts_queries() {
        assert_eq!(
            natural_language_history_query("Why is source-of-truth important?"),
            "\"important\" OR \"source\" OR \"truth\""
        );
        assert_eq!(
            natural_language_history_query("Почему выбрали Redis?"),
            "\"redis\" OR \"выбрали\" OR \"почему\""
        );
        assert_eq!(natural_language_history_query("why is this?"), "");
        assert_eq!(safe_line_text("почему\nтак"), "почему\\nтак");
    }

    #[test]
    fn why_discloses_history_freshness_and_incomplete_admission() {
        for (freshness, freshness_error, skipped_artifacts, truncated) in [
            ("fresh", None, 0, false),
            ("stale", None, 0, false),
            ("incomplete", None, 2, false),
            ("snapshot_changed", None, 0, false),
            ("fresh", None, 0, true),
            ("unknown", Some("history_scan_failed"), 0, false),
        ] {
            let response = queries::HistorySearchResponse {
                secret_lines_redacted: 0,
                query: "storage".into(),
                kind: None,
                indexed_total: 0,
                count: 0,
                result_truncated: false,
                row_limit: 10,
                observed: Vec::new(),
                inference: "retrieval only",
                source_of_truth: "Markdown",
                review_status: "unknown",
                skipped_artifacts,
                corpus_truncated: truncated,
                truncated,
                truncation_reason: truncated.then_some("corpus_limit"),
                freshness,
                freshness_error,
                precision_notes: vec![
                    "fts_matches_are_retrieval_not_semantic_or_currentness_proof",
                    "zero_matches_do_not_prove_no_relevant_history",
                    "corpus_coverage_and_freshness_are_reported_separately",
                ],
            };
            let text = history_snapshot_notice(&response);
            assert!(text.contains(&format!("History snapshot: {freshness}")));
            assert!(text.contains(&format!("skipped artifacts: {skipped_artifacts}")));
            assert!(text.contains(&format!("truncated: {truncated}")));
            assert_eq!(
                text.contains("History freshness error:"),
                freshness_error.is_some()
            );
            assert_eq!(
                text.contains("Current history is not fully verified"),
                freshness != "fresh" || skipped_artifacts > 0 || truncated
            );
        }
    }

    #[test]
    fn mermaid_map_includes_boundaries_hotspots_and_cycles() {
        let path = std::env::temp_dir().join(format!("mmcg-mermaid-map-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).unwrap();
        for file in ["src/a.py", "src/b.py", "src/main.py", "outside.py"] {
            store.upsert_file(file, 1, 1).unwrap();
        }
        let a = store
            .insert_symbol("alpha", "function", "src/a.py", 1, 3, None, None)
            .unwrap();
        let b = store
            .insert_symbol("beta", "function", "src/b.py", 1, 3, None, None)
            .unwrap();
        let outside = store
            .insert_symbol("outside", "function", "outside.py", 1, 3, None, None)
            .unwrap();
        store
            .insert_edge(outside, Some(a), "alpha", "calls", 2)
            .unwrap();
        store.insert_edge(a, Some(b), "beta", "imports", 2).unwrap();
        store
            .insert_edge(b, Some(a), "alpha", "imports", 2)
            .unwrap();
        for index in 0..11 {
            let file = format!("src/hotspot{index}.py");
            let name = format!("hotspot_{index}");
            store.upsert_file(&file, 1, 1).unwrap();
            let target = store
                .insert_symbol(&name, "function", &file, 1, 3, None, None)
                .unwrap();
            store
                .insert_edge(outside, Some(target), &name, "calls", index + 3)
                .unwrap();
        }

        let map = queries::project_map_with_options(&store, ".", 2, 20, false).unwrap();
        let text = render_map_text(&map);
        assert!(text.contains("Coverage"));
        assert!(text.contains("cycles: 1/1"));
        assert!(text.contains("cycle 1 (2 files)"));
        let rendered = render_map_mermaid(&map);
        assert!(rendered.contains("files"));
        assert!(rendered.contains("entry src/main.py"));
        assert!(rendered.contains("boundary alpha"));
        assert!(rendered.contains("hotspot alpha"));
        assert!(rendered.contains("cycle 1"));
        assert!(rendered.contains("diagram omits"));
        assert!(rendered.contains("hotspots"));
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn sarif_map_exports_cycles_with_stable_rules_and_relative_locations() {
        let path = std::env::temp_dir().join(format!("mmcg-sarif-map-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Store::open(&path).unwrap();
        for file in ["src/a file.py", "src/b.py"] {
            store.upsert_file(file, 1, 1).unwrap();
        }
        let a = store
            .insert_symbol("alpha", "function", "src/a file.py", 1, 3, None, None)
            .unwrap();
        let b = store
            .insert_symbol("beta", "function", "src/b.py", 1, 3, None, None)
            .unwrap();
        store.insert_edge(a, Some(b), "beta", "imports", 2).unwrap();
        store
            .insert_edge(b, Some(a), "alpha", "imports", 2)
            .unwrap();

        let mut map = queries::project_map_with_options(&store, ".", 2, 20, false).unwrap();
        map.entry_points.truncated = true;
        map.entry_points.truncation_reason = Some("entry_point_limit");
        let sarif = mmcg::sarif_export::project_map(&map);
        assert_eq!(sarif["version"], "2.1.0");
        assert_eq!(
            sarif["runs"][0]["tool"]["driver"]["rules"][0]["id"],
            "mastermind/dependency-cycle"
        );
        assert_eq!(
            sarif["runs"][0]["results"][0]["ruleId"],
            "mastermind/dependency-cycle"
        );
        assert_eq!(
            sarif["runs"][0]["results"][0]["locations"][0]["physicalLocation"]["artifactLocation"]
                ["uri"],
            "src/a%20file.py"
        );
        assert_eq!(
            sarif["runs"][0]["results"][0]["relatedLocations"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(sarif["runs"][0]["properties"]["partial"], true);
        assert!(sarif["runs"][0]["properties"]["partialReasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "entry_point_limit"));
        std::fs::remove_file(path).ok();
    }
}

#[cfg(test)]
mod outdated_extractor_tests {
    use super::*;
    use mmcg::indexer::{Indexer, EXTRACTOR_CONTRACT_META_KEY};
    use std::path::PathBuf;

    /// A repository whose managed index was built by an older extractor.
    fn outdated_repository() -> (tempfile::TempDir, std::path::PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/app.py"), "def value():\n    return 1\n").unwrap();
        let index = root.join(".mastermind/mmcg.db");
        let mut store = Store::open(&index).unwrap();
        Indexer::new(&root).index_all(&mut store, false).unwrap();
        store
            .set_meta(EXTRACTOR_CONTRACT_META_KEY, "mmcg-extractors-v1")
            .unwrap();
        assert!(!store.extractor_contract_current().unwrap());
        (directory, index)
    }

    /// The repository root of a `ROOT/.mastermind/mmcg.db` index.
    fn owner(index: &Path) -> PathBuf {
        index.parent().unwrap().parent().unwrap().to_path_buf()
    }

    fn contract_current(index: &Path) -> bool {
        Store::open_read_only(index)
            .unwrap()
            .extractor_contract_current()
            .unwrap()
    }

    #[test]
    fn an_older_extractor_index_is_rebuilt_before_the_command_reads_it() {
        let (_directory, index) = outdated_repository();

        assert!(rebuild_outdated_extractor(&index, &owner(&index)).unwrap());

        assert!(contract_current(&index));
        let store = open_query_store(&index).unwrap();
        assert!(store.file_count().unwrap() > 0);
        assert!(!rebuild_outdated_extractor(&index, &owner(&index)).unwrap());
    }

    #[test]
    fn a_rebuild_is_limited_to_the_expected_root() {
        let (_directory, index) = outdated_repository();
        let other = tempfile::tempdir().unwrap();

        let error =
            rebuild_outdated_extractor(&index, &other.path().canonicalize().unwrap()).unwrap_err();

        assert!(matches!(error, OutdatedIndex::Custom), "{error}");
        assert!(error.to_string().starts_with("index_stale:"));
        assert!(!contract_current(&index));
    }

    #[test]
    fn a_custom_index_is_never_rebuilt() {
        let (directory, index) = outdated_repository();
        let custom = directory.path().join("custom.db");
        std::fs::copy(&index, &custom).unwrap();

        let error = rebuild_outdated_extractor(&custom, &owner(&index)).unwrap_err();

        assert!(matches!(error, OutdatedIndex::Custom), "{error}");
        assert!(!contract_current(&custom));
    }

    #[test]
    fn a_failed_rebuild_reports_index_stale_and_keeps_the_old_index() {
        let (_directory, index) = outdated_repository();
        std::fs::write(
            owner(&index).join("src/app.py"),
            "def other():\n    return 2\n",
        )
        .unwrap();
        rusqlite::Connection::open(&index)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_file BEFORE INSERT ON files
                 BEGIN SELECT RAISE(FAIL, 'rebuild failure'); END;",
            )
            .unwrap();

        let error = rebuild_outdated_extractor(&index, &owner(&index)).unwrap_err();

        assert!(matches!(error, OutdatedIndex::Failed(_)), "{error}");
        assert!(error.to_string().starts_with("index_stale:"));
        assert!(!contract_current(&index));
    }

    #[test]
    fn a_rebuild_behind_another_writer_is_index_busy_and_keeps_the_old_index() {
        let (_directory, index) = outdated_repository();
        let writer = rusqlite::Connection::open(&index).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();

        let error = rebuild_outdated_extractor(&index, &owner(&index)).unwrap_err();

        writer.execute_batch("ROLLBACK").unwrap();
        assert!(matches!(error, OutdatedIndex::Busy), "{error}");
        assert!(error.to_string().starts_with("index_busy:"));
        assert!(!contract_current(&index));
    }

    #[test]
    fn a_rebuild_over_the_budget_is_rebuild_required_and_keeps_the_old_index() {
        let (_directory, index) = outdated_repository();
        let budget = WorkBudget {
            deadline: Some(std::time::Duration::from_nanos(1)),
            op_ticks: None,
        };

        let error = rebuild_outdated_extractor_within(&index, &owner(&index), budget).unwrap_err();

        assert!(matches!(error, OutdatedIndex::RebuildRequired), "{error}");
        assert!(error.to_string().starts_with("index_rebuild_required:"));
        assert!(!contract_current(&index));
    }

    #[test]
    fn a_rebuild_that_wrote_nothing_prints_no_notice() {
        assert_eq!(rebuild_notice(None), None);
        let notice = rebuild_notice(Some(mmcg::rebuild::Rebuilt {
            files_indexed: 2,
            extractor_contract: true,
        }))
        .unwrap();
        assert!(notice.starts_with("re-indexed:") && notice.contains(" 2 files "));
    }

    #[test]
    fn a_current_or_empty_index_is_left_alone() {
        let (_directory, index) = outdated_repository();
        rebuild_outdated_extractor(&index, &owner(&index)).unwrap();
        assert!(!rebuild_outdated_extractor(&index, &owner(&index)).unwrap());

        let empty = tempfile::tempdir().unwrap();
        let path = empty.path().join("empty.db");
        let store = Store::open(&path).unwrap();
        store
            .set_meta(EXTRACTOR_CONTRACT_META_KEY, "mmcg-extractors-v1")
            .unwrap();
        drop(store);
        assert!(!rebuild_outdated_extractor(&path, empty.path()).unwrap());
        assert!(
            !rebuild_outdated_extractor(&empty.path().join("missing.db"), empty.path()).unwrap()
        );
    }
}
